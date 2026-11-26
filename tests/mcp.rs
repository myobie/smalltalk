mod common;

use common::TestHome;
use serde_json::{Value, json};
use smalltalk::app::App;
use smalltalk::config::Config;
use smalltalk::mcp::Server;
use smalltalk::paths::Home;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

fn initialize(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "smalltalk-test", "version": "0"}
    }})
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn server(dir: &std::path::Path, cfg: &str) -> Server {
    let app = App::with_config(Home::new(dir), Config::parse(cfg).unwrap());
    Server::from_config(app, None, None).unwrap()
}

fn tool_names(list: &Value) -> Vec<String> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn stdio_transport_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let srv = server(dir.path(), "me = \"nathan\"");
    let (client, server_end) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server_end);
    let handle = tokio::spawn(smalltalk::mcp::serve_io(srv, (sr, sw)));
    let (cr, mut cw) = tokio::io::split(client);
    let mut lines = tokio::io::BufReader::new(cr).lines();

    async fn send(w: &mut (impl AsyncWriteExt + Unpin), v: Value) {
        w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }
    async fn recv(lines: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>) -> Value {
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
    }

    send(&mut cw, initialize(1)).await;
    let init = recv(&mut lines).await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "smalltalk");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    send(
        &mut cw,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;

    send(&mut cw, request(2, "tools/list", json!({}))).await;
    let list = recv(&mut lines).await;
    let mut names = tool_names(&list);
    names.sort();
    assert_eq!(
        names,
        vec![
            "smalltalk_ack",
            "smalltalk_read",
            "smalltalk_reply",
            "smalltalk_send"
        ]
    );
    let read = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "smalltalk_read")
        .unwrap();
    assert_eq!(read["annotations"]["readOnlyHint"], true);

    send(&mut cw, request(3, "tools/call", json!({"name": "smalltalk_send", "arguments": {"to": "bob", "body": "over stdio", "key": "s1"}}))).await;
    let sent = recv(&mut lines).await;
    assert_eq!(sent["result"]["isError"], false, "{sent}");
    let id = sent["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    send(
        &mut cw,
        request(
            4,
            "tools/call",
            json!({"name": "smalltalk_read", "arguments": {"name": "bob"}}),
        ),
    )
    .await;
    let r = recv(&mut lines).await;
    assert_eq!(
        r["result"]["structuredContent"]["messages"][0]["id"],
        id.as_str()
    );
    assert_eq!(
        r["result"]["structuredContent"]["messages"][0]["from"],
        "nathan"
    );

    // tool errors come back as isError results
    send(&mut cw, request(5, "tools/call", json!({"name": "smalltalk_ack", "arguments": {"id": "0192f0c4-7c1e-7cc0-8000-000000000000"}}))).await;
    let e = recv(&mut lines).await;
    assert_eq!(e["result"]["isError"], true);

    // closing the client ends the server
    drop(cw);
    drop(lines);
    let done = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    assert!(
        done.is_ok(),
        "server should stop when the client disconnects"
    );
}

async fn post(client: &reqwest::Client, url: &str, body: Value) -> (u16, Value) {
    let resp = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .header("MCP-Protocol-Version", "2025-06-18")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let text = resp.text().await.unwrap();
    if text.trim().is_empty() {
        return (status, Value::Null);
    }
    let v = if ctype.starts_with("text/event-stream") {
        let data = text
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .find(|d| !d.is_empty())
            .unwrap_or("null")
            .to_string();
        serde_json::from_str(&data).unwrap()
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, v)
}

#[tokio::test]
async fn streamable_http_transport_in_process() {
    let dir = tempfile::tempdir().unwrap();
    let srv = server(
        dir.path(),
        "me = \"nathan\"\n[mcp]\nallow_tools = [\"smalltalk_send\", \"smalltalk_read\"]\n",
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(smalltalk::mcp::serve_http(srv, listener));
    let url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    let (status, init) = post(&client, &url, initialize(1)).await;
    assert_eq!(status, 200, "{init}");
    assert_eq!(init["result"]["serverInfo"]["name"], "smalltalk");

    // stateless: each request stands alone, no session header needed
    let (status, list) = post(&client, &url, request(2, "tools/list", json!({}))).await;
    assert_eq!(status, 200, "{list}");
    let mut names = tool_names(&list);
    names.sort();
    assert_eq!(
        names,
        vec!["smalltalk_read", "smalltalk_send"],
        "allow-list applies"
    );

    let call = request(
        3,
        "tools/call",
        json!({"name": "smalltalk_send", "arguments": {"to": "bob", "body": "over http", "key": "h1"}}),
    );
    let (_, sent) = post(&client, &url, call.clone()).await;
    assert_eq!(sent["result"]["isError"], false, "{sent}");
    // same idempotency key: no second message
    let (_, again) = post(&client, &url, call).await;
    assert_eq!(again["result"]["structuredContent"]["duplicate"], true);
    assert_eq!(
        again["result"]["structuredContent"]["id"],
        sent["result"]["structuredContent"]["id"]
    );

    let (_, read) = post(
        &client,
        &url,
        request(
            4,
            "tools/call",
            json!({"name": "smalltalk_read", "arguments": {"name": "bob"}}),
        ),
    )
    .await;
    let msgs = read["result"]["structuredContent"]["messages"]
        .as_array()
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["body"], "over http");

    // a tool outside the allow-list is refused
    let (_, denied) = post(
        &client,
        &url,
        request(
            5,
            "tools/call",
            json!({"name": "smalltalk_ack", "arguments": {"id": "x"}}),
        ),
    )
    .await;
    assert!(denied.get("error").is_some(), "{denied}");

    // the message is really in the maildir
    let new = std::fs::read_dir(dir.path().join("mail/bob/new"))
        .unwrap()
        .count();
    assert_eq!(new, 1);
}

#[test]
fn stdio_via_binary() {
    let h = TestHome::new();
    h.write_config("me = \"nathan\"\n");
    let mut child = h
        .cmd()
        .args(["mcp", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut roundtrip = |v: Value| -> Value {
        writeln!(stdin, "{v}").unwrap();
        if v["method"] == "initialize" {
            // the client confirms right after initialize
            let n = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let mut line = String::new();
            out.read_line(&mut line).unwrap();
            writeln!(stdin, "{n}").unwrap();
            return serde_json::from_str(&line).unwrap();
        }
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    assert_eq!(roundtrip(initialize(1))["id"], 1);
    assert_eq!(
        tool_names(&roundtrip(request(2, "tools/list", json!({})))).len(),
        4
    );
    let sent = roundtrip(request(
        3,
        "tools/call",
        json!({"name": "smalltalk_send", "arguments": {"to": "bob", "body": "hi"}}),
    ));
    assert_eq!(sent["result"]["isError"], false);
    drop(stdin);
    child.wait().unwrap();
    let msgs: Value = serde_json::from_str(&h.ok(&["read", "bob", "--json"])).unwrap();
    assert_eq!(msgs[0]["from"], "nathan");
}

#[test]
fn http_refuses_non_loopback() {
    let h = TestHome::new();
    let out = h.run(&["mcp", "--listen", "0.0.0.0:0"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("non-loopback"));
}
