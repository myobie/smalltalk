//! Operations shared by the CLI, hooks, and MCP server.

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::env::Env;
use crate::message::Message;
use crate::paths::{Address, Home, validate_name};
use crate::session;
use crate::store::{Folder, NewMessage, SendResult, Store};

#[derive(Debug, Clone)]
pub struct App {
    pub home: Home,
    pub config: Config,
    pub store: Store,
    /// The fabric binary for mail to `name@peer`.
    pub fabric_bin: std::path::PathBuf,
    /// This smalltalk binary, for background outbox retries (none: no
    /// background retries).
    pub exe: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SendOutcome {
    pub id: String,
    pub to: String,
    pub duplicate: bool,
    /// Whether a live Claude session for `to` was poked over its socket
    /// (on the peer's machine, for `name@peer`).
    pub poked: bool,
    /// Mail to `name@peer` whose peer could not be reached: it waits in the
    /// outbox and is retried later.
    pub queued: bool,
    /// Why it was queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip)]
    pub message: Message,
}

impl App {
    pub fn open(home: Home) -> Result<App> {
        let config = Config::load(&home.config_path())?;
        Ok(App::with_config(home, config))
    }

    pub fn with_config(home: Home, config: Config) -> App {
        let store = Store::new(home.clone());
        App {
            home,
            config,
            store,
            fabric_bin: "fabric".into(),
            exe: None,
        }
    }

    /// Take the fabric binary (`FABRIC_BIN`) and this binary's path from the
    /// process environment.
    pub fn with_env(mut self, env: &Env) -> App {
        if let Some(b) = &env.fabric_bin {
            self.fabric_bin = b.clone();
        }
        self.exe = env.exe.clone();
        self
    }

    /// Who is the CLI user? `--from`/`NAME` flag, then `SMALLTALK_NAME`, then
    /// the registered Claude session this process runs inside, then a `cwd`
    /// mapping, then `me` in config.
    pub fn resolve_name(&self, env: &Env, flag: Option<&str>) -> Result<String> {
        let name = self.try_resolve_name(env, flag)?;
        name.context(
            "no identity: pass a name (--from/--name), set SMALLTALK_NAME, or run `smalltalk init --me NAME`",
        )
    }

    pub fn try_resolve_name(&self, env: &Env, flag: Option<&str>) -> Result<Option<String>> {
        let name = if let Some(f) = flag {
            Some(f.to_string())
        } else if let Some(n) = &env.smalltalk_name {
            Some(n.clone())
        } else if let Some(r) = env
            .claude_session_id
            .as_deref()
            .and_then(|sid| session::find_by_session(&self.home, sid).ok().flatten())
        {
            Some(r.name)
        } else if let Some(n) = env.cwd.as_deref().and_then(|c| self.config.name_for_cwd(c)) {
            Some(n)
        } else {
            self.config.me.clone()
        };
        if let Some(n) = &name {
            validate_name(n)?;
        }
        Ok(name)
    }

    /// Store a message and, if the recipient is a live Claude session, poke
    /// it (best effort). `name@peer` goes to that mailbox on a fabric peer.
    pub fn send(&self, new: NewMessage) -> Result<SendOutcome> {
        if let Address::Remote { name, peer } = Address::parse(&new.to)? {
            return crate::outbox::send_remote(self, new, &name, &peer);
        }
        let SendResult { message, duplicate } = self.store.send(new)?;
        let poked = if duplicate {
            false
        } else {
            crate::delivery::poke_after_send(self, &message)
        };
        Ok(SendOutcome {
            id: message.id.clone(),
            to: message.to.clone(),
            duplicate,
            poked,
            queued: false,
            note: None,
            message,
        })
    }

    /// Reply to message `id` as `from`: goes to the original sender (over
    /// fabric when it is `name@peer`) with `in_reply_to` set and the thread
    /// carried over.
    pub fn reply(
        &self,
        from: &str,
        id: &str,
        body: String,
        key: Option<String>,
        expects_reply: bool,
    ) -> Result<SendOutcome> {
        let (orig, _) = self
            .store
            .find(id, Some(from))?
            .with_context(|| format!("no message with id {id}"))?;
        self.send(NewMessage {
            from: from.to_string(),
            to: orig.from.clone(),
            body,
            thread: Some(orig.thread.clone().unwrap_or_else(|| orig.id.clone())),
            in_reply_to: Some(orig.id.clone()),
            key,
            expects_reply,
        })
    }

    /// Ack `id`. With `name`, only that inbox; otherwise the message is found
    /// wherever it is (ids are unique), preferring `prefer`.
    pub fn ack(
        &self,
        id: &str,
        name: Option<&str>,
        prefer: Option<&str>,
    ) -> Result<(String, bool)> {
        let inbox = match name {
            Some(n) => n.to_string(),
            None => match self.store.find(id, prefer)? {
                Some((m, _)) => m.to,
                None => bail!("no message with id {id}"),
            },
        };
        let moved = self.store.ack(&inbox, id)?;
        Ok((inbox, moved))
    }

    pub fn read(&self, name: &str, all: bool) -> Result<Vec<(Message, Folder)>> {
        let mut out: Vec<(Message, Folder)> = vec![];
        if all {
            out.extend(
                self.store
                    .list(name, Folder::Cur)?
                    .into_iter()
                    .map(|m| (m, Folder::Cur)),
            );
        }
        out.extend(
            self.store
                .list_new(name)?
                .into_iter()
                .map(|m| (m, Folder::New)),
        );
        out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn app(cfg: &str) -> (tempfile::TempDir, App) {
        let d = tempfile::tempdir().unwrap();
        let a = App::with_config(Home::new(d.path()), Config::parse(cfg).unwrap());
        (d, a)
    }

    #[test]
    fn name_resolution_order() {
        let (_d, a) = app("me = \"nathan\"\n[names.agent]\ncwd = [\"/src/agent\"]\n");
        let mut env = Env::default();
        assert_eq!(a.resolve_name(&env, None).unwrap(), "nathan");
        env.cwd = Some(PathBuf::from("/src/agent/sub"));
        assert_eq!(a.resolve_name(&env, None).unwrap(), "agent");
        session::save(
            &a.home,
            &session::Registration {
                name: "claude-x".into(),
                session_id: "sid".into(),
                transcript_path: None,
                socket: None,
                token: None,
                pid: 1,
                cwd: None,
                registered_at: chrono::Utc::now(),
                stale: false,
                ended_at: None,
            },
        )
        .unwrap();
        env.claude_session_id = Some("sid".into());
        assert_eq!(a.resolve_name(&env, None).unwrap(), "claude-x");
        env.smalltalk_name = Some("envname".into());
        assert_eq!(a.resolve_name(&env, None).unwrap(), "envname");
        assert_eq!(a.resolve_name(&env, Some("flag")).unwrap(), "flag");
        assert!(a.resolve_name(&env, Some("../x")).is_err());
    }

    #[test]
    fn no_identity_is_an_error() {
        let (_d, a) = app("");
        assert!(a.resolve_name(&Env::default(), None).is_err());
    }

    #[test]
    fn reply_threads_and_targets_sender() {
        let (_d, a) = app("");
        let orig = a
            .send(NewMessage {
                from: "alice".into(),
                to: "bob".into(),
                body: "q?".into(),
                expects_reply: true,
                ..Default::default()
            })
            .unwrap();
        let r = a.reply("bob", &orig.id, "a!".into(), None, false).unwrap();
        assert_eq!(r.to, "alice");
        let got = a.store.list_new("alice").unwrap();
        assert_eq!(got[0].in_reply_to.as_deref(), Some(orig.id.as_str()));
        assert_eq!(got[0].thread.as_deref(), Some(orig.id.as_str()));
        assert!(a.store.has_reply(&orig.id, "bob").unwrap());
    }

    #[test]
    fn ack_finds_message_anywhere() {
        let (_d, a) = app("");
        let m = a
            .send(NewMessage {
                from: "alice".into(),
                to: "bob".into(),
                body: "x".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(a.ack(&m.id, None, None).unwrap(), ("bob".to_string(), true));
        assert_eq!(a.read("bob", false).unwrap().len(), 0);
        assert_eq!(a.read("bob", true).unwrap().len(), 1);
    }
}
