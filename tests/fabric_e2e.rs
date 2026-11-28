//! End to end over real fabric: two daemons, two smalltalk homes, one
//! machine (see tests/common/fabric.rs for how fabric is found).

mod common;

use common::fabric::{Machine, Network, bins};
use common::{FakeInbox, FakeSession, TestHome};
use serde_json::Value;
use std::time::{Duration, Instant};

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("{e}: {s}"))
}

fn message(st: &TestHome, name: &str, id: &str) -> Value {
    common::read_json(&st.path(&format!("mail/{name}/new/{id}.json")))
}

#[test]
fn mail_over_real_fabric() {
    let Some(bins) = bins() else { return };
    let dir = tempfile::Builder::new()
        .prefix("stf")
        .tempdir_in("/tmp")
        .unwrap();
    let net = Network::start(&bins.network, dir.path());
    // `laptop` sends, `desk` receives; those are the names each gives the other.
    let mut laptop = Machine::new("laptop", &bins.fabric, dir.path().join("a"), &net.toml);
    let mut desk = Machine::new("desk", &bins.fabric, dir.path().join("b"), &net.toml);
    laptop.start(&net);
    desk.start(&net);
    desk.grant(&laptop, "laptop", "plugin:smalltalk");
    laptop.grant(&desk, "desk", "plugin:smalltalk");
    laptop.ok(&["init", "--me", "x"]);
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "20"]);
    desk.ok(&["names", "add", "agent"]);
    desk.ok(&["names", "add", "other"]);
    let out = laptop.ok(&["fabric", "install"]);
    assert!(out.contains("plugin:smalltalk"), "{out}");
    desk.ok(&["fabric", "install"]);
    assert!(
        desk.fabric_ok(&["plugin", "list"]).contains("smalltalk"),
        "the exposure is a plugin instance"
    );

    // A live (fake) Claude session holds `agent` on desk.
    let inbox = FakeInbox::start("tok");
    let mut session = FakeSession::new(&desk.st, "sess-desk");
    session.socket = Some(inbox.path.clone());
    session.token = Some("tok".into());
    session.name_env = Some("agent".into());
    session.hook("SessionStart", "session_start.json");

    // 1. send agent@desk: lands in desk's maildir from x@laptop, and the
    //    session is poked like local mail.
    let sent = json(&laptop.ok(&[
        "send",
        "agent@desk",
        "hi over fabric",
        "--expects-reply",
        "--json",
    ]));
    assert_eq!(sent["queued"], false, "{sent}");
    assert_eq!(sent["poked"], true, "{sent}");
    let id = sent["id"].as_str().unwrap().to_string();
    let got = message(&desk.st, "agent", &id);
    assert_eq!(got["from"], "x@laptop");
    assert_eq!(got["to"], "agent");
    assert_eq!(got["body"], "hi over fabric");
    assert_eq!(got["expects_reply"], true);
    let conns = inbox.wait_for(1);
    let text = conns[0].frames[1]["message"]["content"].as_str().unwrap();
    assert!(
        text.contains("from x@laptop") && text.contains(&id),
        "{text}"
    );

    // 2. reply from desk comes back to laptop, threaded on the same id.
    let r = json(&desk.ok(&["reply", &id, "hello back", "--from", "agent", "--json"]));
    assert_eq!(r["to"], "x@laptop");
    let back = json(&laptop.ok(&["wait", "x", "--reply-to", &id, "--timeout", "30", "--json"]));
    assert_eq!(back["from"], "agent@desk");
    assert_eq!(back["body"], "hello back");
    assert_eq!(back["in_reply_to"], id.as_str());
    assert_eq!(back["thread"], id.as_str());

    // 3. an unknown mailbox is refused, not queued.
    let err = laptop.fails(&["send", "nobody@desk", "?"]);
    assert!(err.contains("no mailbox \"nobody\""), "{err}");

    // 4. a part-level grant: agent yes, other no.
    desk.grant(&laptop, "laptop", "plugin:smalltalk/agent");
    let ok = json(&laptop.ok(&["send", "agent@desk", "still ok", "--json"]));
    assert!(message(&desk.st, "agent", ok["id"].as_str().unwrap())["from"] == "x@laptop");
    let err = laptop.fails(&["send", "other@desk", "not for you"]);
    assert!(
        err.contains("does not grant you the mailbox \"other\""),
        "{err}"
    );
    assert!(
        desk.st
            .path("mail/other/new")
            .read_dir()
            .unwrap()
            .next()
            .is_none()
    );

    // 5. no smalltalk grant at all: a clear refusal.
    desk.grant(&laptop, "laptop", "echo");
    let err = laptop.fails(&["send", "agent@desk", "refused"]);
    assert!(
        err.contains("desk does not grant smalltalk to this machine"),
        "{err}"
    );
    let queued: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "--json"])).unwrap();
    assert!(queued.is_empty(), "refusals are not queued");

    // 6. desk goes down: the message waits in the outbox, and a retry after
    //    desk is back delivers it with the same id.
    desk.grant(&laptop, "laptop", "plugin:smalltalk");
    desk.stop();
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "1"]);
    let out = laptop.smalltalk(&["send", "agent@desk", "while you were away", "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let away = json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(away["queued"], true, "{away}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("desk is unreachable") && err.contains("outbox"),
        "{err}"
    );
    let away_id = away["id"].as_str().unwrap().to_string();
    let queued: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "--json"])).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["message"]["id"], away_id.as_str());

    desk.start(&net);
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "20"]);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let r: Vec<Value> =
            serde_json::from_str(&laptop.ok(&["outbox", "retry", "--json"])).unwrap();
        if r.is_empty() || r[0]["result"] == "delivered" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the outbox never delivered: {r:?}{}",
            desk.log_tail()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let queued: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "--json"])).unwrap();
    assert!(queued.is_empty());
    let got = message(&desk.st, "agent", &away_id);
    assert_eq!(got["body"], "while you were away");
    assert_eq!(got["from"], "x@laptop");

    // 7. desk down past outbox_max_age: the message becomes a dead letter and
    //    the sender gets a notice; with desk back, `outbox dead retry`
    //    delivers it.
    desk.stop();
    laptop.ok(&["config", "set", "fabric.outbox_max_age", "2s"]);
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "1"]);
    let late = json(&laptop.ok(&["send", "agent@desk", "too late?", "--json"]));
    assert_eq!(late["queued"], true, "{late}");
    let late_id = late["id"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(2500));
    let r: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "retry", "--json"])).unwrap();
    assert_eq!(r[0]["result"], "expired", "{r:?}");
    assert!(
        r[0]["reason"]
            .as_str()
            .unwrap()
            .contains("expired after 2s"),
        "{r:?}"
    );
    let dead: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "dead", "--json"])).unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0]["message"]["id"], late_id.as_str());
    assert_eq!(dead[0]["kind"], "expired");
    let notice = json(&laptop.ok(&[
        "wait",
        "x",
        "--reply-to",
        &late_id,
        "--timeout",
        "5",
        "--json",
    ]));
    assert_eq!(notice["from"], "smalltalk");
    assert!(
        notice["body"].as_str().unwrap().contains("dead letters"),
        "{notice}"
    );
    assert!(laptop.ok(&["status"]).contains("outbox: 0 queued, 1 dead"));

    desk.start(&net);
    laptop.ok(&["config", "set", "fabric.outbox_max_age", "3d"]);
    laptop.ok(&["config", "set", "fabric.connect_wait_secs", "20"]);
    let r: Vec<Value> =
        serde_json::from_str(&laptop.ok(&["outbox", "dead", "retry", &late_id, "--json"])).unwrap();
    if r[0]["result"] != "delivered" {
        // desk is still being found again; the message is back in the outbox
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let r: Vec<Value> =
                serde_json::from_str(&laptop.ok(&["outbox", "retry", "--json"])).unwrap();
            if r.is_empty() || r[0]["result"] == "delivered" {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "never delivered: {r:?}{}",
                desk.log_tail()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    let dead: Vec<Value> = serde_json::from_str(&laptop.ok(&["outbox", "dead", "--json"])).unwrap();
    assert!(dead.is_empty());
    let got = message(&desk.st, "agent", &late_id);
    assert_eq!(got["body"], "too late?");
}
