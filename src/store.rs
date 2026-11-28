//! Maildir storage: `<home>/mail/<name>/{tmp,new,cur}`.
//!
//! A send writes the message to `tmp`, fsyncs, and renames it into `new`
//! (atomic). `ack` renames it from `new` to `cur`. Idempotency keys live in
//! `<home>/keys/<name>/<sha256(key)>` and are claimed with `O_EXCL`, so two
//! racing sends with the same key produce one message.

use anyhow::{Context, Result, bail};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::fsutil;
use crate::message::{Message, new_id};
use crate::paths::{Home, validate_address, validate_id, validate_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Folder {
    New,
    Cur,
}

impl Folder {
    pub fn dir(self) -> &'static str {
        match self {
            Folder::New => "new",
            Folder::Cur => "cur",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    pub from: String,
    pub to: String,
    pub body: String,
    pub thread: Option<String>,
    pub in_reply_to: Option<String>,
    pub key: Option<String>,
    pub expects_reply: bool,
}

#[derive(Debug, Clone)]
pub struct SendResult {
    pub message: Message,
    /// True when the idempotency key matched an earlier message; nothing new
    /// was written and `message` is the earlier one.
    pub duplicate: bool,
}

#[derive(Debug, Clone)]
pub struct Store {
    home: Home,
}

impl Store {
    pub fn new(home: Home) -> Self {
        Store { home }
    }

    pub fn home(&self) -> &Home {
        &self.home
    }

    /// Create `tmp`, `new`, `cur` for `name`.
    pub fn ensure_inbox(&self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        let base = self.home.inbox(name);
        for d in ["tmp", "new", "cur"] {
            fsutil::ensure_dir(&base.join(d))
                .with_context(|| format!("creating {}", base.join(d).display()))?;
        }
        Ok(base)
    }

    pub fn send(&self, new: NewMessage) -> Result<SendResult> {
        validate_name(&new.from)?;
        validate_name(&new.to)?;
        let msg = Message {
            id: new_id(),
            from: new.from,
            to: new.to,
            created_at: Utc::now(),
            body: new.body,
            thread: new.thread,
            in_reply_to: new.in_reply_to,
            key: new.key,
            expects_reply: new.expects_reply,
        };
        self.write_new(msg)
    }

    /// Store a message that arrived from another machine, keeping its id (so
    /// replies and `wait --reply-to` match on both sides). `from` may be
    /// `name@peer`. Delivering an id that is already here is a no-op that
    /// reports a duplicate, which makes retries safe.
    pub fn deliver(&self, msg: Message) -> Result<SendResult> {
        validate_name(&msg.to)?;
        validate_address(&msg.from)?;
        validate_id(&msg.id)?;
        if let Some((existing, _)) = self.get(&msg.to, &msg.id)? {
            return Ok(SendResult {
                message: existing,
                duplicate: true,
            });
        }
        let to = msg.to.clone();
        let id = msg.id.clone();
        match self.write_new(msg) {
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == ErrorKind::AlreadyExists) =>
            {
                // A concurrent delivery of the same id is writing it.
                std::thread::sleep(Duration::from_millis(50));
                match self.get(&to, &id)? {
                    Some((existing, _)) => Ok(SendResult {
                        message: existing,
                        duplicate: true,
                    }),
                    None => Err(e),
                }
            }
            other => other,
        }
    }

    /// Write `msg` to `tmp`, claim its key, and rename it into `new`.
    fn write_new(&self, msg: Message) -> Result<SendResult> {
        let base = self.ensure_inbox(&msg.to)?;
        let file = format!("{}.json", msg.id);
        let tmp = base.join("tmp").join(&file);
        let mut bytes = serde_json::to_vec_pretty(&msg)?;
        bytes.push(b'\n');
        {
            // No context here: `deliver` looks for AlreadyExists.
            let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }

        if let Some(key) = &msg.key {
            match self.claim_key(&msg.to, key, &msg.id) {
                Ok(None) => {}
                Ok(Some(existing)) => {
                    let _ = fs::remove_file(&tmp);
                    return Ok(SendResult {
                        message: existing,
                        duplicate: true,
                    });
                }
                Err(e) => {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
            }
        }

        let dest = base.join("new").join(&file);
        fs::rename(&tmp, &dest).with_context(|| format!("delivering {}", dest.display()))?;
        fsutil::fsync_dir(&base.join("new"))?;
        Ok(SendResult {
            message: msg,
            duplicate: false,
        })
    }

    fn key_path(&self, name: &str, key: &str) -> PathBuf {
        let digest = Sha256::digest(key.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.home.keys_dir(name).join(hex)
    }

    /// Claim `key` for message `id`. Returns the earlier message if the key
    /// was already used.
    fn claim_key(&self, name: &str, key: &str, id: &str) -> Result<Option<Message>> {
        let path = self.key_path(name, key);
        fsutil::ensure_dir(path.parent().expect("has parent"))?;
        for attempt in 0..20 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    f.write_all(id.as_bytes())?;
                    f.sync_all()?;
                    fsutil::fsync_dir(path.parent().expect("has parent"))?;
                    return Ok(None);
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let existing_id = fs::read_to_string(&path).unwrap_or_default();
                    let existing_id = existing_id.trim();
                    if !existing_id.is_empty()
                        && let Some((m, _)) = self.get(name, existing_id)?
                    {
                        return Ok(Some(m));
                    }
                    // Another sender may be between claiming the key and
                    // renaming its message into `new`; give it a moment.
                    if attempt < 19 {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    // Stale claim (a crash between claim and delivery):
                    // take it over.
                    fsutil::atomic_write(&path, id.as_bytes(), None)?;
                    return Ok(None);
                }
                Err(e) => return Err(e).with_context(|| format!("claiming {}", path.display())),
            }
        }
        unreachable!()
    }

    fn read_dir_messages(dir: &Path) -> Result<Vec<Message>> {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        let mut out = vec![];
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match fs::read(&path) {
                Ok(bytes) => {
                    if let Ok(m) = serde_json::from_slice::<Message>(&bytes) {
                        out.push(m);
                    }
                }
                // Raced with an ack/rename.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn list(&self, name: &str, folder: Folder) -> Result<Vec<Message>> {
        validate_name(name)?;
        Self::read_dir_messages(&self.home.inbox(name).join(folder.dir()))
    }

    /// Unread messages, oldest first.
    pub fn list_new(&self, name: &str) -> Result<Vec<Message>> {
        self.list(name, Folder::New)
    }

    pub fn get(&self, name: &str, id: &str) -> Result<Option<(Message, Folder)>> {
        validate_name(name)?;
        validate_id(id)?;
        for folder in [Folder::New, Folder::Cur] {
            let path = self
                .home
                .inbox(name)
                .join(folder.dir())
                .join(format!("{id}.json"));
            match fs::read(&path) {
                Ok(bytes) => {
                    let m: Message = serde_json::from_slice(&bytes)
                        .with_context(|| format!("parsing {}", path.display()))?;
                    return Ok(Some((m, folder)));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    /// All inbox names that exist on disk.
    pub fn inboxes(&self) -> Result<Vec<String>> {
        let mut out = vec![];
        match fs::read_dir(self.home.mail_dir()) {
            Ok(entries) => {
                for e in entries {
                    let e = e?;
                    if e.file_type()?.is_dir() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        if validate_name(&n).is_ok() {
                            out.push(n);
                        }
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        out.sort();
        Ok(out)
    }

    /// Find a message by id, looking in `prefer` first, then every inbox.
    pub fn find(&self, id: &str, prefer: Option<&str>) -> Result<Option<(Message, Folder)>> {
        validate_id(id)?;
        if let Some(p) = prefer
            && let Some(found) = self.get(p, id)?
        {
            return Ok(Some(found));
        }
        for name in self.inboxes()? {
            if let Some(found) = self.get(&name, id)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Move a message from `new` to `cur`. Returns false if it was already in
    /// `cur`.
    pub fn ack(&self, name: &str, id: &str) -> Result<bool> {
        validate_name(name)?;
        validate_id(id)?;
        let base = self.home.inbox(name);
        let from = base.join("new").join(format!("{id}.json"));
        let to = base.join("cur").join(format!("{id}.json"));
        fsutil::ensure_dir(&base.join("cur"))?;
        match fs::rename(&from, &to) {
            Ok(()) => {
                fsutil::fsync_dir(&base.join("cur"))?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if to.exists() {
                    Ok(false)
                } else {
                    bail!("no message {id} in {name}'s inbox")
                }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Has `from` replied to message `id`: in any inbox here, or by mail to
    /// another machine (delivered or still in the outbox)?
    pub fn has_reply(&self, id: &str, from: &str) -> Result<bool> {
        for m in crate::outbox::sent_and_queued(&self.home)? {
            if m.from == from && m.in_reply_to.as_deref() == Some(id) {
                return Ok(true);
            }
        }
        for name in self.inboxes()? {
            for folder in [Folder::New, Folder::Cur] {
                for m in self.list(&name, folder)? {
                    if m.from == from && m.in_reply_to.as_deref() == Some(id) {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::new(Home::new(dir.path()));
        (dir, s)
    }

    fn msg(from: &str, to: &str, body: &str) -> NewMessage {
        NewMessage {
            from: from.into(),
            to: to.into(),
            body: body.into(),
            ..Default::default()
        }
    }

    #[test]
    fn send_lands_in_new_and_tmp_is_empty() {
        let (dir, s) = store();
        let r = s.send(msg("alice", "bob", "hello")).unwrap();
        assert!(!r.duplicate);
        let inbox = dir.path().join("mail/bob");
        assert!(
            inbox
                .join("new")
                .join(format!("{}.json", r.message.id))
                .exists()
        );
        assert_eq!(fs::read_dir(inbox.join("tmp")).unwrap().count(), 0);
        let list = s.list_new("bob").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].body, "hello");
        assert_eq!(list[0].from, "alice");
    }

    #[test]
    fn listing_ignores_partial_and_foreign_files() {
        let (dir, s) = store();
        s.send(msg("alice", "bob", "ok")).unwrap();
        let new = dir.path().join("mail/bob/new");
        fs::write(new.join("garbage.json"), "{not json").unwrap();
        fs::write(new.join("README"), "hi").unwrap();
        // a half-written file in tmp is never visible
        fs::write(dir.path().join("mail/bob/tmp/x.json"), "{").unwrap();
        assert_eq!(s.list_new("bob").unwrap().len(), 1);
    }

    #[test]
    fn ordering_is_by_id() {
        let (_d, s) = store();
        let a = s.send(msg("x", "bob", "1")).unwrap().message.id;
        std::thread::sleep(Duration::from_millis(2));
        let b = s.send(msg("x", "bob", "2")).unwrap().message.id;
        let ids: Vec<_> = s
            .list_new("bob")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![a, b]);
    }

    #[test]
    fn idempotency_key_is_per_inbox() {
        let (_d, s) = store();
        let mut m = msg("alice", "bob", "first");
        m.key = Some("k1".into());
        let a = s.send(m.clone()).unwrap();
        m.body = "second".into();
        let b = s.send(m.clone()).unwrap();
        assert!(b.duplicate);
        assert_eq!(a.message.id, b.message.id);
        assert_eq!(b.message.body, "first");
        assert_eq!(s.list_new("bob").unwrap().len(), 1);
        // same key, different inbox: new message
        m.to = "carol".into();
        assert!(!s.send(m.clone()).unwrap().duplicate);
        // still a duplicate after ack
        s.ack("bob", &a.message.id).unwrap();
        m.to = "bob".into();
        assert!(s.send(m).unwrap().duplicate);
    }

    #[test]
    fn concurrent_sends_with_same_key_produce_one_message() {
        let (_d, s) = store();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || {
                    let mut m = msg("alice", "bob", &format!("{i}"));
                    m.key = Some("race".into());
                    s.send(m).unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| !r.duplicate).count(), 1);
        let ids: std::collections::HashSet<_> =
            results.iter().map(|r| r.message.id.clone()).collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(s.list_new("bob").unwrap().len(), 1);
    }

    #[test]
    fn stale_key_claim_is_taken_over() {
        let (_d, s) = store();
        let path = s.key_path("bob", "k");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "0192f0c4-7c1e-7cc0-8000-000000000000").unwrap();
        let mut m = msg("alice", "bob", "x");
        m.key = Some("k".into());
        let r = s.send(m).unwrap();
        assert!(!r.duplicate);
        assert_eq!(fs::read_to_string(&path).unwrap(), r.message.id);
    }

    #[test]
    fn ack_moves_to_cur() {
        let (dir, s) = store();
        let id = s.send(msg("alice", "bob", "x")).unwrap().message.id;
        assert!(s.ack("bob", &id).unwrap());
        assert!(!s.ack("bob", &id).unwrap());
        assert!(s.list_new("bob").unwrap().is_empty());
        assert_eq!(s.list("bob", Folder::Cur).unwrap().len(), 1);
        assert!(dir.path().join(format!("mail/bob/cur/{id}.json")).exists());
        assert!(
            s.ack("bob", "0192f0c4-7c1e-7cc0-8000-000000000000")
                .is_err()
        );
        assert_eq!(s.get("bob", &id).unwrap().unwrap().1, Folder::Cur);
    }

    #[test]
    fn find_and_has_reply() {
        let (_d, s) = store();
        let orig = s.send(msg("alice", "bob", "q")).unwrap().message;
        assert_eq!(s.find(&orig.id, None).unwrap().unwrap().0, orig);
        assert!(!s.has_reply(&orig.id, "bob").unwrap());
        let mut r = msg("bob", "alice", "a");
        r.in_reply_to = Some(orig.id.clone());
        s.send(r).unwrap();
        assert!(s.has_reply(&orig.id, "bob").unwrap());
        assert!(!s.has_reply(&orig.id, "carol").unwrap());
        assert_eq!(s.inboxes().unwrap(), vec!["alice", "bob"]);
    }

    #[test]
    fn deliver_keeps_id_accepts_remote_from_and_dedupes() {
        let (_d, s) = store();
        let m = Message {
            id: new_id(),
            from: "x@laptop".into(),
            to: "agent".into(),
            created_at: Utc::now(),
            body: "hi".into(),
            thread: None,
            in_reply_to: None,
            key: None,
            expects_reply: true,
        };
        let r = s.deliver(m.clone()).unwrap();
        assert!(!r.duplicate);
        assert_eq!(r.message, m);
        assert_eq!(s.list_new("agent").unwrap(), vec![m.clone()]);
        // a retry of the same id is a duplicate, even after ack
        s.ack("agent", &m.id).unwrap();
        assert!(s.deliver(m.clone()).unwrap().duplicate);
        assert_eq!(s.list("agent", Folder::Cur).unwrap().len(), 1);
        let mut bad = m.clone();
        bad.id = new_id();
        bad.from = "x@".into();
        assert!(s.deliver(bad).is_err());
        // local sends never carry a machine part in `from`
        assert!(s.send(msg("x@laptop", "agent", "forged")).is_err());
    }

    #[test]
    fn rejects_bad_names() {
        let (_d, s) = store();
        assert!(s.send(msg("alice", "../etc", "x")).is_err());
        assert!(s.send(msg("a/b", "bob", "x")).is_err());
    }
}
