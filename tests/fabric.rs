//! Mail to `name@peer` against a fake `fabric` (FABRIC_BIN): exit-status
//! mapping, the outbox, bounces, the plugin side and install. The real
//! two-daemon test is tests/fabric_e2e.rs.

mod common;

use common::TestHome;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PEER_ID: &str = "1efd92629caf0e000ed3504bab54d7c6c3d8b386d65b381d1cab593d6788e988";

/// A fake fabric in its own dir. `mode` decides what `connect` does: `ok`
/// answers like a smalltalk plugin, `refuse` exits 77, `down` exits 69.
struct FakeFabric {
    dir: PathBuf,
}

impl FakeFabric {
    fn new(h: &TestHome) -> FakeFabric {
        let dir = h.dir.path().join("fakefabric");
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fabric");
        std::fs::write(
            &script,
            r#"#!/bin/sh
d=$(dirname "$0")
echo "$@" >> "$d/args"
if [ "$1" != "connect" ]; then exit 0; fi
cat > "$d/frame"
cat "$d/frame" >> "$d/frames"
case $(cat "$d/mode") in
ok) id=$(sed -n 's/.*"id":"\([^"]*\)".*/\1/p' "$d/frame"); printf '{"v":1,"ok":true,"id":"%s","poked":true}\n' "$id";;
unknown) printf '{"v":1,"ok":false,"code":"unknown_mailbox","message":"there is no mailbox here"}\n';;
refuse) echo "Error: fabric:peer_not_permitted_for_service not permitted" >&2; exit 77;;
down) echo "Error: fabric:peer_offline desk is offline" >&2; exit 69;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let f = FakeFabric { dir };
        f.mode("ok");
        f
    }

    fn mode(&self, m: &str) {
        std::fs::write(self.dir.join("mode"), m).unwrap();
    }

    fn bin(&self) -> PathBuf {
        self.dir.join("fabric")
    }

    fn frames(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("frames"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn args(&self) -> String {
        std::fs::read_to_string(self.dir.join("args")).unwrap_or_default()
    }
}

fn run(h: &TestHome, f: &FakeFabric, args: &[&str]) -> std::process::Output {
    h.cmd()
        .env("FABRIC_BIN", f.bin())
        .args(args)
        .output()
        .unwrap()
}

fn ok(h: &TestHome, f: &FakeFabric, args: &[&str]) -> String {
    let out = run(h, f, args);
    assert!(
        out.status.success(),
        "smalltalk {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn outbox(h: &TestHome, f: &FakeFabric) -> Vec<Value> {
    serde_json::from_str::<Vec<Value>>(&ok(h, f, &["outbox", "--json"])).unwrap()
}

#[test]
fn delivered_send_writes_one_frame_and_records_sent() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    let out: Value = serde_json::from_str(&ok(
        &h,
        &f,
        &[
            "send",
            "agent@desk",
            "hi",
            "--from",
            "x",
            "--expects-reply",
            "--json",
        ],
    ))
    .unwrap();
    assert_eq!(out["to"], "agent@desk");
    assert_eq!(out["queued"], false);
    assert_eq!(out["poked"], true);
    let frames = f.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["v"], 1);
    assert_eq!(frames[0]["to"], "agent");
    assert_eq!(frames[0]["from"], "x");
    assert_eq!(frames[0]["id"], out["id"]);
    assert_eq!(frames[0]["expects_reply"], true);
    assert!(
        f.args().starts_with("connect desk smalltalk --wait 5"),
        "{}",
        f.args()
    );
    assert!(
        h.path(&format!("sent/{}.json", out["id"].as_str().unwrap()))
            .exists()
    );
    // nothing lands in a local inbox
    assert!(!h.path("mail/agent@desk").exists());
}

#[test]
fn refusal_is_an_error_and_is_not_queued() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    f.mode("refuse");
    let out = run(&h, &f, &["send", "agent@desk", "hi", "--from", "x"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("desk does not grant smalltalk to this machine"),
        "{err}"
    );
    assert!(outbox(&h, &f).is_empty());

    f.mode("unknown");
    let out = run(&h, &f, &["send", "nobody@desk", "hi", "--from", "x"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no mailbox"));
    assert!(outbox(&h, &f).is_empty());
}

#[test]
fn unreachable_queues_then_retry_delivers() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    f.mode("down");
    let out = run(
        &h,
        &f,
        &["send", "agent@desk", "hi", "--from", "x", "--json"],
    );
    assert!(out.status.success());
    let sent: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(sent["queued"], true);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("desk is unreachable"), "{err}");
    assert!(err.contains("outbox"), "{err}");
    let q = outbox(&h, &f);
    assert_eq!(q.len(), 1);
    assert_eq!(q[0]["message"]["id"], sent["id"]);
    assert!(ok(&h, &f, &["status"]).contains("outbox: 1 queued, 0 dead"));

    // still down: stays queued, one more attempt
    let r: Vec<Value> = serde_json::from_str(&ok(&h, &f, &["outbox", "retry", "--json"])).unwrap();
    assert_eq!(r[0]["result"], "still_queued");
    assert_eq!(outbox(&h, &f)[0]["attempts"], 2);

    f.mode("ok");
    let r: Vec<Value> = serde_json::from_str(&ok(&h, &f, &["outbox", "retry", "--json"])).unwrap();
    assert_eq!(r[0]["result"], "delivered");
    assert!(outbox(&h, &f).is_empty());
    // every attempt carried the same id, so the receiver can dedupe
    let ids: Vec<_> = f.frames().iter().map(|x| x["id"].clone()).collect();
    assert_eq!(ids.len(), 3);
    assert!(ids.iter().all(|i| *i == sent["id"]));
}

#[test]
fn refused_on_retry_bounces_to_the_sender() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    f.mode("down");
    let sent: Value = serde_json::from_str(&ok(
        &h,
        &f,
        &["send", "agent@desk", "hello", "--from", "x", "--json"],
    ))
    .unwrap();
    let id = sent["id"].as_str().unwrap();
    f.mode("refuse");
    let r: Vec<Value> = serde_json::from_str(&ok(&h, &f, &["outbox", "retry", "--json"])).unwrap();
    assert_eq!(r[0]["result"], "refused");
    assert!(outbox(&h, &f).is_empty());
    // the bounce answers the original, so a waiting sender wakes up
    let m: Value = serde_json::from_str(&ok(
        &h,
        &f,
        &["wait", "x", "--reply-to", id, "--timeout", "5", "--json"],
    ))
    .unwrap();
    assert_eq!(m["from"], "smalltalk");
    assert!(
        m["body"]
            .as_str()
            .unwrap()
            .contains("does not grant smalltalk")
    );
    assert!(m["body"].as_str().unwrap().contains("hello"));
}

#[test]
fn dead_letter_commands() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    let dead = |h: &TestHome| -> Vec<Value> {
        serde_json::from_str(&ok(h, &f, &["outbox", "dead", "--json"])).unwrap()
    };
    // two messages refused on retry become dead letters
    f.mode("down");
    let a = ok(&h, &f, &["send", "agent@desk", "one", "--from", "x"]);
    let b = ok(&h, &f, &["send", "agent@desk", "two", "--from", "x"]);
    f.mode("refuse");
    ok(&h, &f, &["outbox", "retry"]);
    assert_eq!(dead(&h).len(), 2);
    assert_eq!(dead(&h)[0]["kind"], "refused");
    assert!(ok(&h, &f, &["status"]).contains("outbox: 0 queued, 2 dead"));
    // retry one by id once the peer accepts
    f.mode("ok");
    let r: Vec<Value> = serde_json::from_str(&ok(
        &h,
        &f,
        &["outbox", "dead", "retry", a.trim(), "--json"],
    ))
    .unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["result"], "delivered");
    assert_eq!(r[0]["id"], a.trim());
    assert_eq!(dead(&h).len(), 1);
    // drop the rest
    let out: Value =
        serde_json::from_str(&ok(&h, &f, &["outbox", "dead", "drop", "--all", "--json"])).unwrap();
    assert_eq!(out["dropped"], serde_json::json!([b.trim()]));
    assert!(dead(&h).is_empty());
    // an id or --all is required, not both
    assert!(!run(&h, &f, &["outbox", "dead", "drop"]).status.success());
    assert!(
        !run(&h, &f, &["outbox", "dead", "retry", a.trim(), "--all"])
            .status
            .success()
    );
    assert!(
        !run(&h, &f, &["outbox", "dead", "drop", a.trim()])
            .status
            .success()
    );
}

#[test]
fn later_runs_retry_the_outbox_in_the_background() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    h.write_config("[fabric]\nretry_secs = 0\n");
    f.mode("down");
    ok(&h, &f, &["send", "agent@desk", "hi", "--from", "x"]);
    assert_eq!(outbox(&h, &f).len(), 1);
    f.mode("ok");
    ok(&h, &f, &["read", "x"]);
    let start = Instant::now();
    while !outbox(&h, &f).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "background retry did not deliver"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn drop_removes_a_queued_message() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    f.mode("down");
    let id = ok(&h, &f, &["send", "agent@desk", "hi", "--from", "x"]);
    ok(&h, &f, &["outbox", "drop", id.trim()]);
    assert!(outbox(&h, &f).is_empty());
    assert!(!run(&h, &f, &["outbox", "drop", id.trim()]).status.success());
}

#[test]
fn remote_reply_goes_back_over_fabric_and_clears_owed() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    // a message that arrived from x@laptop
    h.write_config("[names.agent]\n");
    let frame = serde_json::json!({
        "v": 1, "type": "deliver", "to": "agent", "from": "x",
        "id": "0192f0c4-7c1e-7cc0-8000-000000000001",
        "created_at": "2026-11-28T10:00:00Z", "body": "q?", "expects_reply": true
    });
    let mut c = h.cmd();
    c.env("FABRIC_PEER_ID", PEER_ID)
        .env("FABRIC_PEER_NAME", "laptop")
        .env("FABRIC_GRANTED_PARTS", "all");
    let out = h.run_stdin(c, &["fabric", "serve"], &format!("{frame}\n"));
    assert!(out.status.success());
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["ok"], true, "{reply}");
    let inbox: Vec<Value> =
        serde_json::from_str(&ok(&h, &f, &["read", "agent", "--json"])).unwrap();
    assert_eq!(inbox[0]["from"], "x@laptop");

    ok(
        &h,
        &f,
        &[
            "reply",
            "0192f0c4-7c1e-7cc0-8000-000000000001",
            "a!",
            "--from",
            "agent",
        ],
    );
    let frames = f.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["to"], "x");
    assert_eq!(frames[0]["from"], "agent");
    assert_eq!(
        frames[0]["in_reply_to"],
        "0192f0c4-7c1e-7cc0-8000-000000000001"
    );
    assert_eq!(frames[0]["thread"], "0192f0c4-7c1e-7cc0-8000-000000000001");
    assert!(f.args().starts_with("connect laptop smalltalk"));
}

#[test]
fn plugin_binary_serves_and_lists_parts() {
    let h = TestHome::new();
    h.write_config("me = \"nathan\"\n[names.agent]\n");
    let plugin = env!("CARGO_BIN_EXE_fabric-smalltalk");
    let home = h.root();
    let out = std::process::Command::new(plugin)
        .args(["parts", "--json", "--", "--home", home.to_str().unwrap()])
        .env_remove("SMALLTALK_HOME")
        .output()
        .unwrap();
    assert!(out.status.success());
    let parts: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parts, vec!["agent", "nathan"]);

    let frame = serde_json::json!({
        "v": 1, "type": "deliver", "to": "agent", "from": "x",
        "id": "0192f0c4-7c1e-7cc0-8000-000000000002",
        "created_at": "2026-11-28T10:00:00Z", "body": "hi"
    });
    let mut c = std::process::Command::new(plugin);
    c.env_remove("SMALLTALK_HOME")
        .env("FABRIC_PEER_ID", PEER_ID)
        .env("FABRIC_PEER_NAME", "")
        .env("FABRIC_GRANTED_PARTS", "nathan")
        .env("FABRIC_DENIED_PARTS", "");
    let out = h.run_stdin(
        c,
        &["serve", "--home", home.to_str().unwrap()],
        &format!("{frame}\n"),
    );
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["code"], "not_permitted", "{reply}");
    assert!(
        !h.path("mail/agent/new/0192f0c4-7c1e-7cc0-8000-000000000002.json")
            .exists()
    );

    // without fabric's environment it refuses to run
    let out = std::process::Command::new(plugin)
        .args(["serve", "--home", home.to_str().unwrap()])
        .env_remove("FABRIC_PEER_ID")
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn install_runs_fabric_expose_and_prints_the_file_equivalent() {
    let h = TestHome::new();
    let f = FakeFabric::new(&h);
    let printed = ok(&h, &f, &["fabric", "install", "--print"]);
    assert!(printed.contains("[[exposes]]"), "{printed}");
    assert!(printed.contains("plugin = \"smalltalk\""), "{printed}");
    assert!(printed.contains("fabric-smalltalk"), "{printed}");
    assert!(printed.contains("--allow plugin:smalltalk"), "{printed}");
    assert!(f.args().is_empty(), "--print runs nothing");

    let out = ok(&h, &f, &["fabric", "install"]);
    assert!(out.contains("[[trust]]"), "{out}");
    let args = f.args();
    let home = std::fs::canonicalize(h.root()).unwrap();
    assert!(
        args.starts_with("expose smalltalk --exec --plugin smalltalk -- "),
        "{args}"
    );
    assert!(
        args.trim_end()
            .ends_with(&format!("fabric-smalltalk serve --home {}", home.display())),
        "{args}"
    );
    ok(&h, &f, &["fabric", "install", "--uninstall"]);
    assert!(f.args().contains("unexpose smalltalk"));
}
