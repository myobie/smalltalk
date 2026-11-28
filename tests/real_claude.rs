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
//!
//! `real_claude_over_fabric` does the same across two fabric daemons (see
//! tests/common/fabric.rs): the message goes `e2e-fabric-agent@desk` from the
//! other machine, and the session's reply comes back over fabric.

mod common;

use common::TestHome;
use common::fabric::{Machine, Network, bins};
use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A running `claude --bg` session; stopped and removed on drop.
struct Claude {
    bg_id: String,
}

impl Drop for Claude {
    fn drop(&mut self) {
        if !self.bg_id.is_empty() {
            let _ = Command::new("claude").args(["stop", &self.bg_id]).status();
            let _ = Command::new("claude").args(["rm", &self.bg_id]).status();
        }
    }
}

/// Start a background Claude session named `name` whose smalltalk lives in
/// `h`, with `extra_env` in its settings, and wait until it registers.
fn start_claude(h: &TestHome, name: &str, extra_env: &[(&str, String)]) -> Claude {
    let bin = env!("CARGO_BIN_EXE_smalltalk");
    let bin_dir = std::path::Path::new(bin).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut settings = smalltalk::claude::settings::snippet(bin);
    settings["permissions"] = json!({"allow": ["Bash(smalltalk:*)"]});
    // A `claude --bg` session does not inherit the environment of the process
    // that started it (the supervisor spawns it), so the name, home and PATH
    // must travel in the settings file's `env` block.
    let mut env = json!({
        "SMALLTALK_HOME": h.root().to_str().unwrap(),
        "SMALLTALK_NAME": name,
        "PATH": path,
    });
    for (k, v) in extra_env {
        env[*k] = json!(v);
    }
    settings["env"] = env;
    let settings_path = h.dir.path().join("claude-settings.json");
    std::fs::write(
        &settings_path,
        serde_json::to_string_pretty(&settings).unwrap(),
    )
    .unwrap();

    // Run where Claude already trusts the folder (a new folder stops at the
    // trust dialog), on a small model, without this process's own CLAUDE_*
    // variables: inherited ones make the child a sub-session with transcripts
    // switched off.
    let cwd = std::env::var("SMALLTALK_E2E_CWD")
        .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string());
    let mut command = Command::new("claude");
    for (key, _) in std::env::vars() {
        if key.starts_with("CLAUDE") {
            command.env_remove(key);
        }
    }
    let output = command
        .current_dir(&cwd)
        .env("SMALLTALK_HOME", h.root())
        .env("SMALLTALK_NAME", name)
        .env("PATH", &path)
        .args(["--bg", "--model", "haiku", "--name", &format!("smalltalk-{name}"), "--settings", settings_path.to_str().unwrap()])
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
    let claude = Claude { bg_id };

    // wait for SessionStart to register the session
    let reg_path = h.path(&format!("sessions/{name}.json"));
    let start = Instant::now();
    while !reg_path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "session never registered"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    claude
}

const ASK: &str = "Reply to this message with exactly the word PONG using the smalltalk reply command shown below.";

#[test]
#[ignore = "drives a real Claude Code session; run with --ignored"]
fn real_claude_session_round_trip() {
    let h = TestHome::new();
    let claude = start_claude(&h, "e2e-agent", &[]);
    let out = h.ok(&[
        "send",
        "e2e-agent",
        ASK,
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
    drop(claude);
    assert_eq!(reply.status.code(), Some(0), "no reply within 5 minutes");
    let m: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert!(m["body"].as_str().unwrap().contains("PONG"), "{m}");
}

#[test]
#[ignore = "drives a real Claude Code session over two fabric daemons; run with --ignored"]
fn real_claude_over_fabric() {
    let Some(bins) = bins() else { return };
    let dir = tempfile::Builder::new()
        .prefix("stf")
        .tempdir_in("/tmp")
        .unwrap();
    let net = Network::start(&bins.network, dir.path());
    let mut laptop = Machine::new("laptop", &bins.fabric, dir.path().join("a"), &net.toml);
    let mut desk = Machine::new("desk", &bins.fabric, dir.path().join("b"), &net.toml);
    laptop.start(&net);
    desk.start(&net);
    desk.grant(&laptop, "laptop", "plugin:smalltalk");
    laptop.grant(&desk, "desk", "plugin:smalltalk");
    laptop.ok(&["init", "--me", "tester"]);
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "20"]);
    desk.ok(&["config", "set", "fabric.connect_wait_secs", "20"]);
    laptop.ok(&["fabric", "install"]);
    desk.ok(&["fabric", "install"]);

    // The session's own `smalltalk reply` must find desk's fabric.
    let claude = start_claude(
        &desk.st,
        "e2e-fabric-agent",
        &[
            ("FABRIC_BIN", desk.fabric.display().to_string()),
            ("FABRIC_HOME", desk.home.display().to_string()),
        ],
    );
    let sent: serde_json::Value = serde_json::from_str(&laptop.ok(&[
        "send",
        "e2e-fabric-agent@desk",
        ASK,
        "--expects-reply",
        "--json",
    ]))
    .unwrap();
    let id = sent["id"].as_str().unwrap().to_string();
    eprintln!("sent {id} over fabric, poked: {}", sent["poked"]);
    assert_eq!(sent["queued"], false, "{sent}");
    let reply = laptop.smalltalk(&[
        "wait",
        "tester",
        "--reply-to",
        &id,
        "--timeout",
        "300",
        "--json",
    ]);
    drop(claude);
    assert_eq!(
        reply.status.code(),
        Some(0),
        "no reply over fabric within 5 minutes{}{}",
        desk.log_tail(),
        laptop.log_tail()
    );
    let m: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(m["from"], "e2e-fabric-agent@desk", "{m}");
    assert!(m["body"].as_str().unwrap().contains("PONG"), "{m}");
}
