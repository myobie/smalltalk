//! `smalltalk mcp`: an MCP server exposing send/read/reply/ack.
//!
//! Transports: stdio, and stateless Streamable HTTP at `POST /mcp` on a
//! loopback address only. There is deliberately no blocking wait over MCP;
//! agents use `smalltalk wait` as a background command instead.

use anyhow::{Result, bail};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, ListToolsResult, PaginatedRequestParams, ServerCapabilities, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::app::App;
use crate::env::Env;
use crate::store::NewMessage;

pub const TOOL_NAMES: [&str; 4] = [
    "smalltalk_send",
    "smalltalk_read",
    "smalltalk_reply",
    "smalltalk_ack",
];

#[derive(Clone)]
pub struct Server {
    app: Arc<App>,
    /// Identity when a call does not name one.
    name: Option<String>,
    /// Allowed tools; `None` means all.
    allow: Option<Vec<String>>,
}

impl Server {
    pub fn new(app: App, name: Option<String>, allow: Option<Vec<String>>) -> Server {
        Server {
            app: Arc::new(app),
            name,
            allow,
        }
    }

    /// Build from config: `--profile` selects `[mcp.profiles.P]`, whose
    /// settings override `[mcp]`; `name` falls back to `me`.
    pub fn from_config(app: App, profile: Option<&str>, name: Option<String>) -> Result<Server> {
        let mcp = app.config.mcp.clone();
        let prof = match profile {
            Some(p) => match mcp.profiles.get(p) {
                Some(pr) => Some(pr.clone()),
                None => bail!("no [mcp.profiles.{p}] in config"),
            },
            None => None,
        };
        let allow = prof
            .as_ref()
            .and_then(|p| p.allow_tools.clone())
            .or(mcp.allow_tools.clone());
        if let Some(a) = &allow {
            for t in a {
                if !TOOL_NAMES.contains(&t.as_str()) {
                    bail!("unknown tool {t:?} in allow_tools");
                }
            }
        }
        let name = name
            .or_else(|| prof.as_ref().and_then(|p| p.name.clone()))
            .or(mcp.name.clone())
            .or(app.config.me.clone());
        Ok(Server::new(app, name, allow))
    }

    pub fn allowed(&self, tool: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|a| a.iter().any(|t| t == tool))
    }

    pub fn tools(&self) -> Vec<Tool> {
        tool_definitions()
            .into_iter()
            .filter(|t| self.allowed(&t.name))
            .collect()
    }

    fn identity(&self, explicit: Option<String>) -> Result<String> {
        let env = Env::default();
        self.app
            .resolve_name(&env, explicit.as_deref().or(self.name.as_deref()))
    }

    /// Execute a tool synchronously. Errors become tool errors.
    pub fn call(&self, tool: &str, args: Value) -> Result<Value> {
        if !TOOL_NAMES.contains(&tool) {
            bail!("unknown tool {tool}");
        }
        if !self.allowed(tool) {
            bail!("tool {tool} is not allowed by this server's configuration");
        }
        crate::outbox::kick(&self.app);
        match tool {
            "smalltalk_send" => {
                let a: SendArgs = serde_json::from_value(args)?;
                let from = self.identity(a.from)?;
                let out = self.app.send(NewMessage {
                    from,
                    to: a.to,
                    body: a.body,
                    thread: a.thread,
                    in_reply_to: None,
                    key: a.key,
                    expects_reply: a.expects_reply.unwrap_or(false),
                })?;
                Ok(serde_json::to_value(&out)?)
            }
            "smalltalk_read" => {
                let a: ReadArgs = serde_json::from_value(args)?;
                let name = self.identity(a.name)?;
                let msgs = self.app.read(&name, a.all.unwrap_or(false))?;
                let list: Vec<Value> = msgs
                    .into_iter()
                    .map(|(m, f)| {
                        let mut v = serde_json::to_value(&m).expect("serializes");
                        v["status"] = json!(match f {
                            crate::store::Folder::New => "unread",
                            crate::store::Folder::Cur => "read",
                        });
                        v
                    })
                    .collect();
                Ok(json!({"name": name, "messages": list}))
            }
            "smalltalk_reply" => {
                let a: ReplyArgs = serde_json::from_value(args)?;
                let from = self.identity(a.from)?;
                let out = self.app.reply(
                    &from,
                    &a.id,
                    a.body,
                    a.key,
                    a.expects_reply.unwrap_or(false),
                )?;
                Ok(serde_json::to_value(&out)?)
            }
            "smalltalk_ack" => {
                let a: AckArgs = serde_json::from_value(args)?;
                let prefer = self.identity(None).ok();
                let (inbox, moved) = self.app.ack(&a.id, a.name.as_deref(), prefer.as_deref())?;
                Ok(json!({"id": a.id, "inbox": inbox, "already_read": !moved}))
            }
            _ => unreachable!(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    to: String,
    body: String,
    from: Option<String>,
    key: Option<String>,
    thread: Option<String>,
    expects_reply: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    name: Option<String>,
    all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyArgs {
    id: String,
    body: String,
    from: Option<String>,
    key: Option<String>,
    expects_reply: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckArgs {
    id: String,
    name: Option<String>,
}

fn tool_definitions() -> Vec<Tool> {
    let key = json!({"type": "string", "description": "Idempotency key: retrying with the same key to the same inbox does not send twice."});
    let defs = json!([
        {
            "name": "smalltalk_send",
            "description": "Send a message to a smalltalk inbox: `name` on this machine, or `name@peer` on a fabric peer. Mail to an unreachable peer is queued (queued: true) and retried.",
            "inputSchema": {"type": "object", "properties": {
                "to": {"type": "string", "description": "Recipient: `name`, or `name@peer` for another machine"},
                "body": {"type": "string"},
                "from": {"type": "string", "description": "Sender name (default: the server's identity)"},
                "key": key,
                "thread": {"type": "string"},
                "expects_reply": {"type": "boolean"}
            }, "required": ["to", "body"], "additionalProperties": false},
            "annotations": {"title": "Send message", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}
        },
        {
            "name": "smalltalk_read",
            "description": "List unread messages in an inbox (does not mark them read).",
            "inputSchema": {"type": "object", "properties": {
                "name": {"type": "string", "description": "Inbox name (default: the server's identity)"},
                "all": {"type": "boolean", "description": "Include already-read messages"}
            }, "additionalProperties": false},
            "annotations": {"title": "Read inbox", "readOnlyHint": true, "openWorldHint": false}
        },
        {
            "name": "smalltalk_reply",
            "description": "Reply to a message by id; the reply goes to the original sender, over fabric when it is `name@peer`.",
            "inputSchema": {"type": "object", "properties": {
                "id": {"type": "string"},
                "body": {"type": "string"},
                "from": {"type": "string"},
                "key": key,
                "expects_reply": {"type": "boolean"}
            }, "required": ["id", "body"], "additionalProperties": false},
            "annotations": {"title": "Reply", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}
        },
        {
            "name": "smalltalk_ack",
            "description": "Mark a message as read/handled.",
            "inputSchema": {"type": "object", "properties": {
                "id": {"type": "string"},
                "name": {"type": "string", "description": "Inbox holding the message (default: found by id)"}
            }, "required": ["id"], "additionalProperties": false},
            "annotations": {"title": "Acknowledge", "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}
        }
    ]);
    serde_json::from_value(defs).expect("tool definitions are valid")
}

impl ServerHandler for Server {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("smalltalk", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "smalltalk is a local mailbox. Use smalltalk_read to see unread mail, smalltalk_reply to answer, \
                 smalltalk_ack once handled, and smalltalk_send to message a name.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.to_string();
        if !self.allowed(&tool) || !TOOL_NAMES.contains(&tool.as_str()) {
            return Err(McpError::invalid_params(
                format!("tool {tool} is not available"),
                None,
            ));
        }
        let args = Value::Object(request.arguments.unwrap_or_default());
        let this = self.clone();
        let result = tokio::task::spawn_blocking(move || this.call(&tool, args))
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(match result {
            Ok(v) => CallToolResult::structured(v),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
        .into())
    }
}

/// Serve MCP over stdin/stdout until the client disconnects.
pub async fn serve_stdio(server: Server) -> Result<()> {
    serve_io(server, rmcp::transport::stdio()).await
}

/// Serve over any (reader, writer) pair; used for stdio and tests.
pub async fn serve_io<R, W>(server: Server, io: (R, W)) -> Result<()>
where
    R: tokio::io::AsyncRead + Send + Unpin + 'static,
    W: tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let running = server.serve(io).await?;
    running.waiting().await?;
    Ok(())
}

/// Refuse anything but loopback.
pub fn check_loopback(addr: &SocketAddr) -> Result<()> {
    if !addr.ip().is_loopback() {
        bail!("refusing to listen on non-loopback address {addr}; use 127.0.0.1 or [::1]");
    }
    Ok(())
}

/// The axum router: stateless Streamable HTTP at `/mcp`.
pub fn router(server: Server) -> axum::Router {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None);
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    axum::Router::new().nest_service("/mcp", service)
}

/// Serve HTTP on an already-bound loopback listener.
pub async fn serve_http(server: Server, listener: tokio::net::TcpListener) -> Result<()> {
    check_loopback(&listener.local_addr()?)?;
    axum::serve(listener, router(server)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::Home;

    fn server(allow: Option<Vec<String>>) -> (tempfile::TempDir, Server) {
        let d = tempfile::tempdir().unwrap();
        let app = App::with_config(
            Home::new(d.path()),
            Config::parse("me = \"nathan\"").unwrap(),
        );
        (d, Server::new(app, None, allow))
    }

    #[test]
    fn tool_annotations() {
        let (_d, s) = server(None);
        let tools = s.tools();
        assert_eq!(tools.len(), 4);
        let v = serde_json::to_value(&tools).unwrap();
        let read = v
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "smalltalk_read")
            .unwrap();
        assert_eq!(read["annotations"]["readOnlyHint"], true);
        let send = v
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "smalltalk_send")
            .unwrap();
        assert_eq!(send["annotations"]["readOnlyHint"], false);
        assert!(send["inputSchema"]["properties"]["key"].is_object());
    }

    #[test]
    fn allow_list_filters_and_refuses() {
        let (_d, s) = server(Some(vec!["smalltalk_send".into()]));
        let names: Vec<_> = s.tools().into_iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names, vec!["smalltalk_send"]);
        assert!(s.call("smalltalk_read", json!({})).is_err());
        s.call("smalltalk_send", json!({"to": "bob", "body": "hi"}))
            .unwrap();
    }

    #[test]
    fn call_send_read_reply_ack_with_keys() {
        let (_d, s) = server(None);
        let a = s
            .call(
                "smalltalk_send",
                json!({"to": "bob", "body": "hi", "key": "k", "expects_reply": true}),
            )
            .unwrap();
        let b = s
            .call(
                "smalltalk_send",
                json!({"to": "bob", "body": "hi", "key": "k"}),
            )
            .unwrap();
        assert_eq!(a["id"], b["id"]);
        assert_eq!(b["duplicate"], true);
        let r = s.call("smalltalk_read", json!({"name": "bob"})).unwrap();
        assert_eq!(r["messages"].as_array().unwrap().len(), 1);
        assert_eq!(r["messages"][0]["from"], "nathan");
        let id = a["id"].as_str().unwrap();
        let rep = s
            .call(
                "smalltalk_reply",
                json!({"id": id, "body": "yo", "from": "bob"}),
            )
            .unwrap();
        assert_eq!(rep["to"], "nathan");
        let ack = s.call("smalltalk_ack", json!({"id": id})).unwrap();
        assert_eq!(ack["inbox"], "bob");
        assert!(s.call("smalltalk_send", json!({"to": "bob"})).is_err());
        assert!(
            s.call(
                "smalltalk_send",
                json!({"to": "bob", "body": "x", "bogus": 1})
            )
            .is_err()
        );
    }

    #[test]
    fn profiles_and_validation() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            "me = \"nathan\"\n[mcp]\nallow_tools = [\"smalltalk_read\"]\n[mcp.profiles.pub]\nname = \"inbox-bot\"\nallow_tools = [\"smalltalk_send\"]\n",
        )
        .unwrap();
        let app = App::with_config(Home::new(d.path()), cfg.clone());
        let s = Server::from_config(app.clone(), None, None).unwrap();
        assert!(s.allowed("smalltalk_read") && !s.allowed("smalltalk_send"));
        assert_eq!(s.name.as_deref(), Some("nathan"));
        let p = Server::from_config(app.clone(), Some("pub"), None).unwrap();
        assert!(p.allowed("smalltalk_send") && !p.allowed("smalltalk_read"));
        assert_eq!(p.name.as_deref(), Some("inbox-bot"));
        assert!(Server::from_config(app, Some("nope"), None).is_err());
        let mut bad = cfg;
        bad.mcp.allow_tools = Some(vec!["rm_rf".into()]);
        assert!(
            Server::from_config(App::with_config(Home::new(d.path()), bad), None, None).is_err()
        );
    }

    #[test]
    fn loopback_only() {
        check_loopback(&"127.0.0.1:0".parse().unwrap()).unwrap();
        check_loopback(&"[::1]:0".parse().unwrap()).unwrap();
        assert!(check_loopback(&"0.0.0.0:0".parse().unwrap()).is_err());
        assert!(check_loopback(&"192.168.1.2:80".parse().unwrap()).is_err());
    }
}
