//! Mail between machines over fabric (docs/fabric.md).
//!
//! The receiving side is a fabric plugin. The daemon runs `fabric-smalltalk
//! serve` once per stream, with stdin/stdout as the stream and the peer it
//! authenticated in the environment. The sender writes one [`Frame`] line;
//! the plugin stores the message and writes one [`Reply`] line.
//!
//! The sending side shells out to `fabric connect PEER smalltalk` and maps its
//! exit status to an [`Outcome`]. There is no Rust dependency on fabric.
//!
//! Trust: fabric decides whether the peer may use the plugin at all
//! (`plugin:smalltalk`). The plugin enforces parts, which are mailbox names
//! (`plugin:smalltalk/agent`). The sender's machine comes from fabric, never
//! from the frame: on arrival `from` becomes `<claimed name>@<peer>`.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::app::App;
use crate::message::Message;
use crate::paths::{validate_id, validate_name, validate_peer};

/// The fabric service name senders connect to.
pub const SERVICE: &str = "smalltalk";
/// The plugin name grants use: `plugin:smalltalk[/MAILBOX]`.
pub const PLUGIN: &str = "smalltalk";
/// The program fabric runs per stream.
pub const PROGRAM: &str = "fabric-smalltalk";
/// The frame version this build speaks.
pub const VERSION: u32 = 1;
/// Upper bound on one frame or reply line.
const MAX_LINE: u64 = 8 * 1024 * 1024;

/// One message on the wire, sender to receiver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub v: u32,
    #[serde(rename = "type")]
    pub kind: String,
    /// The mailbox on the receiving machine.
    pub to: String,
    /// The sender's mailbox on its own machine. The receiver adds the
    /// machine part from what fabric proved.
    pub from: String,
    /// The message id, kept on both sides so replies thread.
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expects_reply: bool,
}

impl Frame {
    /// The frame for `msg`, addressed to `mailbox` on the peer.
    pub fn for_message(msg: &Message, mailbox: &str) -> Frame {
        Frame {
            v: VERSION,
            kind: "deliver".into(),
            to: mailbox.to_string(),
            from: msg.from.clone(),
            id: msg.id.clone(),
            created_at: msg.created_at,
            body: msg.body.clone(),
            thread: msg.thread.clone(),
            in_reply_to: msg.in_reply_to.clone(),
            key: msg.key.clone(),
            expects_reply: msg.expects_reply,
        }
    }
}

/// Error codes in a [`Reply`].
pub mod code {
    pub const BAD_FRAME: &str = "bad_frame";
    pub const UNSUPPORTED_VERSION: &str = "unsupported_version";
    pub const NOT_PERMITTED: &str = "not_permitted";
    pub const UNKNOWN_MAILBOX: &str = "unknown_mailbox";
    pub const INTERNAL: &str = "internal";
}

/// The receiver's answer to one frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub v: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duplicate: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub poked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Reply {
    pub fn delivered(id: String, duplicate: bool, poked: bool) -> Reply {
        Reply {
            v: VERSION,
            ok: true,
            id: Some(id),
            duplicate,
            poked,
            code: None,
            message: None,
        }
    }

    pub fn error(code: &str, message: impl Into<String>) -> Reply {
        Reply {
            v: VERSION,
            ok: false,
            id: None,
            duplicate: false,
            poked: false,
            code: Some(code.to_string()),
            message: Some(message.into()),
        }
    }
}

/// Which mailboxes a peer may deliver to, from `FABRIC_GRANTED_PARTS`
/// (`all` or a comma-separated list) and `FABRIC_DENIED_PARTS` (which wins).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parts {
    pub all: bool,
    pub granted: Vec<String>,
    pub denied: Vec<String>,
}

impl Parts {
    pub fn from_env_values(granted: &str, denied: &str) -> Parts {
        let list = |raw: &str| -> Vec<String> {
            raw.split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        };
        let all = granted.trim() == "all";
        Parts {
            all,
            granted: if all { vec![] } else { list(granted) },
            denied: list(denied),
        }
    }

    pub fn allows(&self, part: &str) -> bool {
        !self.denied.iter().any(|d| d == part)
            && (self.all || self.granted.iter().any(|g| g == part))
    }
}

/// The peer on the other end of a stream, as fabric authenticated it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// Its node id (`FABRIC_PEER_ID`): proved by the handshake.
    pub id: String,
    /// This machine's fabric name for it (`FABRIC_PEER_NAME`), or empty.
    pub name: String,
    /// Granted mailboxes. `None` (no `FABRIC_GRANTED_PARTS`) means fabric
    /// granted the service whole.
    pub parts: Option<Parts>,
}

impl Peer {
    /// Read the peer from the plugin environment fabric sets.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Peer> {
        let id = var("FABRIC_PEER_ID").filter(|s| !s.is_empty()).context(
            "FABRIC_PEER_ID is not set: `serve` is started by the fabric daemon, once per stream",
        )?;
        validate_peer(&id).context("FABRIC_PEER_ID")?;
        let parts = var("FABRIC_GRANTED_PARTS")
            .map(|g| Parts::from_env_values(&g, &var("FABRIC_DENIED_PARTS").unwrap_or_default()));
        Ok(Peer {
            id,
            name: var("FABRIC_PEER_NAME").unwrap_or_default(),
            parts,
        })
    }

    pub fn may(&self, mailbox: &str) -> bool {
        self.parts.as_ref().is_none_or(|p| p.allows(mailbox))
    }

    /// The machine part of `from`: this machine's fabric name for the peer,
    /// else its full node id. Either one is what `fabric connect` accepts,
    /// so a reply finds its way back.
    pub fn machine(&self) -> &str {
        if !self.name.is_empty() && validate_peer(&self.name).is_ok() {
            &self.name
        } else {
            &self.id
        }
    }
}

/// The mailboxes this machine has: `me`, `[names.*]`, `[claude]
/// default_name`, registered sessions, and every inbox on disk. These are the
/// plugin's parts.
pub fn mailboxes(app: &App) -> Result<BTreeSet<String>> {
    let mut out: BTreeSet<String> = app.store.inboxes()?.into_iter().collect();
    out.extend(app.config.me.clone());
    out.extend(app.config.claude.default_name.clone());
    out.extend(app.config.names.keys().cloned());
    for r in crate::session::all(&app.home)? {
        out.insert(r.name);
    }
    Ok(out)
}

/// Handle one frame line from `peer`. Never fails: problems become an error
/// reply.
pub fn handle(app: &App, peer: &Peer, line: &str) -> Reply {
    let frame: Frame = match serde_json::from_str(line.trim()) {
        Ok(f) => f,
        Err(e) => {
            // Say "unsupported version" for a newer frame we cannot parse.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim())
                && v["v"].as_u64().is_some_and(|v| v != VERSION as u64)
            {
                return Reply::error(
                    code::UNSUPPORTED_VERSION,
                    format!(
                        "frame version {} is not supported (this smalltalk speaks {VERSION})",
                        v["v"]
                    ),
                );
            }
            return Reply::error(code::BAD_FRAME, format!("not a smalltalk frame: {e}"));
        }
    };
    if frame.v != VERSION {
        return Reply::error(
            code::UNSUPPORTED_VERSION,
            format!(
                "frame version {} is not supported (this smalltalk speaks {VERSION})",
                frame.v
            ),
        );
    }
    if frame.kind != "deliver" {
        return Reply::error(
            code::BAD_FRAME,
            format!("unknown frame type {:?}", frame.kind),
        );
    }
    if let Err(e) = validate_name(&frame.to) {
        return Reply::error(code::BAD_FRAME, format!("to: {e:#}"));
    }
    // The name part is the sender's claim; the machine part is fabric's.
    if let Err(e) = validate_name(&frame.from) {
        return Reply::error(
            code::BAD_FRAME,
            format!("from must be a plain mailbox name: {e:#}"),
        );
    }
    if let Err(e) = validate_id(&frame.id) {
        return Reply::error(code::BAD_FRAME, format!("id: {e:#}"));
    }
    // Check the grant before saying whether the mailbox exists.
    if !peer.may(&frame.to) {
        return Reply::error(
            code::NOT_PERMITTED,
            format!(
                "this machine does not grant you the mailbox {:?} (needs plugin:{PLUGIN}/{} or plugin:{PLUGIN})",
                frame.to, frame.to
            ),
        );
    }
    match mailboxes(app) {
        Ok(known) if known.contains(&frame.to) => {}
        Ok(_) => {
            return Reply::error(
                code::UNKNOWN_MAILBOX,
                format!("there is no mailbox {:?} here", frame.to),
            );
        }
        Err(e) => return Reply::error(code::INTERNAL, format!("{e:#}")),
    }
    let msg = Message {
        id: frame.id,
        from: format!("{}@{}", frame.from, peer.machine()),
        to: frame.to,
        created_at: frame.created_at,
        body: frame.body,
        thread: frame.thread,
        in_reply_to: frame.in_reply_to,
        key: frame.key,
        expects_reply: frame.expects_reply,
    };
    match app.store.deliver(msg) {
        Ok(r) => {
            let poked = !r.duplicate && crate::delivery::poke_after_send(app, &r.message);
            Reply::delivered(r.message.id, r.duplicate, poked)
        }
        Err(e) => Reply::error(code::INTERNAL, format!("{e:#}")),
    }
}

/// Read one bounded line (up to and including `\n`, or to EOF).
fn read_line(input: impl Read) -> Result<String> {
    let mut buf = Vec::new();
    BufReader::new(input.take(MAX_LINE)).read_until(b'\n', &mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Serve one stream: read a frame, answer it, done.
pub fn serve(app: &App, peer: &Peer, input: impl Read, mut output: impl Write) -> Result<()> {
    let line = read_line(input)?;
    let reply = if line.trim().is_empty() {
        Reply::error(code::BAD_FRAME, "empty stream: expected one frame line")
    } else {
        handle(app, peer, &line)
    };
    writeln!(output, "{}", serde_json::to_string(&reply)?)?;
    output.flush()?;
    Ok(())
}

/// `parts`: one mailbox per line, or a JSON array.
pub fn print_parts(app: &App, json: bool) -> Result<()> {
    let parts: Vec<String> = mailboxes(app)?.into_iter().collect();
    if json {
        println!("{}", serde_json::to_string(&parts)?);
    } else {
        for p in parts {
            println!("{p}");
        }
    }
    Ok(())
}

/// What became of one attempt to hand a message to a peer.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The peer stored it.
    Delivered(Reply),
    /// The peer, or fabric, said no. Retrying will not help.
    Refused(String),
    /// Nothing answered, or it broke off. Worth retrying later.
    Unreachable(String),
}

/// The `fabric:<code>` token fabric puts in its error line.
fn fabric_code(stderr: &str) -> Option<&str> {
    let start = stderr.find("fabric:")? + "fabric:".len();
    let rest = &stderr[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end]).filter(|c| !c.is_empty())
}

/// Map `fabric connect`'s exit status and output to an outcome.
pub fn classify(peer: &str, status: Option<i32>, stdout: &str, stderr: &str) -> Outcome {
    let err_line = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    match status {
        Some(0) => match stdout
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(serde_json::from_str::<Reply>)
        {
            Some(Ok(r)) if r.ok && r.id.is_some() => Outcome::Delivered(r),
            Some(Ok(r)) => {
                let text = r.message.clone().unwrap_or_default();
                if r.code.as_deref() == Some(code::INTERNAL) {
                    Outcome::Unreachable(format!("{peer} could not store the message: {text}"))
                } else {
                    Outcome::Refused(format!("{peer} refused the message: {text}"))
                }
            }
            _ => Outcome::Unreachable(format!(
                "{peer} ended the stream without answering{}",
                if err_line.is_empty() {
                    String::new()
                } else {
                    format!(" ({err_line})")
                }
            )),
        },
        Some(77) => Outcome::Refused(format!(
            "{peer} does not grant {PLUGIN} to this machine (on {peer}: fabric trust add node:<this machine's id> --allow plugin:{PLUGIN})"
        )),
        Some(69) => match fabric_code(stderr) {
            Some("service_not_exposed") => Outcome::Refused(format!(
                "{peer} does not serve {SERVICE} (run `smalltalk fabric install` on {peer})"
            )),
            Some("unknown_peer") => Outcome::Refused(format!(
                "{peer} is not a fabric peer of this machine (add it with `fabric add <node id> {peer}`)"
            )),
            Some("daemon_not_running") => {
                Outcome::Unreachable("the fabric daemon on this machine is not running".into())
            }
            Some(c) => Outcome::Unreachable(format!("{peer} is unreachable ({c})")),
            None => Outcome::Unreachable(format!("{peer} is unreachable: {err_line}")),
        },
        Some(2) => Outcome::Refused(format!("fabric rejected the request: {err_line}")),
        Some(n) => Outcome::Unreachable(format!(
            "fabric connect to {peer} failed with status {n}: {err_line}"
        )),
        None => Outcome::Unreachable(format!("fabric connect to {peer} was killed")),
    }
}

fn spawn_reader(r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = r.take(MAX_LINE).read_to_end(&mut s);
        String::from_utf8_lossy(&s).into_owned()
    })
}

/// Hand `msg` to `mailbox` on fabric peer `peer` over `fabric connect`.
/// Errors only when fabric cannot be run at all.
pub fn deliver(app: &App, peer: &str, mailbox: &str, msg: &Message) -> Result<Outcome> {
    let wait = app.config.fabric.connect_wait_secs.max(0.0);
    let bin = &app.fabric_bin;
    let mut child = Command::new(bin)
        .args(["connect", peer, SERVICE, "--wait", &format!("{wait}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "cannot run {}: not found. Install fabric (https://github.com/myobie/fabric) or set FABRIC_BIN",
                    bin.display()
                )
            } else {
                anyhow!("cannot run {}: {e}", bin.display())
            }
        })?;
    let mut line = serde_json::to_vec(&Frame::for_message(msg, mailbox))?;
    line.push(b'\n');
    let out = spawn_reader(child.stdout.take().expect("piped"));
    let err = spawn_reader(child.stderr.take().expect("piped"));
    if let Some(mut stdin) = child.stdin.take() {
        // fabric may already have exited with an error; that is classified
        // from its status below.
        let _ = stdin.write_all(&line);
    }
    let deadline = Instant::now() + Duration::from_secs_f64(wait) + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Ok(match status {
        None => Outcome::Unreachable(format!("{peer} did not answer in time")),
        Some(s) => classify(peer, s.code(), &stdout, &stderr),
    })
}

/// The fabric exposure argv for this machine: `fabric-smalltalk serve --home
/// HOME`, both absolute, so the daemon needs neither PATH nor
/// SMALLTALK_HOME.
pub fn exposure_argv(program: &Path, home: &Path) -> Vec<String> {
    vec![
        program.display().to_string(),
        "serve".into(),
        "--home".into(),
        home.display().to_string(),
    ]
}

/// The `fabric` arguments that install the exposure.
pub fn install_args(argv: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["expose", SERVICE, "--exec", "--plugin", PLUGIN, "--"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    a.extend(argv.iter().cloned());
    a
}

/// The same exposure as a `config.toml` entry.
pub fn exposure_toml(argv: &[String]) -> String {
    let argv: Vec<String> = argv
        .iter()
        .map(|a| toml_edit::Value::from(a.as_str()).to_string())
        .collect();
    format!(
        "[[exposes]]\nprotocol = \"{SERVICE}\"\nplugin = \"{PLUGIN}\"\ntype = \"exec\"\nargv = [{}]\n",
        argv.join(", ")
    )
}

/// How to let a peer deliver here, as commands and as a `peers.toml` rule.
pub fn trust_hint() -> String {
    format!(
        "Let a peer deliver here (every mailbox, or only some), by command:\n\
         \n  fabric trust add node:<peer id> --label <name> --allow plugin:{PLUGIN}\n  \
         fabric trust add node:<peer id> --label <name> --allow plugin:{PLUGIN}/agent\n\
         \nor in fabric's peers.toml (then `fabric reload-peers`):\n\
         \n  [[trust]]\n  who = \"node:<peer id>\"\n  name = \"<name>\"\n  allow = [\"plugin:{PLUGIN}\"]\n\
         \nMail from that peer arrives as `<sender>@<name>`. For replies to reach it, run\n\
         `smalltalk fabric install` there too and grant this machine the same way.\n"
    )
}

/// The plugin program installed next to `exe`.
pub fn default_program(exe: Option<&Path>) -> Result<PathBuf> {
    let exe = exe.context("cannot find the smalltalk binary; pass --program")?;
    let p = exe
        .parent()
        .context("smalltalk binary has no directory")?
        .join(PROGRAM);
    if !p.exists() {
        bail!(
            "{} not found next to {}; pass --program PATH",
            p.display(),
            exe.display()
        );
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::Home;

    fn app(cfg: &str) -> (tempfile::TempDir, App) {
        let d = tempfile::tempdir().unwrap();
        let a = App::with_config(Home::new(d.path()), Config::parse(cfg).unwrap());
        (d, a)
    }

    fn peer(name: &str, granted: Option<&str>, denied: &str) -> Peer {
        Peer {
            id: "1efd92629caf0e000ed3504bab54d7c6c3d8b386d65b381d1cab593d6788e988".into(),
            name: name.into(),
            parts: granted.map(|g| Parts::from_env_values(g, denied)),
        }
    }

    fn frame(to: &str, from: &str) -> Frame {
        Frame {
            v: VERSION,
            kind: "deliver".into(),
            to: to.into(),
            from: from.into(),
            id: crate::message::new_id(),
            created_at: Utc::now(),
            body: "hi".into(),
            thread: Some("t1".into()),
            in_reply_to: None,
            key: None,
            expects_reply: true,
        }
    }

    fn line(f: &Frame) -> String {
        serde_json::to_string(f).unwrap()
    }

    #[test]
    fn frame_roundtrip_and_shape() {
        let f = frame("agent", "x");
        let s = line(&f);
        assert!(s.contains("\"v\":1"), "{s}");
        assert!(s.contains("\"type\":\"deliver\""), "{s}");
        assert!(!s.contains("in_reply_to"), "{s}");
        assert_eq!(serde_json::from_str::<Frame>(&s).unwrap(), f);
    }

    #[test]
    fn parts_semantics() {
        let p = Parts::from_env_values("all", "secret");
        assert!(p.allows("agent"));
        assert!(!p.allows("secret"));
        let p = Parts::from_env_values("agent, ops", "");
        assert!(p.allows("agent") && p.allows("ops") && !p.allows("other"));
        let p = Parts::from_env_values("", "");
        assert!(!p.allows("agent"));
        let p = Parts::from_env_values("agent", "agent");
        assert!(!p.allows("agent"));
    }

    #[test]
    fn peer_from_env() {
        let vars = |k: &str| -> Option<String> {
            match k {
                "FABRIC_PEER_ID" => Some("abc123".into()),
                "FABRIC_PEER_NAME" => Some("laptop".into()),
                "FABRIC_GRANTED_PARTS" => Some("agent".into()),
                _ => None,
            }
        };
        let p = Peer::from_vars(vars).unwrap();
        assert_eq!(p.machine(), "laptop");
        assert!(p.may("agent") && !p.may("other"));
        assert!(Peer::from_vars(|_| None).is_err());
        // no name: the full node id, which fabric connect accepts
        let p = Peer::from_vars(|k| (k == "FABRIC_PEER_ID").then(|| "abc123".to_string())).unwrap();
        assert_eq!(p.machine(), "abc123");
        // no parts variable: the service was granted whole
        assert!(p.may("anything"));
        assert!(Peer::from_vars(|k| (k == "FABRIC_PEER_ID").then(|| "../x".to_string())).is_err());
    }

    #[test]
    fn handle_rewrites_from_and_keeps_id() {
        let (_d, a) = app("[names.agent]\n");
        let f = frame("agent", "x");
        let r = handle(&a, &peer("laptop", Some("all"), ""), &line(&f));
        assert!(r.ok, "{r:?}");
        assert_eq!(r.id.as_deref(), Some(f.id.as_str()));
        let got = a.store.list_new("agent").unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, f.id);
        assert_eq!(got[0].from, "x@laptop");
        assert_eq!(got[0].thread.as_deref(), Some("t1"));
        assert!(got[0].expects_reply);
        // the same frame again is a duplicate, not a second message
        let r = handle(&a, &peer("laptop", Some("all"), ""), &line(&f));
        assert!(r.ok && r.duplicate);
        assert_eq!(a.store.list_new("agent").unwrap().len(), 1);
    }

    #[test]
    fn handle_never_trusts_a_machine_in_the_frame() {
        let (_d, a) = app("[names.agent]\n");
        let r = handle(
            &a,
            &peer("laptop", Some("all"), ""),
            &line(&frame("agent", "x@desk")),
        );
        assert_eq!(r.code.as_deref(), Some(code::BAD_FRAME));
        // extra fields are ignored, never used as the machine
        let mut v: serde_json::Value = serde_json::to_value(frame("agent", "x")).unwrap();
        v["machine"] = "desk".into();
        v["from_peer"] = "desk".into();
        let r = handle(&a, &peer("", Some("all"), ""), &v.to_string());
        assert!(r.ok);
        let got = a.store.list_new("agent").unwrap();
        assert!(got[0].from.starts_with("x@1efd"), "{}", got[0].from);
    }

    #[test]
    fn handle_enforces_parts_before_existence() {
        let (_d, a) = app("[names.agent]\n[names.ops]\n");
        let p = peer("laptop", Some("agent"), "");
        assert!(handle(&a, &p, &line(&frame("agent", "x"))).ok);
        let r = handle(&a, &p, &line(&frame("ops", "x")));
        assert_eq!(r.code.as_deref(), Some(code::NOT_PERMITTED));
        // not granted and missing: still "not permitted", nothing leaks
        let r = handle(&a, &p, &line(&frame("nobody", "x")));
        assert_eq!(r.code.as_deref(), Some(code::NOT_PERMITTED));
        // granted everything, missing mailbox: unknown, and nothing created
        let r = handle(
            &a,
            &peer("laptop", Some("all"), ""),
            &line(&frame("nobody", "x")),
        );
        assert_eq!(r.code.as_deref(), Some(code::UNKNOWN_MAILBOX));
        assert!(!a.home.inbox("nobody").exists());
        // denied by name wins over all
        let r = handle(
            &a,
            &peer("laptop", Some("all"), "ops"),
            &line(&frame("ops", "x")),
        );
        assert_eq!(r.code.as_deref(), Some(code::NOT_PERMITTED));
        assert!(a.store.list_new("ops").unwrap().is_empty());
    }

    #[test]
    fn handle_bad_frames() {
        let (_d, a) = app("[names.agent]\n");
        let p = peer("laptop", Some("all"), "");
        assert_eq!(
            handle(&a, &p, "not json").code.as_deref(),
            Some(code::BAD_FRAME)
        );
        let mut f = frame("agent", "x");
        f.v = 2;
        assert_eq!(
            handle(&a, &p, &line(&f)).code.as_deref(),
            Some(code::UNSUPPORTED_VERSION)
        );
        assert_eq!(
            handle(&a, &p, r#"{"v":9,"whatever":true}"#).code.as_deref(),
            Some(code::UNSUPPORTED_VERSION)
        );
        let mut f = frame("agent", "x");
        f.id = "../../etc".into();
        assert_eq!(
            handle(&a, &p, &line(&f)).code.as_deref(),
            Some(code::BAD_FRAME)
        );
        let mut f = frame("../agent", "x");
        f.kind = "deliver".into();
        assert_eq!(
            handle(&a, &p, &line(&f)).code.as_deref(),
            Some(code::BAD_FRAME)
        );
        let mut f = frame("agent", "x");
        f.kind = "fetch".into();
        assert_eq!(
            handle(&a, &p, &line(&f)).code.as_deref(),
            Some(code::BAD_FRAME)
        );
    }

    #[test]
    fn serve_reads_one_line_and_answers() {
        let (_d, a) = app("me = \"agent\"\n");
        let input = format!("{}\nignored trailing bytes", line(&frame("agent", "x")));
        let mut out = Vec::new();
        serve(
            &a,
            &peer("laptop", Some("all"), ""),
            input.as_bytes(),
            &mut out,
        )
        .unwrap();
        let r: Reply = serde_json::from_slice(&out).unwrap();
        assert!(r.ok);
        let mut out = Vec::new();
        serve(&a, &peer("laptop", Some("all"), ""), &b""[..], &mut out).unwrap();
        let r: Reply = serde_json::from_slice(&out).unwrap();
        assert_eq!(r.code.as_deref(), Some(code::BAD_FRAME));
    }

    #[test]
    fn mailboxes_are_the_parts() {
        let (_d, a) = app("me = \"nathan\"\n[names.agent]\n[claude]\ndefault_name = \"claude\"\n");
        a.store.ensure_inbox("ops").unwrap();
        let m: Vec<_> = mailboxes(&a).unwrap().into_iter().collect();
        assert_eq!(m, vec!["agent", "claude", "nathan", "ops"]);
    }

    #[test]
    fn classify_exit_statuses() {
        let ok = serde_json::to_string(&Reply::delivered("id1".into(), false, true)).unwrap();
        assert!(matches!(classify("desk", Some(0), &ok, ""), Outcome::Delivered(r) if r.poked));
        let refused = serde_json::to_string(&Reply::error(code::UNKNOWN_MAILBOX, "no x")).unwrap();
        assert!(
            matches!(classify("desk", Some(0), &refused, ""), Outcome::Refused(m) if m.contains("no x"))
        );
        let internal = serde_json::to_string(&Reply::error(code::INTERNAL, "disk full")).unwrap();
        assert!(matches!(
            classify("desk", Some(0), &internal, ""),
            Outcome::Unreachable(_)
        ));
        assert!(matches!(
            classify("desk", Some(0), "", ""),
            Outcome::Unreachable(_)
        ));
        let r = classify(
            "desk",
            Some(77),
            "",
            "Error: fabric:peer_not_permitted_for_service peer may not use smalltalk",
        );
        assert!(
            matches!(&r, Outcome::Refused(m) if m.starts_with("desk does not grant smalltalk to this machine")),
            "{r:?}"
        );
        let r = classify(
            "desk",
            Some(69),
            "",
            "Error: fabric:peer_offline desk is offline",
        );
        assert!(
            matches!(&r, Outcome::Unreachable(m) if m.contains("desk is unreachable (peer_offline)")),
            "{r:?}"
        );
        let r = classify(
            "desk",
            Some(69),
            "",
            "Error: fabric:service_not_exposed nope",
        );
        assert!(
            matches!(&r, Outcome::Refused(m) if m.contains("does not serve smalltalk")),
            "{r:?}"
        );
        let r = classify(
            "desk",
            Some(69),
            "",
            "Error: fabric:unknown_peer unknown peer \"desk\"",
        );
        assert!(
            matches!(&r, Outcome::Refused(m) if m.contains("not a fabric peer")),
            "{r:?}"
        );
        let r = classify("desk", Some(69), "", "Error: fabric:daemon_not_running x");
        assert!(
            matches!(&r, Outcome::Unreachable(m) if m.contains("daemon")),
            "{r:?}"
        );
        assert!(matches!(
            classify("desk", Some(2), "", "usage"),
            Outcome::Refused(_)
        ));
        assert!(matches!(
            classify("desk", Some(1), "", "boom"),
            Outcome::Unreachable(_)
        ));
        assert!(matches!(
            classify("desk", None, "", ""),
            Outcome::Unreachable(_)
        ));
    }

    #[test]
    fn install_snippets_agree() {
        let argv = exposure_argv(Path::new("/opt/bin/fabric-smalltalk"), Path::new("/h/st"));
        assert_eq!(
            install_args(&argv),
            [
                "expose",
                "smalltalk",
                "--exec",
                "--plugin",
                "smalltalk",
                "--",
                "/opt/bin/fabric-smalltalk",
                "serve",
                "--home",
                "/h/st"
            ]
        );
        let t = exposure_toml(&argv);
        let v: toml::Value = toml::from_str(&t).unwrap();
        let e = &v["exposes"][0];
        assert_eq!(e["protocol"].as_str(), Some("smalltalk"));
        assert_eq!(e["plugin"].as_str(), Some("smalltalk"));
        assert_eq!(e["type"].as_str(), Some("exec"));
        let got: Vec<&str> = e["argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert_eq!(got, argv);
    }
}
