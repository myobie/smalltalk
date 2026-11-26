//! Claude session registrations: `<home>/sessions/<name>.json` (0600).
//!
//! The registration holds the session's inbox socket and token. The token
//! lets any local process inject a prompt into the session, so the file is
//! owner-only and never leaves the machine.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::fsutil;
use crate::paths::{Home, validate_name};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Registration {
    pub name: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// The Claude process (parent of the hook process).
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub registered_at: DateTime<Utc>,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
}

impl Registration {
    /// Can we poke this session's socket right now?
    pub fn is_live(&self) -> bool {
        !self.stale && self.token.is_some() && self.socket.as_ref().is_some_and(|s| s.exists())
    }

    /// Is a running session still listening on this registration's inbox
    /// socket? A crashed session can leave the socket file behind, so this
    /// connects (and hangs up without sending anything) rather than checking
    /// that the file exists.
    pub fn is_running(&self) -> bool {
        !self.stale
            && self
                .socket
                .as_ref()
                .is_some_and(|s| std::os::unix::net::UnixStream::connect(s).is_ok())
    }
}

pub fn save(home: &Home, reg: &Registration) -> Result<()> {
    validate_name(&reg.name)?;
    fsutil::ensure_private_dir(&home.sessions_dir())?;
    let mut bytes = serde_json::to_vec_pretty(reg)?;
    bytes.push(b'\n');
    let path = home.session_path(&reg.name);
    fsutil::atomic_write(&path, &bytes, Some(0o600))
        .with_context(|| format!("writing {}", path.display()))
}

pub fn load(home: &Home, name: &str) -> Result<Option<Registration>> {
    validate_name(name)?;
    let path = home.session_path(name);
    match std::fs::read(&path) {
        Ok(b) => Ok(Some(
            serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn all(home: &Home) -> Result<Vec<Registration>> {
    let mut out = vec![];
    let entries = match std::fs::read_dir(home.sessions_dir()) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) == Some("json")
            && let Ok(b) = std::fs::read(&p)
            && let Ok(r) = serde_json::from_slice::<Registration>(&b)
        {
            out.push(r);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn find_by_session(home: &Home, session_id: &str) -> Result<Option<Registration>> {
    Ok(all(home)?.into_iter().find(|r| r.session_id == session_id))
}

/// Mark `name`'s registration stale if it belongs to `session_id`.
pub fn mark_stale(home: &Home, name: &str, session_id: &str) -> Result<bool> {
    match load(home, name)? {
        Some(mut r) if r.session_id == session_id => {
            r.stale = true;
            r.ended_at = Some(Utc::now());
            save(home, &r)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn reg(name: &str, sid: &str) -> Registration {
        Registration {
            name: name.into(),
            session_id: sid.into(),
            transcript_path: None,
            socket: None,
            token: Some("secret".into()),
            pid: 1,
            cwd: None,
            registered_at: Utc::now(),
            stale: false,
            ended_at: None,
        }
    }

    #[test]
    fn save_is_private_and_loadable() {
        let d = tempfile::tempdir().unwrap();
        let home = Home::new(d.path());
        save(&home, &reg("bob", "s1")).unwrap();
        let p = home.session_path("bob");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(home.sessions_dir())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(load(&home, "bob").unwrap().unwrap().session_id, "s1");
        assert_eq!(find_by_session(&home, "s1").unwrap().unwrap().name, "bob");
        assert!(find_by_session(&home, "nope").unwrap().is_none());
        assert!(load(&home, "nobody").unwrap().is_none());
    }

    #[test]
    fn stale_only_for_matching_session() {
        let d = tempfile::tempdir().unwrap();
        let home = Home::new(d.path());
        save(&home, &reg("bob", "s2")).unwrap();
        assert!(!mark_stale(&home, "bob", "s1").unwrap());
        assert!(!load(&home, "bob").unwrap().unwrap().stale);
        assert!(mark_stale(&home, "bob", "s2").unwrap());
        assert!(load(&home, "bob").unwrap().unwrap().stale);
    }

    #[test]
    fn liveness_needs_socket_file() {
        let d = tempfile::tempdir().unwrap();
        let mut r = reg("bob", "s");
        assert!(!r.is_live());
        let sock = d.path().join("sock");
        std::fs::write(&sock, "").unwrap();
        r.socket = Some(sock);
        assert!(r.is_live());
        r.stale = true;
        assert!(!r.is_live());
    }
}
