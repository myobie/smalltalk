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
    // A `claude --bg` session does not inherit the environment of the process
    // that started it (the supervisor spawns it), so the name, home and PATH
    // must travel in the settings file's `env` block.
    settings["env"] = json!({
        "SMALLTALK_HOME": h.root().to_str().unwrap(),
        "SMALLTALK_NAME": "e2e-agent",
        "PATH": format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default()),
    });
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
    // Run where Claude already trusts the folder (a new folder stops at the
    // trust dialog), on a small model, without this process's own CLAUDE_*
    // variables: inherited ones make the child a sub-session with transcripts
    // switched off.
    let cwd = std::env::var("SMALLTALK_E2E_CWD")
        .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string());
    let _ = &work;
    let mut command = Command::new("claude");
    for (key, _) in std::env::vars() {
        if key.starts_with("CLAUDE") {
            command.env_remove(key);
        }
    }
    let output = command
        .current_dir(&cwd)
        .env("SMALLTALK_HOME", h.root())
        .env("SMALLTALK_NAME", "e2e-agent")
        .env("PATH", &path)
        .args(["--bg", "--model", "haiku", "--name", "smalltalk-e2e", "--settings", settings_path.to_str().unwrap()])
        .arg("You are part of an automated test. Wait for smalltalk messages and follow their instructions exactly.")
        .stdin(Stdio::null())
        .output()
        .expect("claude on PATH");
    assert!(
        output.status.success(),
        "claude --bg failed to start: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8_lossy(&output.stdout).to_string();
    let bg_id = printed
        .lines()
        .find_map(|line| line.split(" · ").nth(1).map(|id| id.trim().to_string()))
        .unwrap_or_default();
    eprintln!("background session {bg_id:?}");
    let stop = |id: &str| {
        if !id.is_empty() {
            let _ = Command::new("claude").args(["stop", id]).status();
            let _ = Command::new("claude").args(["rm", id]).status();
        }
    };

    // wait for SessionStart to register the session
    let reg_path = h.path("sessions/e2e-agent.json");
    let start = Instant::now();
    while !reg_path.exists() {
        if start.elapsed() > Duration::from_secs(120) {
            stop(&bg_id);
            panic!("session never registered");
        }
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
    stop(&bg_id);
    assert_eq!(reply.status.code(), Some(0), "no reply within 5 minutes");
    let m: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert!(m["body"].as_str().unwrap().contains("PONG"), "{m}");
}
