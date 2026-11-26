mod common;

use common::{FakeInbox, FakeSession, TestHome};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

fn setup(grace: u64) -> TestHome {
    let h = TestHome::new();
    let work = h.dir.path().join("work");
    h.write_config(&format!(
        "me = \"nathan\"\n[names.agent]\ncwd = [{:?}]\n[delivery]\ngrace_secs = {grace}\n",
        work.to_str().unwrap()
    ));
    h
}

fn send(h: &TestHome, args: &[&str]) -> Value {
    let mut a = vec!["send"];
    a.extend_from_slice(args);
    a.push("--json");
    serde_json::from_str(&h.ok(&a)).unwrap()
}

fn delivery_state(h: &TestHome, name: &str, id: &str) -> Value {
    common::read_json(&h.path(&format!("delivery/{name}/{id}.json")))
}

#[test]
fn session_start_registers_privately() {
    let h = setup(10);
    let inbox = FakeInbox::start("tok-1");
    let mut s = FakeSession::new(&h, "sess-1");
    s.socket = Some(inbox.path.clone());
    s.token = Some("tok-1".into());
    let out = s
        .hook("SessionStart", "session_start.json")
        .expect("context");
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("`agent`"), "{ctx}");
    let reg_path = h.path("sessions/agent.json");
    assert_eq!(
        std::fs::metadata(&reg_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let reg = common::read_json(&reg_path);
    assert_eq!(reg["session_id"], "sess-1");
    assert_eq!(reg["token"], "tok-1");
    assert_eq!(reg["socket"], inbox.path.to_str().unwrap());
    assert_eq!(reg["transcript_path"], s.transcript.to_str().unwrap());
    assert_eq!(reg["stale"], false);
    // SMALLTALK_NAME overrides the cwd mapping
    let mut s2 = FakeSession::new(&h, "sess-2");
    s2.name_env = Some("other".into());
    s2.hook("SessionStart", "session_start.json").unwrap();
    assert_eq!(
        common::read_json(&h.path("sessions/other.json"))["session_id"],
        "sess-2"
    );
}

#[test]
fn unknown_session_without_mapping_is_ignored() {
    let h = TestHome::new();
    let s = FakeSession::new(&h, "sess-x");
    assert!(s.hook("SessionStart", "session_start.json").is_none());
    assert!(s.hook("Stop", "stop.json").is_none());
    assert!(!h.path("sessions").exists());
}

#[test]
fn socket_delivery_then_stop_handover_then_confirmation() {
    let h = setup(3600);
    let inbox = FakeInbox::start("tok-1");
    let mut s = FakeSession::new(&h, "sess-1");
    s.socket = Some(inbox.path.clone());
    s.token = Some("tok-1".into());
    s.hook("SessionStart", "session_start.json");

    let out = send(
        &h,
        &["agent", "can you check the build?", "--from", "nathan"],
    );
    assert_eq!(out["poked"], true);
    let id = out["id"].as_str().unwrap().to_string();

    // the fake socket got an authed frame for this session with the real
    // sender and the smalltalk id in the text
    let conns = inbox.wait_for(1);
    assert_eq!(conns.len(), 1);
    assert!(conns[0].authed);
    let user = &conns[0].frames[1];
    assert_eq!(user["session_id"], "sess-1");
    assert_eq!(user["priority"], "next");
    let content = user["message"]["content"].as_str().unwrap();
    assert!(
        content.contains("from nathan") && content.contains(&id),
        "{content}"
    );
    let socket_msg_id = user["msg_id"].as_str().unwrap().to_string();

    let st = delivery_state(&h, "agent", &id);
    assert_eq!(st["attempts"][0]["via"], "socket");
    assert_eq!(st["attempts"][0]["socket_msg_id"], socket_msg_id.as_str());
    assert!(st.get("confirmed_at").is_none());

    // fresh socket delivery: Stop waits out the grace period
    assert!(s.hook("Stop", "stop.json").is_none());

    // not taken in after the grace period: Stop hands it over
    h.ok(&["config", "set", "delivery.grace_secs", "0"]);
    let out = s.hook("Stop", "stop.json").expect("block");
    assert_eq!(out["decision"], "block");
    let reason = out["reason"].as_str().unwrap();
    assert!(
        reason.contains(&id) && reason.contains("can you check the build?"),
        "{reason}"
    );
    assert_eq!(
        delivery_state(&h, "agent", &id)["attempts"][1]["via"],
        "stop"
    );

    // stop_hook_active: never block again
    assert!(s.hook("Stop", "stop_active.json").is_none());

    // the transcript now shows the peer message: confirmed, nothing pending
    s.append(
        &json!({"type":"user","origin":{"kind":"peer","from":"unknown","msg_id":socket_msg_id},
                "message":{"role":"user","content":"Another Claude session sent a message:\n..."}})
        .to_string(),
    );
    assert!(s.hook("Stop", "stop.json").is_none());
    let st = delivery_state(&h, "agent", &id);
    assert!(st["confirmed_at"].is_string());
    assert_eq!(st["confirmed_session"], "sess-1");
    assert!(s.hook("PostToolUse", "post_tool_use.json").is_none());
}

#[test]
fn owed_reply_reminders_cap_at_two() {
    let h = setup(0);
    let s = FakeSession::new(&h, "sess-1");
    s.hook("SessionStart", "session_start.json");
    let id = send(
        &h,
        &[
            "agent",
            "what is the status?",
            "--from",
            "nathan",
            "--expects-reply",
        ],
    )["id"]
        .as_str()
        .unwrap()
        .to_string();
    // handed over by Stop, then shows up in the transcript (as a Stop hook
    // blocking-error attachment would)
    let out = s.hook("Stop", "stop.json").unwrap();
    assert!(out["reason"].as_str().unwrap().contains("expects a reply"));
    s.append(&json!({"type":"attachment","attachment":{"type":"hook_blocking_error","blockingError":{"blockingError": format!("... {id} ...")}}}).to_string());

    let r1 = s.hook("Stop", "stop.json").expect("reminder 1");
    assert!(
        r1["reason"].as_str().unwrap().contains("reminder 1 of 2"),
        "{r1}"
    );
    assert!(
        r1["reason"]
            .as_str()
            .unwrap()
            .contains(&format!("smalltalk reply {id}"))
    );
    assert!(s.hook("Stop", "stop_active.json").is_none());
    let r2 = s.hook("Stop", "stop.json").expect("reminder 2");
    assert!(r2["reason"].as_str().unwrap().contains("reminder 2 of 2"));
    assert!(s.hook("Stop", "stop.json").is_none(), "capped at two");
    assert_eq!(delivery_state(&h, "agent", &id)["reminders"], 2);

    // a second message that gets a reply is never reminded about
    let id2 = send(
        &h,
        &[
            "agent",
            "second question",
            "--from",
            "nathan",
            "--expects-reply",
        ],
    )["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(s.hook("Stop", "stop.json").is_some());
    s.append(&format!("{{\"text\":\"{id2}\"}}"));
    h.ok(&["reply", &id2, "all good", "--from", "agent"]);
    assert!(s.hook("Stop", "stop.json").is_none());
    let replies: Value = serde_json::from_str(&h.ok(&["read", "nathan", "--json"])).unwrap();
    assert_eq!(replies[0]["in_reply_to"], id2.as_str());
}

#[test]
fn post_tool_use_adds_context_with_grace() {
    let h = setup(3600);
    // registered without a socket: send cannot poke
    let s = FakeSession::new(&h, "sess-1");
    s.hook("SessionStart", "session_start.json");
    let out = send(&h, &["agent", "fyi", "--from", "nathan"]);
    assert_eq!(out["poked"], false);
    let id = out["id"].as_str().unwrap().to_string();

    // never delivered: hand over right away
    let ctx = s
        .hook("PostToolUse", "post_tool_use.json")
        .expect("context");
    assert_eq!(ctx["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert!(
        ctx["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains(&id)
    );
    // delivered moments ago and not yet confirmed: wait out the grace period
    assert!(s.hook("PostToolUse", "post_tool_use.json").is_none());
    // taken in (Claude records additionalContext as an attachment)
    s.append(&json!({"type":"attachment","attachment":{"type":"hook_additional_context","content":[format!("[smalltalk] Message from nathan to agent (id {id})")]}}).to_string());
    h.ok(&["config", "set", "delivery.grace_secs", "0"]);
    assert!(s.hook("PostToolUse", "post_tool_use.json").is_none());
    assert!(delivery_state(&h, "agent", &id)["confirmed_at"].is_string());
}

#[test]
fn session_start_hands_over_waiting_mail() {
    let h = setup(0);
    let id = send(&h, &["agent", "welcome back", "--from", "nathan"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let s = FakeSession::new(&h, "sess-1");
    let out = s.hook("SessionStart", "session_start.json").unwrap();
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains(&id) && ctx.contains("welcome back"));
    assert_eq!(
        delivery_state(&h, "agent", &id)["attempts"][0]["via"],
        "session_start"
    );
    s.append(&format!("{{\"attachment\":\"{id}\"}}"));
    assert!(s.hook("Stop", "stop.json").is_none());
}

#[test]
fn session_end_marks_stale_and_stops_pokes() {
    let h = setup(0);
    let inbox = FakeInbox::start("tok");
    let mut s = FakeSession::new(&h, "sess-1");
    s.socket = Some(inbox.path.clone());
    s.token = Some("tok".into());
    s.hook("SessionStart", "session_start.json");
    assert!(s.hook("SessionEnd", "session_end.json").is_none());
    let reg = common::read_json(&h.path("sessions/agent.json"));
    assert_eq!(reg["stale"], true);
    assert_eq!(
        send(&h, &["agent", "anyone?", "--from", "nathan"])["poked"],
        false
    );
    assert!(inbox.wait_for(0).is_empty());
}

#[test]
fn bash_children_inherit_the_session_identity() {
    let h = setup(0);
    let s = FakeSession::new(&h, "sess-9");
    s.hook("SessionStart", "session_start.json");
    // a `smalltalk send` run from Claude's Bash tool, elsewhere on disk
    let out = h
        .cmd()
        .env("CLAUDE_CODE_SESSION_ID", "sess-9")
        .args(["send", "nathan", "done", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let mine: Value = serde_json::from_str(&h.ok(&["read", "nathan", "--json"])).unwrap();
    assert_eq!(mine[0]["from"], "agent");
}

#[test]
fn hooks_never_fail() {
    let h = setup(0);
    let s = FakeSession::new(&h, "sess-1");
    // garbage payload
    let out = h.run_stdin(h.cmd(), &["hook", "Stop"], "not json");
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    // unknown event
    let out = h.run_stdin(h.cmd(), &["hook", "Bogus"], "{}");
    assert_eq!(out.status.code(), Some(0));
    // broken config
    h.write_config("this is = = not toml");
    assert!(s.hook("Stop", "stop.json").is_none());
    assert!(s.hook("SessionStart", "session_start.json").is_none());
    let log = std::fs::read_to_string(h.path("hook.log")).unwrap();
    assert!(
        log.contains("hook Stop") && log.contains("hook Bogus"),
        "{log}"
    );
    // unwritable home
    let out = h.run_stdin(
        {
            let mut c = h.cmd();
            c.env("SMALLTALK_HOME", "/dev/null/nope");
            c
        },
        &["hook", "SessionStart"],
        &s.payload("session_start.json"),
    );
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn one_running_session_per_name() {
    let h = setup(10);
    let inbox = FakeInbox::start("tok-1");
    let mut first = FakeSession::new(&h, "sess-1");
    first.socket = Some(inbox.path.clone());
    first.token = Some("tok-1".into());
    first.hook("SessionStart", "session_start.json");

    // A second session for the same name is turned away while the first runs.
    let mut second = FakeSession::new(&h, "sess-2");
    let dead = tempfile::Builder::new()
        .prefix("st")
        .tempdir_in("/tmp")
        .unwrap();
    let dead_sock = dead.path().join("dead.sock");
    drop(std::os::unix::net::UnixListener::bind(&dead_sock).unwrap());
    second.socket = Some(dead_sock.clone());
    second.token = Some("tok-2".into());
    let out = second.hook("SessionStart", "session_start.json").unwrap();
    let ctx = out["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(ctx.contains("already open"), "{ctx}");
    assert_eq!(
        common::read_json(&h.path("sessions/agent.json"))["session_id"],
        "sess-1"
    );

    // The first session's own SessionStart (resume, compact) is not refused.
    let out = first.hook("SessionStart", "session_start.json").unwrap();
    assert!(!out.to_string().contains("already open"));

    // Once the first session is gone (its socket file is left behind but
    // nothing listens), the name can be taken.
    let mut gone = FakeSession::new(&h, "sess-1");
    gone.socket = Some(dead_sock.clone());
    gone.token = Some("tok-1".into());
    gone.hook("SessionStart", "session_start.json"); // sess-1 now points at a dead socket
    let out = second.hook("SessionStart", "session_start.json").unwrap();
    assert!(!out.to_string().contains("already open"), "{out}");
    assert_eq!(
        common::read_json(&h.path("sessions/agent.json"))["session_id"],
        "sess-2"
    );
}
