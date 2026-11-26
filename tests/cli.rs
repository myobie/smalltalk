mod common;

use common::TestHome;
use serde_json::Value;

#[test]
fn init_writes_config_and_inbox() {
    let h = TestHome::new();
    let out = h.ok(&["init", "--me", "nathan"]);
    assert!(out.trim().ends_with("config.toml"));
    let text = std::fs::read_to_string(h.path("config.toml")).unwrap();
    assert!(text.contains("me = \"nathan\""));
    assert!(h.path("mail/nathan/new").is_dir());
    // re-running with a new name updates in place, keeping comments
    h.ok(&["init", "--me", "nate"]);
    let text2 = std::fs::read_to_string(h.path("config.toml")).unwrap();
    assert!(text2.contains("me = \"nate\""));
    assert!(text2.contains("# smalltalk configuration"));
    assert_eq!(h.ok(&["config", "get", "me"]).trim(), "nate");
}

#[test]
fn config_set_get_unset_and_validation() {
    let h = TestHome::new();
    h.ok(&["config", "set", "delivery.grace_secs", "30"]);
    assert_eq!(h.ok(&["config", "get", "delivery.grace_secs"]).trim(), "30");
    h.ok(&["config", "set", "mcp.allow_tools", r#"["smalltalk_send"]"#]);
    assert!(h.ok(&["config", "show"]).contains("smalltalk_send"));
    assert!(
        !h.run(&["config", "set", "delivery.grace_secs", "soon"])
            .status
            .success()
    );
    assert!(!h.run(&["config", "set", "bogus", "1"]).status.success());
    h.ok(&["config", "unset", "delivery.grace_secs"]);
    assert_eq!(h.ok(&["config", "get", "delivery.grace_secs"]).trim(), "10");
    assert_eq!(
        h.ok(&["config", "path"]).trim(),
        h.path("config.toml").to_str().unwrap()
    );
}

#[test]
fn names_add_list_remove() {
    let h = TestHome::new();
    h.ok(&[
        "names",
        "add",
        "fabric-agent",
        "--description",
        "fabric",
        "--cwd",
        "/src/fabric",
    ]);
    assert!(h.path("mail/fabric-agent/new").is_dir());
    let list = h.ok(&["names", "list"]);
    assert!(
        list.contains("fabric-agent  fabric  (/src/fabric)"),
        "{list}"
    );
    let text = std::fs::read_to_string(h.path("config.toml")).unwrap();
    assert!(text.contains("[names.fabric-agent]"));
    h.ok(&["names", "remove", "fabric-agent"]);
    assert!(h.ok(&["names", "list"]).is_empty());
    assert!(!h.run(&["names", "remove", "fabric-agent"]).status.success());
    assert!(!h.run(&["names", "add", "../x"]).status.success());
}

#[test]
fn send_read_ack_reply() {
    let h = TestHome::new();
    h.ok(&["init", "--me", "nathan"]);
    let id = h.ok(&["send", "agent", "please review", "--expects-reply"]);
    let id = id.trim();
    assert_eq!(id.len(), 36);
    let file = h.path(&format!("mail/agent/new/{id}.json"));
    let m = common::read_json(&file);
    assert_eq!(m["from"], "nathan");
    assert_eq!(m["to"], "agent");
    assert_eq!(m["body"], "please review");
    assert_eq!(m["expects_reply"], true);

    let human = h.ok(&["read", "agent"]);
    assert!(
        human.contains(id) && human.contains("please review") && human.contains("expects reply")
    );

    let json: Value = serde_json::from_str(&h.ok(&["read", "agent", "--json"])).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["status"], "unread");

    // reply as agent goes back to nathan
    let rid = h.ok(&["reply", id, "looks good", "--from", "agent"]);
    let mine: Value = serde_json::from_str(&h.ok(&["read", "--json"])).unwrap();
    assert_eq!(mine[0]["id"], rid.trim());
    assert_eq!(mine[0]["in_reply_to"], id);
    assert_eq!(mine[0]["from"], "agent");

    h.ok(&["ack", id]);
    assert!(h.path(&format!("mail/agent/cur/{id}.json")).exists());
    let unread: Value = serde_json::from_str(&h.ok(&["read", "agent", "--json"])).unwrap();
    assert!(unread.as_array().unwrap().is_empty());
    let all: Value = serde_json::from_str(&h.ok(&["read", "agent", "--all", "--json"])).unwrap();
    assert_eq!(all[0]["status"], "read");
}

#[test]
fn send_json_stdin_and_idempotency_key() {
    let h = TestHome::new();
    let out: Value = serde_json::from_str(&h.ok_stdin(
        &[
            "send", "bob", "-", "--from", "alice", "--key", "k1", "--thread", "t1", "--json",
        ],
        "body from stdin\n",
    ))
    .unwrap();
    assert_eq!(out["duplicate"], false);
    assert_eq!(out["poked"], false);
    let again: Value = serde_json::from_str(&h.ok(&[
        "send",
        "bob",
        "different",
        "--from",
        "alice",
        "--key",
        "k1",
        "--json",
    ]))
    .unwrap();
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["id"], out["id"]);
    let msgs: Value = serde_json::from_str(&h.ok(&["read", "bob", "--json"])).unwrap();
    assert_eq!(msgs.as_array().unwrap().len(), 1);
    assert_eq!(msgs[0]["body"], "body from stdin\n");
    assert_eq!(msgs[0]["thread"], "t1");
    assert_eq!(msgs[0]["key"], "k1");
}

#[test]
fn identity_from_env_and_errors() {
    let h = TestHome::new();
    let out = h.run(&["send", "bob", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no identity"));
    let out = h
        .cmd()
        .env("SMALLTALK_NAME", "envy")
        .args(["send", "bob", "x"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let msgs: Value = serde_json::from_str(&h.ok(&["read", "bob", "--json"])).unwrap();
    assert_eq!(msgs[0]["from"], "envy");
    assert!(
        !h.run(&["send", "../etc", "x", "--from", "a"])
            .status
            .success()
    );
    assert!(
        !h.run(&["ack", "0192f0c4-7c1e-7cc0-8000-000000000000"])
            .status
            .success()
    );
}

#[test]
fn install_claude_merges_settings_file() {
    let h = TestHome::new();
    let settings = h.dir.path().join("settings.json");
    std::fs::write(
        &settings,
        r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"x"}]}]}}"#,
    )
    .unwrap();
    let out = h.ok(&["install-claude", "--settings", settings.to_str().unwrap()]);
    assert!(out.starts_with("updated"));
    let v = common::read_json(&settings);
    assert_eq!(v["model"], "opus");
    assert_eq!(v["crossSessionInbound"], "accept");
    assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(
        v["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "smalltalk hook SessionStart"
    );
    let out = h.ok(&["install-claude", "--settings", settings.to_str().unwrap()]);
    assert!(out.starts_with("unchanged"));
    // --print emits the same snippet a person could provision by hand
    let snippet: Value = serde_json::from_str(&h.ok(&["install-claude", "--print"])).unwrap();
    assert_eq!(snippet["hooks"]["PostToolUse"], v["hooks"]["PostToolUse"]);
    // default path is under $HOME (the temp dir here)
    h.ok(&["install-claude"]);
    assert!(h.dir.path().join(".claude/settings.json").exists());
    h.ok(&[
        "install-claude",
        "--uninstall",
        "--settings",
        settings.to_str().unwrap(),
    ]);
    let v = common::read_json(&settings);
    assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1);
}
