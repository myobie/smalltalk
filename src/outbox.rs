//! Mail to other machines: the outbox (not delivered yet) and the sent
//! record (delivered, kept so replies can be matched).
//!
//! ```text
//! outbox/<id>.json     {"message": {...}, "queued_at", "attempts", "last_attempt_at", "last_error"}
//! outbox/.lock         held while the outbox is retried
//! outbox/.last_retry   when it was last retried (RFC 3339)
//! sent/<id>.json       the message, as delivered
//! dead/<id>.json       an outbox entry plus "dead_at", "kind" (expired|refused), "reason"
//! ```
//!
//! A send to `name@peer` whose peer cannot be reached goes to the outbox.
//! Later smalltalk runs (send, reply, read, wait, status, hooks, MCP calls)
//! start a background `smalltalk outbox retry` at most every `[fabric]
//! retry_secs`; `smalltalk outbox retry` does it now. Retries are safe: the
//! receiver keeps the message id and ignores one it already has.
//!
//! A queued message older than `[fabric] outbox_max_age` (from when it was
//! first queued), or one a peer refuses on retry (grant removed, mailbox
//! gone), moves to `dead/`, and a notice goes into the sender's own inbox,
//! from `smalltalk`, in reply to the original id. `smalltalk outbox dead
//! retry` puts a dead letter back with a fresh clock.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::app::{App, SendOutcome};
use crate::fabric::{self, Outcome};
use crate::fsutil;
use crate::message::{Message, new_id};
use crate::paths::{Address, Home, validate_id, validate_name};
use crate::store::NewMessage;

/// The sender name bounces come from.
pub const BOUNCE_FROM: &str = "smalltalk";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub message: Message,
    pub queued_at: DateTime<Utc>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Why a message is in the dead letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadKind {
    Expired,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeadEntry {
    #[serde(flatten)]
    pub entry: Entry,
    pub dead_at: DateTime<Utc>,
    pub kind: DeadKind,
    pub reason: String,
}

fn dead_path(home: &Home, id: &str) -> PathBuf {
    home.dead_dir().join(format!("{id}.json"))
}

/// Dead letters, oldest first.
pub fn dead(home: &Home) -> Result<Vec<DeadEntry>> {
    read_dir_json(&home.dead_dir())
}

/// Delete a dead letter for good. Returns whether it was there.
pub fn drop_dead(home: &Home, id: &str) -> Result<bool> {
    validate_id(id)?;
    match std::fs::remove_file(dead_path(home, id)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn entry_path(home: &Home, id: &str) -> PathBuf {
    home.outbox_dir().join(format!("{id}.json"))
}

fn read_dir_json<T: serde::de::DeserializeOwned>(dir: &Path) -> Result<Vec<T>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect();
    names.sort();
    let mut out = vec![];
    for p in names {
        match std::fs::read(&p) {
            Ok(b) => {
                if let Ok(v) = serde_json::from_slice(&b) {
                    out.push(v);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
        }
    }
    Ok(out)
}

fn write_json(path: &Path, v: &impl Serialize) -> Result<()> {
    let mut b = serde_json::to_vec_pretty(v)?;
    b.push(b'\n');
    fsutil::atomic_write(path, &b, None).with_context(|| format!("writing {}", path.display()))
}

/// Queued messages, oldest first.
pub fn list(home: &Home) -> Result<Vec<Entry>> {
    read_dir_json(&home.outbox_dir())
}

/// Messages delivered to other machines, oldest first.
pub fn sent(home: &Home) -> Result<Vec<Message>> {
    read_dir_json(&home.sent_dir())
}

/// Every message sent from here to another machine, delivered or queued.
pub fn sent_and_queued(home: &Home) -> Result<Vec<Message>> {
    let mut out = sent(home)?;
    out.extend(list(home)?.into_iter().map(|e| e.message));
    Ok(out)
}

/// Everything sent from here to another machine: delivered, queued or dead.
/// Used to tell whether a reply was written.
pub fn all_remote(home: &Home) -> Result<Vec<Message>> {
    let mut out = sent_and_queued(home)?;
    out.extend(dead(home)?.into_iter().map(|d| d.entry.message));
    Ok(out)
}

pub fn queue(home: &Home, msg: &Message, reason: &str) -> Result<()> {
    validate_id(&msg.id)?;
    let now = Utc::now();
    write_json(
        &entry_path(home, &msg.id),
        &Entry {
            message: msg.clone(),
            queued_at: now,
            attempts: 1,
            last_attempt_at: Some(now),
            last_error: Some(reason.to_string()),
        },
    )
}

/// Remove a queued message without delivering it. Returns whether it was
/// there.
pub fn drop_entry(home: &Home, id: &str) -> Result<bool> {
    validate_id(id)?;
    match std::fs::remove_file(entry_path(home, id)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn record_sent(home: &Home, msg: &Message) -> Result<()> {
    validate_id(&msg.id)?;
    write_json(&home.sent_dir().join(format!("{}.json", msg.id)), msg)
}

/// Send to `name` on fabric peer `peer`. Delivered: recorded in `sent/`.
/// Unreachable: queued in the outbox (not an error). Refused: an error, and
/// nothing is kept.
pub fn send_remote(app: &App, new: NewMessage, name: &str, peer: &str) -> Result<SendOutcome> {
    validate_name(&new.from).context("the sender must be a mailbox on this machine")?;
    let to = format!("{name}@{peer}");
    if let Some(key) = &new.key {
        let queued: HashSet<String> = list(&app.home)?.into_iter().map(|e| e.message.id).collect();
        if let Some(m) = sent_and_queued(&app.home)?
            .into_iter()
            .find(|m| m.to == to && m.key.as_deref() == Some(key))
        {
            return Ok(SendOutcome {
                id: m.id.clone(),
                to,
                duplicate: true,
                poked: false,
                queued: queued.contains(&m.id),
                note: None,
                message: m,
            });
        }
    }
    let mut msg = Message {
        id: new_id(),
        from: new.from,
        to: to.clone(),
        created_at: Utc::now(),
        body: new.body,
        thread: new.thread,
        in_reply_to: new.in_reply_to,
        key: new.key,
        expects_reply: new.expects_reply,
    };
    match fabric::deliver(app, peer, name, &msg)? {
        Outcome::Delivered(r) => {
            if let Some(id) = r.id {
                // A duplicate key on the peer answers with its earlier id.
                msg.id = id;
            }
            if !app
                .home
                .sent_dir()
                .join(format!("{}.json", msg.id))
                .exists()
            {
                record_sent(&app.home, &msg)?;
            }
            Ok(SendOutcome {
                id: msg.id.clone(),
                to,
                duplicate: r.duplicate,
                poked: r.poked,
                queued: false,
                note: None,
                message: msg,
            })
        }
        Outcome::Refused(reason) => bail!("{reason}"),
        Outcome::Unreachable(reason) => {
            queue(&app.home, &msg, &reason)?;
            // That was an attempt: the next automatic one waits retry_secs.
            touch_last_retry(&app.home, Utc::now())?;
            Ok(SendOutcome {
                id: msg.id.clone(),
                to,
                duplicate: false,
                poked: false,
                queued: true,
                note: Some(format!(
                    "{reason}; queued in the outbox and retried later (smalltalk outbox retry)"
                )),
                message: msg,
            })
        }
    }
}

/// What a retry did with one queued message.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Retried {
    Delivered,
    StillQueued {
        reason: String,
    },
    /// Refused by the peer: moved to the dead letters.
    Refused {
        reason: String,
    },
    /// Older than `outbox_max_age`: moved to the dead letters.
    Expired {
        reason: String,
    },
}

/// Move a queued message to the dead letters and tell its sender.
fn kill(app: &App, e: &Entry, kind: DeadKind, reason: &str) -> Result<()> {
    write_json(
        &dead_path(&app.home, &e.message.id),
        &DeadEntry {
            entry: e.clone(),
            dead_at: Utc::now(),
            kind,
            reason: reason.to_string(),
        },
    )?;
    drop_entry(&app.home, &e.message.id)?;
    notify_sender(app, &e.message, kind, reason)
}

/// The notice in the sender's own inbox.
fn notify_sender(app: &App, msg: &Message, kind: DeadKind, reason: &str) -> Result<()> {
    let what = match kind {
        DeadKind::Expired => "expired undelivered",
        DeadKind::Refused => "was refused",
    };
    let body = format!(
        "Your message {id} to {to} {what}: {reason}\n\n\
         It is in the dead letters. To try again: smalltalk outbox dead retry {id}\n\n\
         It said:\n\n{body}",
        id = msg.id,
        to = msg.to,
        body = msg.body.trim_end()
    );
    app.send(NewMessage {
        from: BOUNCE_FROM.into(),
        to: msg.from.clone(),
        body,
        thread: Some(msg.thread.clone().unwrap_or_else(|| msg.id.clone())),
        in_reply_to: Some(msg.id.clone()),
        key: None,
        expects_reply: false,
    })?;
    Ok(())
}

fn lock_file(home: &Home) -> Result<File> {
    fsutil::ensure_dir(&home.outbox_dir())?;
    Ok(OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.outbox_dir().join(".lock"))?)
}

fn last_retry_path(home: &Home) -> PathBuf {
    home.outbox_dir().join(".last_retry")
}

fn last_retry(home: &Home) -> Option<DateTime<Utc>> {
    let s = std::fs::read_to_string(last_retry_path(home)).ok()?;
    DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn touch_last_retry(home: &Home, now: DateTime<Utc>) -> Result<()> {
    fsutil::ensure_dir(&home.outbox_dir())?;
    fsutil::atomic_write(&last_retry_path(home), now.to_rfc3339().as_bytes(), None)?;
    Ok(())
}

/// Try every queued message once. With `wait_for_lock` false, returns `None`
/// when another retry is already running. Once a peer is unreachable, the
/// rest of its messages wait for the next retry.
pub fn retry(app: &App, wait_for_lock: bool) -> Result<Option<Vec<(Entry, Retried)>>> {
    let f = lock_file(&app.home)?;
    if wait_for_lock {
        f.lock()?;
    } else if f.try_lock().is_err() {
        return Ok(None);
    }
    touch_last_retry(&app.home, Utc::now())?;
    let mut down: HashSet<String> = HashSet::new();
    let mut out = vec![];
    let max_age = app.config.fabric.outbox_max_age()?;
    for mut e in list(&app.home)? {
        let (name, peer) = match Address::parse(&e.message.to) {
            Ok(Address::Remote { name, peer }) => (name, peer),
            _ => {
                let reason = format!("{:?} is not a name@peer address", e.message.to);
                kill(app, &e, DeadKind::Refused, &reason)?;
                out.push((e, Retried::Refused { reason }));
                continue;
            }
        };
        if Utc::now() - e.queued_at >= max_age {
            let reason = format!(
                "expired after {}, last error: {}",
                app.config.fabric.outbox_max_age,
                e.last_error.as_deref().unwrap_or("none")
            );
            kill(app, &e, DeadKind::Expired, &reason)?;
            out.push((e, Retried::Expired { reason }));
            continue;
        }
        if down.contains(&peer) {
            let reason = e.last_error.clone().unwrap_or_default();
            out.push((e, Retried::StillQueued { reason }));
            continue;
        }
        let outcome = match fabric::deliver(app, &peer, &name, &e.message) {
            Ok(o) => o,
            Err(err) => Outcome::Unreachable(format!("{err:#}")),
        };
        let result = match outcome {
            Outcome::Delivered(_) => {
                record_sent(&app.home, &e.message)?;
                drop_entry(&app.home, &e.message.id)?;
                Retried::Delivered
            }
            Outcome::Refused(reason) => {
                kill(app, &e, DeadKind::Refused, &reason)?;
                Retried::Refused { reason }
            }
            Outcome::Unreachable(reason) => {
                down.insert(peer);
                e.attempts += 1;
                e.last_attempt_at = Some(Utc::now());
                e.last_error = Some(reason.clone());
                write_json(&entry_path(&app.home, &e.message.id), &e)?;
                Retried::StillQueued { reason }
            }
        };
        out.push((e, result));
    }
    Ok(Some(out))
}

/// Put dead letters back in the outbox with a fresh clock (queued now, no
/// attempts), then retry the outbox. `ids` empty means every dead letter.
/// Returns the retry results for those messages.
pub fn retry_dead(app: &App, ids: &[String]) -> Result<Vec<(Entry, Retried)>> {
    let all = dead(&app.home)?;
    let chosen: Vec<DeadEntry> = if ids.is_empty() {
        all
    } else {
        let mut v = vec![];
        for id in ids {
            match all.iter().find(|d| &d.entry.message.id == id) {
                Some(d) => v.push(d.clone()),
                None => bail!("{id} is not in the dead letters"),
            }
        }
        v
    };
    let mut moved = HashSet::new();
    for d in chosen {
        let e = Entry {
            message: d.entry.message,
            queued_at: Utc::now(),
            attempts: 0,
            last_attempt_at: None,
            last_error: None,
        };
        write_json(&entry_path(&app.home, &e.message.id), &e)?;
        drop_dead(&app.home, &e.message.id)?;
        moved.insert(e.message.id);
    }
    if moved.is_empty() {
        return Ok(vec![]);
    }
    let results = retry(app, true)?.unwrap_or_default();
    Ok(results
        .into_iter()
        .filter(|(e, _)| moved.contains(&e.message.id))
        .collect())
}

/// Is a background retry due: something queued, and no retry within
/// `[fabric] retry_secs`?
pub fn retry_due(app: &App, now: DateTime<Utc>) -> bool {
    let queued = std::fs::read_dir(app.home.outbox_dir()).is_ok_and(|mut d| {
        d.any(|e| e.is_ok_and(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json")))
    });
    queued
        && last_retry(&app.home)
            .is_none_or(|t| (now - t).num_seconds() >= app.config.fabric.retry_secs as i64)
}

/// Start `smalltalk outbox retry --background` if a retry is due. Cheap when
/// the outbox is empty; never blocks or fails the caller.
pub fn kick(app: &App) {
    let now = Utc::now();
    let Some(exe) = &app.exe else { return };
    if !retry_due(app, now) {
        return;
    }
    // Claim this slot first so simultaneous runs start one retry, not many.
    if touch_last_retry(&app.home, now).is_err() {
        return;
    }
    let mut c = Command::new(exe);
    c.args(["outbox", "retry", "--background"])
        .env("SMALLTALK_HOME", app.home.root())
        .env("FABRIC_BIN", &app.fabric_bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    if let Ok(mut child) = c.spawn() {
        // Reap it if this process lives long enough (the MCP server does).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn app() -> (tempfile::TempDir, App) {
        let d = tempfile::tempdir().unwrap();
        let mut a = App::with_config(Home::new(d.path().join("st")), Config::default());
        // a fabric that never runs: every delivery attempt fails to spawn
        a.fabric_bin = d.path().join("no-such-fabric");
        (d, a)
    }

    fn msg(from: &str, to: &str) -> Message {
        Message {
            id: new_id(),
            from: from.into(),
            to: to.into(),
            created_at: Utc::now(),
            body: "hi".into(),
            thread: None,
            in_reply_to: None,
            key: None,
            expects_reply: false,
        }
    }

    #[test]
    fn queue_list_drop() {
        let (_d, a) = app();
        let m = msg("x", "agent@desk");
        queue(&a.home, &m, "desk is unreachable").unwrap();
        let l = list(&a.home).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].message, m);
        assert_eq!(l[0].attempts, 1);
        assert_eq!(sent_and_queued(&a.home).unwrap(), vec![m.clone()]);
        assert!(drop_entry(&a.home, &m.id).unwrap());
        assert!(!drop_entry(&a.home, &m.id).unwrap());
        assert!(list(&a.home).unwrap().is_empty());
    }

    #[test]
    fn missing_fabric_is_an_error_not_a_queue() {
        let (_d, a) = app();
        let err = a
            .send(NewMessage {
                from: "x".into(),
                to: "agent@desk".into(),
                body: "hi".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("FABRIC_BIN"), "{err:#}");
        assert!(list(&a.home).unwrap().is_empty());
    }

    #[test]
    fn remote_sender_must_be_local() {
        let (_d, a) = app();
        assert!(
            a.send(NewMessage {
                from: "x@laptop".into(),
                to: "agent@desk".into(),
                body: "hi".into(),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn retry_keeps_unreachable_and_counts_attempts() {
        let (_d, a) = app();
        let m1 = msg("x", "agent@desk");
        let m2 = msg("x", "other@desk");
        queue(&a.home, &m1, "away").unwrap();
        queue(&a.home, &m2, "away").unwrap();
        let r = retry(&a, true).unwrap().unwrap();
        assert_eq!(r.len(), 2);
        assert!(
            r.iter()
                .all(|(_, x)| matches!(x, Retried::StillQueued { .. }))
        );
        let l = list(&a.home).unwrap();
        // the first was tried; the second skipped because desk was down
        assert_eq!(l[0].attempts, 2);
        assert_eq!(l[1].attempts, 1);
        assert!(last_retry(&a.home).is_some());
    }

    #[test]
    fn retry_lock_is_exclusive() {
        let (_d, a) = app();
        let f = lock_file(&a.home).unwrap();
        f.lock().unwrap();
        assert!(retry(&a, false).unwrap().is_none());
    }

    #[test]
    fn bad_address_goes_to_dead_letters_with_a_notice() {
        let (_d, a) = app();
        let m = msg("x", "agent");
        queue(&a.home, &m, "?").unwrap();
        let r = retry(&a, true).unwrap().unwrap();
        assert!(matches!(r[0].1, Retried::Refused { .. }));
        let inbox = a.store.list_new("x").unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].from, BOUNCE_FROM);
        assert_eq!(inbox[0].in_reply_to.as_deref(), Some(m.id.as_str()));
        assert!(inbox[0].body.contains("was refused"));
        assert!(inbox[0].body.contains("dead letters"));
        assert!(list(&a.home).unwrap().is_empty());
        let d = dead(&a.home).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, DeadKind::Refused);
        assert_eq!(d[0].entry.message, m);
    }

    /// A fake fabric script: `refuse` exits 77, `ok` answers like the plugin.
    fn fake_fabric(a: &mut App, d: &tempfile::TempDir, mode: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = d.path().join(format!("fabric-{mode}"));
        let body = match mode {
            "refuse" => {
                "cat >/dev/null; echo 'Error: fabric:peer_not_permitted_for_service no' >&2; exit 77"
            }
            _ => {
                "id=$(sed -n 's/.*\"id\":\"\\([^\"]*\\)\".*/\\1/p'); printf '{\"v\":1,\"ok\":true,\"id\":\"%s\"}\\n' \"$id\""
            }
        };
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        a.fabric_bin = p;
    }

    fn age(a: &App, id: &str, secs: i64) {
        let path = entry_path(&a.home, id);
        let mut e: Entry = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        e.queued_at = Utc::now() - chrono::Duration::seconds(secs);
        write_json(&path, &e).unwrap();
    }

    #[test]
    fn expiry_boundary() {
        let (_d, mut a) = app();
        a.config.fabric.outbox_max_age = "1h".into();
        let young = msg("x", "agent@desk");
        let old = msg("x", "other@desk");
        queue(&a.home, &young, "away").unwrap();
        queue(&a.home, &old, "desk is unreachable").unwrap();
        age(&a, &young.id, 3600 - 30);
        age(&a, &old.id, 3600);
        let r = retry(&a, true).unwrap().unwrap();
        let by_id = |id: &str| {
            r.iter()
                .find(|(e, _)| e.message.id == id)
                .unwrap()
                .1
                .clone()
        };
        assert!(matches!(by_id(&young.id), Retried::StillQueued { .. }));
        match by_id(&old.id) {
            Retried::Expired { reason } => {
                assert!(reason.contains("expired after 1h"), "{reason}");
                assert!(reason.contains("desk is unreachable"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(list(&a.home).unwrap().len(), 1);
        let d = dead(&a.home).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, DeadKind::Expired);
        let notice = &a.store.list_new("x").unwrap()[0];
        assert!(
            notice.body.contains("expired undelivered"),
            "{}",
            notice.body
        );
        assert_eq!(notice.in_reply_to.as_deref(), Some(old.id.as_str()));
    }

    #[test]
    fn refusal_on_retry_goes_to_dead_letters() {
        let (d, mut a) = app();
        fake_fabric(&mut a, &d, "refuse");
        let m = msg("x", "agent@desk");
        queue(&a.home, &m, "away").unwrap();
        let r = retry(&a, true).unwrap().unwrap();
        assert!(
            matches!(&r[0].1, Retried::Refused { reason } if reason.contains("does not grant"))
        );
        assert!(list(&a.home).unwrap().is_empty());
        assert_eq!(dead(&a.home).unwrap()[0].kind, DeadKind::Refused);
        assert!(
            a.store.list_new("x").unwrap()[0]
                .body
                .contains("was refused")
        );
    }

    #[test]
    fn dead_retry_resets_the_clock_and_delivers() {
        let (d, mut a) = app();
        a.config.fabric.outbox_max_age = "1h".into();
        let m = msg("x", "agent@desk");
        queue(&a.home, &m, "away").unwrap();
        age(&a, &m.id, 7200);
        retry(&a, true).unwrap();
        assert_eq!(dead(&a.home).unwrap().len(), 1);
        // still unreachable: back in the outbox, young again, not re-expired
        let r = retry_dead(&a, std::slice::from_ref(&m.id)).unwrap();
        assert!(matches!(r[0].1, Retried::StillQueued { .. }), "{r:?}");
        let e = &list(&a.home).unwrap()[0];
        assert!(Utc::now() - e.queued_at < chrono::Duration::seconds(60));
        assert_eq!(e.attempts, 1);
        assert!(dead(&a.home).unwrap().is_empty());
        // dead again, then retried with a working peer
        age(&a, &m.id, 7200);
        retry(&a, true).unwrap();
        fake_fabric(&mut a, &d, "ok");
        let r = retry_dead(&a, &[]).unwrap();
        assert_eq!(r[0].1, Retried::Delivered);
        assert!(dead(&a.home).unwrap().is_empty());
        assert!(list(&a.home).unwrap().is_empty());
        assert_eq!(sent(&a.home).unwrap()[0].id, m.id);
        assert!(retry_dead(&a, &["0192f0c4-7c1e-7cc0-8000-000000000000".into()]).is_err());
    }

    #[test]
    fn drop_dead_letters() {
        let (_d, a) = app();
        let m = msg("x", "agent");
        queue(&a.home, &m, "?").unwrap();
        retry(&a, true).unwrap();
        assert!(drop_dead(&a.home, &m.id).unwrap());
        assert!(!drop_dead(&a.home, &m.id).unwrap());
        assert!(dead(&a.home).unwrap().is_empty());
    }

    #[test]
    fn retry_due_respects_interval() {
        let (_d, a) = app();
        let now = Utc::now();
        assert!(!retry_due(&a, now), "empty outbox");
        queue(&a.home, &msg("x", "agent@desk"), "away").unwrap();
        assert!(retry_due(&a, now));
        touch_last_retry(&a.home, now).unwrap();
        assert!(!retry_due(&a, now));
        assert!(retry_due(&a, now + chrono::Duration::seconds(31)));
    }

    #[test]
    fn queued_and_sent_replies_count_as_replied() {
        let (_d, a) = app();
        let mut r = msg("agent", "x@laptop");
        r.in_reply_to = Some("0192f0c4-7c1e-7cc0-8000-000000000000".into());
        queue(&a.home, &r, "away").unwrap();
        assert!(
            a.store
                .has_reply("0192f0c4-7c1e-7cc0-8000-000000000000", "agent")
                .unwrap()
        );
        drop_entry(&a.home, &r.id).unwrap();
        record_sent(&a.home, &r).unwrap();
        assert!(
            a.store
                .has_reply("0192f0c4-7c1e-7cc0-8000-000000000000", "agent")
                .unwrap()
        );
    }
}
