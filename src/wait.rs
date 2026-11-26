//! `smalltalk wait`: block until a matching message is in an inbox.
//!
//! Uses filesystem notifications on `<inbox>/new` when available, with a
//! periodic rescan as a safety net; pure polling is also available (and is
//! the fallback if a watcher cannot be created).

use anyhow::Result;
use notify::{RecursiveMode, Watcher};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::message::Message;
use crate::store::Store;

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub from: Option<String>,
    /// Matches if the message's thread or key equals the token, or its body
    /// contains it.
    pub token: Option<String>,
    pub reply_to: Option<String>,
}

impl Filter {
    pub fn matches(&self, m: &Message) -> bool {
        if let Some(f) = &self.from
            && &m.from != f
        {
            return false;
        }
        if let Some(r) = &self.reply_to
            && m.in_reply_to.as_ref() != Some(r)
        {
            return false;
        }
        if let Some(t) = &self.token {
            let hit = m.thread.as_ref() == Some(t)
                || m.key.as_ref() == Some(t)
                || m.body.contains(t.as_str());
            if !hit {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Notify,
    Poll,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub filter: Filter,
    pub timeout: Option<Duration>,
    pub mode: Mode,
    pub poll_interval: Duration,
    /// Ignore messages already unread when the wait starts.
    pub new_only: bool,
}

fn scan(store: &Store, name: &str, filter: &Filter, ignore: &[String]) -> Result<Option<Message>> {
    Ok(store
        .list_new(name)?
        .into_iter()
        .find(|m| !ignore.contains(&m.id) && filter.matches(m)))
}

/// Returns the first matching message, or `None` on timeout.
pub fn wait(store: &Store, name: &str, opts: &Options) -> Result<Option<Message>> {
    let base = store.ensure_inbox(name)?;
    let deadline = opts.timeout.map(|t| Instant::now() + t);

    // Set up the watcher before the first scan so nothing slips between.
    let (tx, rx) = mpsc::channel();
    let mut watcher = None;
    if opts.mode == Mode::Notify {
        let w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let _ = tx.send(res.is_ok());
        })
        .and_then(|mut w| {
            w.watch(&base.join("new"), RecursiveMode::NonRecursive)
                .map(|_| w)
        });
        watcher = w.ok();
    }

    let ignore: Vec<String> = if opts.new_only {
        store.list_new(name)?.into_iter().map(|m| m.id).collect()
    } else {
        vec![]
    };

    loop {
        if let Some(m) = scan(store, name, &opts.filter, &ignore)? {
            return Ok(Some(m));
        }
        let remaining = match deadline {
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    return Ok(None);
                }
                d - now
            }
            None => Duration::MAX,
        };
        if watcher.is_some() {
            // Wake on any event; rescan at least every few poll intervals in
            // case an event is missed.
            let tick = (opts.poll_interval * 8).min(remaining);
            match rx.recv_timeout(tick) {
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => watcher = None,
            }
            // Drain bursts.
            while rx.try_recv().is_ok() {}
        } else {
            std::thread::sleep(opts.poll_interval.min(remaining));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Home;
    use crate::store::NewMessage;

    fn m(from: &str, body: &str) -> Message {
        Message {
            id: crate::message::new_id(),
            from: from.into(),
            to: "bob".into(),
            created_at: chrono::Utc::now(),
            body: body.into(),
            thread: Some("th".into()),
            in_reply_to: Some("r1".into()),
            key: Some("k".into()),
            expects_reply: false,
        }
    }

    #[test]
    fn filters() {
        let msg = m("alice", "the magic word is xyzzy");
        assert!(Filter::default().matches(&msg));
        assert!(
            Filter {
                from: Some("alice".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
        assert!(
            !Filter {
                from: Some("carol".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
        assert!(
            Filter {
                reply_to: Some("r1".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
        assert!(
            !Filter {
                reply_to: Some("r2".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
        for t in ["xyzzy", "th", "k"] {
            assert!(
                Filter {
                    token: Some(t.into()),
                    ..Default::default()
                }
                .matches(&msg),
                "{t}"
            );
        }
        assert!(
            !Filter {
                token: Some("plugh".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
        assert!(
            !Filter {
                from: Some("alice".into()),
                token: Some("plugh".into()),
                ..Default::default()
            }
            .matches(&msg)
        );
    }

    fn run(mode: Mode) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(Home::new(d.path()));
        let s2 = store.clone();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s2.send(NewMessage {
                from: "carol".into(),
                to: "bob".into(),
                body: "noise".into(),
                ..Default::default()
            })
            .unwrap();
            std::thread::sleep(Duration::from_millis(100));
            s2.send(NewMessage {
                from: "alice".into(),
                to: "bob".into(),
                body: "signal".into(),
                ..Default::default()
            })
            .unwrap();
        });
        let opts = Options {
            filter: Filter {
                from: Some("alice".into()),
                ..Default::default()
            },
            timeout: Some(Duration::from_secs(10)),
            mode,
            poll_interval: Duration::from_millis(50),
            new_only: false,
        };
        let start = Instant::now();
        let got = wait(&store, "bob", &opts).unwrap().expect("message");
        assert_eq!(got.body, "signal");
        assert!(start.elapsed() < Duration::from_secs(5));
        sender.join().unwrap();
    }

    #[test]
    fn wakes_with_notify() {
        run(Mode::Notify);
    }

    #[test]
    fn wakes_with_polling() {
        run(Mode::Poll);
    }

    #[test]
    fn times_out() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(Home::new(d.path()));
        for mode in [Mode::Notify, Mode::Poll] {
            let opts = Options {
                filter: Filter::default(),
                timeout: Some(Duration::from_millis(200)),
                mode,
                poll_interval: Duration::from_millis(20),
                new_only: false,
            };
            let start = Instant::now();
            assert!(wait(&store, "bob", &opts).unwrap().is_none());
            assert!(start.elapsed() >= Duration::from_millis(200));
        }
    }

    #[test]
    fn existing_unread_returns_immediately_unless_new_only() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::new(Home::new(d.path()));
        store
            .send(NewMessage {
                from: "alice".into(),
                to: "bob".into(),
                body: "old".into(),
                ..Default::default()
            })
            .unwrap();
        let mut opts = Options {
            filter: Filter::default(),
            timeout: Some(Duration::from_millis(100)),
            mode: Mode::Poll,
            poll_interval: Duration::from_millis(20),
            new_only: false,
        };
        assert_eq!(wait(&store, "bob", &opts).unwrap().unwrap().body, "old");
        opts.new_only = true;
        assert!(wait(&store, "bob", &opts).unwrap().is_none());
    }
}
