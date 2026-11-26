//! Delivery of mail into Claude sessions, and the state that makes it
//! at-least-once.
//!
//! Per message we keep `<home>/delivery/<name>/<id>.json`: every attempt
//! (socket poke or hook hand-over) with its time, session, transcript path
//! and the transcript length at that moment. A message is "taken in" once its
//! smalltalk id (or the socket msg_id) appears in that transcript after the
//! recorded offset; until then hooks hand it over again.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::time::Duration;

use crate::app::App;
use crate::claude::{inbox, transcript};
use crate::fsutil;
use crate::message::Message;
use crate::paths::{Home, validate_id, validate_name};
use crate::session::{self, Registration};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Via {
    Socket,
    SessionStart,
    Stop,
    PostToolUse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub via: Via,
    pub at: DateTime<Utc>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<PathBuf>,
    pub transcript_offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_msg_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeliveryState {
    pub message_id: String,
    #[serde(default)]
    pub attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_session: Option<String>,
    /// Owed-reply reminders sent so far.
    #[serde(default)]
    pub reminders: u32,
}

impl DeliveryState {
    pub fn confirmed(&self) -> bool {
        self.confirmed_at.is_some()
    }
    pub fn last_attempt(&self) -> Option<&Attempt> {
        self.attempts.iter().max_by_key(|a| a.at)
    }
}

fn state_path(home: &Home, name: &str, id: &str) -> PathBuf {
    home.delivery_dir(name).join(format!("{id}.json"))
}

/// Exclusive lock over `name`'s delivery state (released on drop).
pub struct StateLock(#[allow(dead_code)] File);

pub fn lock(home: &Home, name: &str) -> Result<StateLock> {
    validate_name(name)?;
    let dir = home.delivery_dir(name);
    fsutil::ensure_dir(&dir)?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".lock"))?;
    f.lock()?;
    Ok(StateLock(f))
}

pub fn load(home: &Home, name: &str, id: &str) -> Result<Option<DeliveryState>> {
    validate_id(id)?;
    match std::fs::read(state_path(home, name, id)) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn save(home: &Home, name: &str, state: &DeliveryState) -> Result<()> {
    validate_id(&state.message_id)?;
    let mut b = serde_json::to_vec_pretty(state)?;
    b.push(b'\n');
    fsutil::atomic_write(&state_path(home, name, &state.message_id), &b, None)?;
    Ok(())
}

pub fn all(home: &Home, name: &str) -> Result<Vec<DeliveryState>> {
    let mut out = vec![];
    let entries = match std::fs::read_dir(home.delivery_dir(name)) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json")
            && let Ok(b) = std::fs::read(&p)
            && let Ok(s) = serde_json::from_slice::<DeliveryState>(&b)
        {
            out.push(s);
        }
    }
    out.sort_by(|a, b| a.message_id.cmp(&b.message_id));
    Ok(out)
}

pub fn record_attempt(home: &Home, name: &str, id: &str, attempt: Attempt) -> Result<()> {
    let _l = lock(home, name)?;
    let mut st = load(home, name, id)?.unwrap_or_else(|| DeliveryState {
        message_id: id.to_string(),
        ..Default::default()
    });
    st.attempts.push(attempt);
    save(home, name, &st)
}

/// How a message is presented to an agent. The smalltalk id appears in the
/// text, which is what makes delivery confirmable from the transcript.
pub fn format_message(msg: &Message) -> String {
    let mut s = format!(
        "[smalltalk] Message from {} to {} (id {})\n",
        msg.from, msg.to, msg.id
    );
    if let Some(t) = &msg.thread {
        s.push_str(&format!("thread: {t}\n"));
    }
    if let Some(r) = &msg.in_reply_to {
        s.push_str(&format!("in reply to: {r}\n"));
    }
    s.push('\n');
    s.push_str(msg.body.trim_end());
    s.push_str("\n\n");
    if msg.expects_reply {
        s.push_str(&format!(
            "{} expects a reply. Reply with: smalltalk reply {} \"<your reply>\"\n",
            msg.from, msg.id
        ));
    } else {
        s.push_str(&format!(
            "To reply: smalltalk reply {} \"<your reply>\"\n",
            msg.id
        ));
    }
    s.push_str(&format!("When handled: smalltalk ack {}", msg.id));
    s
}

pub fn format_bundle(intro: &str, msgs: &[Message]) -> String {
    let mut s = intro.to_string();
    for m in msgs {
        s.push_str("\n\n");
        s.push_str(&format_message(m));
    }
    s
}

/// Poke `msg.to`'s live Claude session, if any. Never fails the send.
pub fn poke_after_send(app: &App, msg: &Message) -> bool {
    if !app.config.delivery.poke {
        return false;
    }
    let Ok(Some(reg)) = session::load(&app.home, &msg.to) else {
        return false;
    };
    if !reg.is_live() {
        return false;
    }
    poke(app, &reg, msg).is_ok()
}

/// Deliver one message over the session's inbox socket and record the
/// attempt.
pub fn poke(app: &App, reg: &Registration, msg: &Message) -> Result<()> {
    let socket = reg
        .socket
        .as_deref()
        .context("registration has no socket")?;
    let token = reg.token.as_deref().context("registration has no token")?;
    let offset = reg
        .transcript_path
        .as_deref()
        .map(transcript::len)
        .unwrap_or(0);
    let socket_msg_id = uuid::Uuid::now_v7().to_string();
    inbox::deliver(
        socket,
        token,
        &reg.session_id,
        &socket_msg_id,
        &format_message(msg),
        Duration::from_millis(app.config.delivery.socket_timeout_ms),
    )?;
    record_attempt(
        &app.home,
        &msg.to,
        &msg.id,
        Attempt {
            via: Via::Socket,
            at: Utc::now(),
            session_id: reg.session_id.clone(),
            transcript_path: reg.transcript_path.clone(),
            transcript_offset: offset,
            socket_msg_id: Some(socket_msg_id),
        },
    )
}

/// Check unconfirmed deliveries for `name` against their transcripts.
/// Returns the ids newly confirmed.
pub fn confirm(app: &App, name: &str, now: DateTime<Utc>) -> Result<Vec<String>> {
    let _l = lock(&app.home, name)?;
    let mut confirmed = vec![];
    let mut states = vec![];
    for mut s in all(&app.home, name)? {
        if s.confirmed() || s.attempts.is_empty() {
            continue;
        }
        match app.store.get(name, &s.message_id)? {
            // Acked: that is proof enough it was seen.
            Some((_, crate::store::Folder::Cur)) => {
                s.confirmed_at = Some(now);
                save(&app.home, name, &s)?;
                confirmed.push(s.message_id.clone());
            }
            Some(_) => states.push(s),
            None => {}
        }
    }
    // Read each transcript once, from the smallest offset any attempt needs.
    let mut min_off: HashMap<PathBuf, u64> = HashMap::new();
    for s in &states {
        for a in &s.attempts {
            if let Some(p) = &a.transcript_path {
                let e = min_off.entry(p.clone()).or_insert(a.transcript_offset);
                *e = (*e).min(a.transcript_offset);
            }
        }
    }
    let mut contents: HashMap<PathBuf, (u64, Vec<u8>)> = HashMap::new();
    for (p, off) in min_off {
        if let Ok(c) = transcript::read_from(&p, off) {
            contents.insert(p, c);
        }
    }
    for mut s in states {
        let hit = s.attempts.iter().find(|a| {
            let Some((start, bytes)) = a.transcript_path.as_deref().and_then(|p| contents.get(p))
            else {
                return false;
            };
            let from = a.transcript_offset.saturating_sub(*start) as usize;
            let slice = bytes.get(from..).unwrap_or(bytes);
            transcript::contains(slice, &s.message_id)
                || a.socket_msg_id
                    .as_deref()
                    .is_some_and(|m| transcript::contains(slice, m))
        });
        if let Some(a) = hit {
            s.confirmed_session = Some(a.session_id.clone());
            s.confirmed_at = Some(now);
            save(&app.home, name, &s)?;
            // Taken in means read: move it out of `new`.
            app.store.ack(name, &s.message_id)?;
            confirmed.push(s.message_id.clone());
        }
    }
    Ok(confirmed)
}

#[derive(Debug, Clone)]
pub struct Pending {
    pub message: Message,
    pub state: Option<DeliveryState>,
}

/// Unread messages for `name` that have not been taken in, excluding ones
/// that exhausted `max_attempts`.
pub fn pending(app: &App, name: &str) -> Result<Vec<Pending>> {
    let max = app.config.delivery.max_attempts as usize;
    let mut out = vec![];
    for m in app.store.list_new(name)? {
        let state = load(&app.home, name, &m.id)?;
        if let Some(s) = &state
            && (s.confirmed() || s.attempts.len() >= max)
        {
            continue;
        }
        out.push(Pending { message: m, state });
    }
    Ok(out)
}

/// Taken-in messages that expect a reply from `name` which has not been
/// sent, and that have not used up their reminders.
pub fn owed_replies(app: &App, name: &str) -> Result<Vec<(Message, DeliveryState)>> {
    let max = app.config.delivery.max_reply_reminders;
    let mut out = vec![];
    for s in all(&app.home, name)? {
        if !s.confirmed() || s.reminders >= max {
            continue;
        }
        let Some((m, _)) = app.store.get(name, &s.message_id)? else {
            continue;
        };
        if m.expects_reply && m.from != name && !app.store.has_reply(&m.id, name)? {
            out.push((m, s));
        }
    }
    Ok(out)
}

pub fn bump_reminder(app: &App, name: &str, id: &str) -> Result<u32> {
    let _l = lock(&app.home, name)?;
    let mut s = load(&app.home, name, id)?.unwrap_or_else(|| DeliveryState {
        message_id: id.to_string(),
        ..Default::default()
    });
    s.reminders += 1;
    save(&app.home, name, &s)?;
    Ok(s.reminders)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::store::NewMessage;
    use std::io::Write;
    use std::path::Path;

    fn app() -> (tempfile::TempDir, App) {
        let d = tempfile::tempdir().unwrap();
        let a = App::with_config(Home::new(d.path()), Config::default());
        (d, a)
    }

    fn send(a: &App, expects_reply: bool) -> Message {
        a.store
            .send(NewMessage {
                from: "alice".into(),
                to: "bob".into(),
                body: "hello bob".into(),
                expects_reply,
                ..Default::default()
            })
            .unwrap()
            .message
    }

    fn attempt(path: &Path, offset: u64) -> Attempt {
        Attempt {
            via: Via::Stop,
            at: Utc::now(),
            session_id: "s".into(),
            transcript_path: Some(path.to_path_buf()),
            transcript_offset: offset,
            socket_msg_id: None,
        }
    }

    #[test]
    fn format_includes_sender_id_and_reply_instructions() {
        let (_d, a) = app();
        let m = send(&a, true);
        let t = format_message(&m);
        assert!(t.contains("from alice"));
        assert!(t.contains(&m.id));
        assert!(t.contains(&format!("smalltalk reply {}", m.id)));
        assert!(t.contains("expects a reply"));
        assert!(t.contains("hello bob"));
    }

    #[test]
    fn confirm_only_after_id_appears_past_offset() {
        let (d, a) = app();
        let m = send(&a, false);
        let tp = d.path().join("t.jsonl");
        // the id appearing *before* the delivery offset does not count
        std::fs::write(&tp, format!("{{\"old\":\"{}\"}}\n", m.id)).unwrap();
        let off = transcript::len(&tp);
        record_attempt(&a.home, "bob", &m.id, attempt(&tp, off)).unwrap();
        assert!(confirm(&a, "bob", Utc::now()).unwrap().is_empty());
        assert_eq!(pending(&a, "bob").unwrap().len(), 1);
        let mut f = std::fs::OpenOptions::new().append(true).open(&tp).unwrap();
        writeln!(
            f,
            "{{\"type\":\"user\",\"content\":\"... id {} ...\"}}",
            m.id
        )
        .unwrap();
        assert_eq!(confirm(&a, "bob", Utc::now()).unwrap(), vec![m.id.clone()]);
        assert!(pending(&a, "bob").unwrap().is_empty());
        // taken in means read: it was acked automatically
        assert!(matches!(
            a.store.get("bob", &m.id).unwrap(),
            Some((_, crate::store::Folder::Cur))
        ));
        // already confirmed: not reported again
        assert!(confirm(&a, "bob", Utc::now()).unwrap().is_empty());
    }

    #[test]
    fn ack_counts_as_taken_in() {
        let (d, a) = app();
        let m = send(&a, false);
        let tp = d.path().join("t.jsonl");
        std::fs::write(&tp, "").unwrap();
        record_attempt(&a.home, "bob", &m.id, attempt(&tp, 0)).unwrap();
        a.store.ack("bob", &m.id).unwrap();
        assert_eq!(confirm(&a, "bob", Utc::now()).unwrap(), vec![m.id.clone()]);
    }

    #[test]
    fn confirm_by_socket_msg_id() {
        let (d, a) = app();
        let m = send(&a, false);
        let tp = d.path().join("t.jsonl");
        std::fs::write(&tp, "").unwrap();
        let mut at = attempt(&tp, 0);
        at.via = Via::Socket;
        at.socket_msg_id = Some("sock-123".into());
        record_attempt(&a.home, "bob", &m.id, at).unwrap();
        std::fs::write(
            &tp,
            "{\"origin\":{\"kind\":\"peer\",\"msg_id\":\"sock-123\"}}\n",
        )
        .unwrap();
        assert_eq!(confirm(&a, "bob", Utc::now()).unwrap().len(), 1);
    }

    #[test]
    fn max_attempts_stops_redelivery() {
        let (d, a) = app();
        let m = send(&a, false);
        let tp = d.path().join("t.jsonl");
        for _ in 0..a.config.delivery.max_attempts {
            record_attempt(&a.home, "bob", &m.id, attempt(&tp, 0)).unwrap();
        }
        assert!(pending(&a, "bob").unwrap().is_empty());
    }

    #[test]
    fn owed_replies_need_confirmation_and_cap() {
        let (d, a) = app();
        let m = send(&a, true);
        let tp = d.path().join("t.jsonl");
        std::fs::write(&tp, "").unwrap();
        record_attempt(&a.home, "bob", &m.id, attempt(&tp, 0)).unwrap();
        assert!(owed_replies(&a, "bob").unwrap().is_empty());
        std::fs::write(&tp, &m.id).unwrap();
        confirm(&a, "bob", Utc::now()).unwrap();
        assert_eq!(owed_replies(&a, "bob").unwrap().len(), 1);
        assert_eq!(bump_reminder(&a, "bob", &m.id).unwrap(), 1);
        assert_eq!(owed_replies(&a, "bob").unwrap().len(), 1);
        bump_reminder(&a, "bob", &m.id).unwrap();
        assert!(owed_replies(&a, "bob").unwrap().is_empty());
    }

    #[test]
    fn reply_clears_owed() {
        let (d, a) = app();
        let m = send(&a, true);
        let tp = d.path().join("t.jsonl");
        std::fs::write(&tp, "").unwrap();
        record_attempt(&a.home, "bob", &m.id, attempt(&tp, 0)).unwrap();
        std::fs::write(&tp, &m.id).unwrap();
        confirm(&a, "bob", Utc::now()).unwrap();
        a.reply("bob", &m.id, "done".into(), None, false).unwrap();
        assert!(owed_replies(&a, "bob").unwrap().is_empty());
    }
}
