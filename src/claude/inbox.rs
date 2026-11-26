//! Claude Code's per-session inbox socket (verified against CLI 2.1.332).
//!
//! This protocol is undocumented; everything that depends on its shape lives
//! in this module.
//!
//! A session exposes a unix socket at `$CLAUDE_CODE_MESSAGING_SOCKET`. A
//! client connects, writes newline-delimited JSON frames, then half-closes:
//!
//! ```text
//! {"type":"auth","token":"<CLAUDE_CODE_MESSAGING_TOKEN>"}
//! {"msgV":1,"msg_id":"<uuid>","type":"user","message":{"role":"user","content":"<text>"},"priority":"next","session_id":"<CLAUDE_CODE_SESSION_ID>"}
//! ```
//!
//! The session accepts only if its settings have
//! `"crossSessionInbound": "accept"`. Accepted messages show up in the
//! transcript as a user event with `origin.kind == "peer"` and
//! `origin.msg_id == <msg_id>` (or, if the session was busy, as a queued
//! command attachment containing the text). The sender shows as "unknown",
//! so callers put the real sender inside the text.

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn auth_frame(token: &str) -> Value {
    json!({"type": "auth", "token": token})
}

pub fn user_frame(msg_id: &str, session_id: &str, text: &str) -> Value {
    json!({
        "msgV": 1,
        "msg_id": msg_id,
        "type": "user",
        "message": {"role": "user", "content": text},
        "priority": "next",
        "session_id": session_id,
    })
}

/// The exact bytes written to the socket.
pub fn encode(token: &str, msg_id: &str, session_id: &str, text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for frame in [auth_frame(token), user_frame(msg_id, session_id, text)] {
        out.extend_from_slice(frame.to_string().as_bytes());
        out.push(b'\n');
    }
    out
}

/// Deliver `text` to a session. Returns once the frames are written and the
/// write side is shut down; acceptance is only observable in the transcript.
/// The whole exchange is bounded by `timeout`.
pub fn deliver(
    socket: &Path,
    token: &str,
    session_id: &str,
    msg_id: &str,
    text: &str,
    timeout: Duration,
) -> Result<()> {
    let bytes = encode(token, msg_id, session_id, text);
    let socket: PathBuf = socket.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut stream = UnixStream::connect(&socket)
                .with_context(|| format!("connecting to {}", socket.display()))?;
            stream.set_write_timeout(Some(timeout))?;
            stream.write_all(&bytes)?;
            stream.flush()?;
            stream.shutdown(std::net::Shutdown::Write)?;
            Ok(())
        })();
        let _ = tx.send(result);
    });
    rx.recv_timeout(timeout)
        .map_err(|_| anyhow!("timed out delivering to inbox socket"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    #[test]
    fn frames_have_expected_shape() {
        let bytes = encode("tok", "mid", "sid", "hello\nworld");
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.split_terminator('\n').collect();
        assert_eq!(lines.len(), 2, "newline in content must be escaped");
        let auth: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(auth, json!({"type":"auth","token":"tok"}));
        let user: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(user["msgV"], 1);
        assert_eq!(user["msg_id"], "mid");
        assert_eq!(user["type"], "user");
        assert_eq!(user["message"]["role"], "user");
        assert_eq!(user["message"]["content"], "hello\nworld");
        assert_eq!(user["priority"], "next");
        assert_eq!(user["session_id"], "sid");
        // auth must come first
        assert!(text.starts_with("{\"type\":\"auth\""));
    }

    #[test]
    fn delivers_to_a_listening_socket() {
        let dir = tempfile::Builder::new()
            .prefix("st")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // reading to EOF proves the client half-closed
            BufReader::new(stream)
                .lines()
                .map(|l| l.unwrap())
                .collect::<Vec<_>>()
        });
        deliver(&path, "tok", "sid", "mid", "hi", Duration::from_secs(2)).unwrap();
        let lines = server.join().unwrap();
        assert_eq!(lines.len(), 2);
        let user: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(user["message"]["content"], "hi");
    }

    #[test]
    fn missing_socket_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let r = deliver(
            &dir.path().join("nope.sock"),
            "t",
            "s",
            "m",
            "x",
            Duration::from_millis(200),
        );
        assert!(r.is_err());
    }
}
