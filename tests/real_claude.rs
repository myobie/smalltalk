//! End-to-end test against a real Claude Code background session.
//!
//! Ignored by default: it needs an authenticated `claude` CLI on PATH, uses
//! the real ~/.claude for auth, and spends tokens. Run it explicitly with:
//!
//! ```sh
//! cargo test --test real_claude -- --ignored --nocapture
//! ```
//!
//! It starts `claude --bg` with a temporary settings file (hooks pointing at
//! this build, `crossSessionInbound: "accept"`), a temporary SMALLTALK_HOME,
//! and SMALLTALK_NAME=e2e-agent; waits for the session to register; sends it a
//! message that expects a reply; and waits for the reply.

mod common;

use common::TestHome;
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
#[ignore = "drives a real Claude Code session; run with --ignored"]
fn real_claude_session_round_trip() {
    let h = TestHome::new();
    let bin = env!("CARGO_BIN_EXE_smalltalk");
    let bin_dir = std::path::Path::new(bin).parent().unwrap();
    let work = h.dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let mut settings = smalltalk::claude::settings::snippet(bin);
    settings["permissions"] = json!({"allow": ["Bash(smalltalk:*)"]});
    let settings_path = h.dir.path().join("claude-settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&settings).unwrap(),
    )
    .unwrap();

    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let status = Command::new("claude")
        .current_dir(&work)
        .env("SMALLTALK_HOME", h.root())
        .env("SMALLTALK_NAME", "e2e-agent")
        .env("PATH", &path)
        .args(["--bg", "--settings", settings_path.to_str().unwrap()])
        .arg("You are part of an automated test. Wait for smalltalk messages and follow their instructions exactly.")
        .stdin(Stdio::null())
        .status()
        .expect("claude on PATH");
    assert!(status.success(), "claude --bg failed to start");

    // wait for SessionStart to register the session
    let reg_path = h.path("sessions/e2e-agent.json");
    let start = Instant::now();
    while !reg_path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "session never registered"
        );
        std::thread::sleep(Duration::from_millis(500));
    }

    let out = h.ok(&[
        "send",
        "e2e-agent",
        "Reply to this message with exactly the word PONG using the smalltalk reply command shown below.",
        "--from",
        "tester",
        "--expects-reply",
        "--json",
    ]);
    let sent: serde_json::Value = serde_json::from_str(&out).unwrap();
    let id = sent["id"].as_str().unwrap();
    eprintln!("sent {id}, poked: {}", sent["poked"]);

    let reply = h.run(&[
        "wait",
        "tester",
        "--reply-to",
        id,
        "--timeout",
        "300",
        "--json",
    ]);
    // best effort: stop the background session
    if let Ok(reg) = std::fs::read_to_string(&reg_path) {
        let reg: serde_json::Value = serde_json::from_str(&reg).unwrap();
        if let Some(pid) = reg["pid"].as_u64() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
    assert_eq!(reply.status.code(), Some(0), "no reply within 5 minutes");
    let m: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert!(m["body"].as_str().unwrap().contains("PONG"), "{m}");
}
