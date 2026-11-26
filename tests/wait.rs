mod common;

use common::TestHome;
use serde_json::Value;
use std::process::Stdio;
use std::time::{Duration, Instant};

fn wakes_on_send_from_another_process(extra: &[&str]) {
    let h = TestHome::new();
    let mut args = vec![
        "wait",
        "bob",
        "--from",
        "alice",
        "--timeout",
        "20",
        "--json",
    ];
    args.extend_from_slice(extra);
    let child = h
        .cmd()
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(400));
    h.ok(&["send", "bob", "not this one", "--from", "carol"]);
    let start = Instant::now();
    let id = h.ok(&["send", "bob", "this one", "--from", "alice"]);
    let out = child.wait_with_output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let m: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(m["id"], id.trim());
    assert_eq!(m["body"], "this one");
}

#[test]
fn wait_wakes_with_notify() {
    wakes_on_send_from_another_process(&[]);
}

#[test]
fn wait_wakes_with_polling() {
    wakes_on_send_from_another_process(&["--poll"]);
}

#[test]
fn wait_times_out_with_exit_2() {
    let h = TestHome::new();
    let start = Instant::now();
    let out = h.run(&["wait", "bob", "--timeout", "0.5"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(start.elapsed() >= Duration::from_millis(500));
    assert!(out.stdout.is_empty());
}

#[test]
fn wait_reply_to_and_ack() {
    let h = TestHome::new();
    let q = h.ok(&[
        "send",
        "agent",
        "question",
        "--from",
        "nathan",
        "--expects-reply",
    ]);
    let q = q.trim().to_string();
    h.ok(&["send", "nathan", "unrelated", "--from", "agent"]);
    let child = h
        .cmd()
        .args([
            "wait",
            "nathan",
            "--reply-to",
            &q,
            "--timeout",
            "20",
            "--ack",
            "--json",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    h.ok(&["reply", &q, "answer", "--from", "agent"]);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let m: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(m["body"], "answer");
    assert_eq!(m["status"], "read");
    // acked; the unrelated message is still unread
    let unread: Value = serde_json::from_str(&h.ok(&["read", "nathan", "--json"])).unwrap();
    assert_eq!(unread.as_array().unwrap().len(), 1);
    assert_eq!(unread[0]["body"], "unrelated");
}

#[test]
fn wait_returns_existing_unread_unless_new_only() {
    let h = TestHome::new();
    h.ok(&["send", "bob", "already here", "--from", "alice"]);
    let out = h.run(&["wait", "bob", "--timeout", "5"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).contains("already here"));
    let out = h.run(&["wait", "bob", "--timeout", "0.3", "--new-only"]);
    assert_eq!(out.status.code(), Some(2));
}
