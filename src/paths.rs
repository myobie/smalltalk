//! Where smalltalk keeps its state. Everything hangs off one root directory,
//! `$SMALLTALK_HOME` (default `~/.smalltalk`), so tests can point it at a
//! temp dir.

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Home { root: root.into() }
    }

    /// Resolve from `SMALLTALK_HOME`, falling back to `$HOME/.smalltalk`.
    pub fn from_env_vars(smalltalk_home: Option<String>, home: Option<String>) -> Result<Self> {
        if let Some(h) = smalltalk_home.filter(|s| !s.is_empty()) {
            return Ok(Home::new(h));
        }
        match home.filter(|s| !s.is_empty()) {
            Some(h) => Ok(Home::new(Path::new(&h).join(".smalltalk"))),
            None => bail!("cannot find smalltalk home: set SMALLTALK_HOME or HOME"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }
    pub fn mail_dir(&self) -> PathBuf {
        self.root.join("mail")
    }
    pub fn inbox(&self, name: &str) -> PathBuf {
        self.mail_dir().join(name)
    }
    pub fn keys_dir(&self, name: &str) -> PathBuf {
        self.root.join("keys").join(name)
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }
    pub fn session_path(&self, name: &str) -> PathBuf {
        self.sessions_dir().join(format!("{name}.json"))
    }
    pub fn delivery_dir(&self, name: &str) -> PathBuf {
        self.root.join("delivery").join(name)
    }
    pub fn hook_log(&self) -> PathBuf {
        self.root.join("hook.log")
    }
}

/// Names become directory names, so keep them boring.
pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.contains("..");
    if !ok {
        bail!(
            "invalid name {name:?}: use 1-64 characters from [A-Za-z0-9._-], starting with a letter or digit"
        );
    }
    Ok(())
}

/// Message ids also become file names.
pub fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if !ok {
        bail!("invalid message id {id:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_resolution() {
        let h = Home::from_env_vars(Some("/x/st".into()), Some("/home/u".into())).unwrap();
        assert_eq!(h.root(), Path::new("/x/st"));
        let h = Home::from_env_vars(None, Some("/home/u".into())).unwrap();
        assert_eq!(h.root(), Path::new("/home/u/.smalltalk"));
        let h = Home::from_env_vars(Some(String::new()), Some("/home/u".into())).unwrap();
        assert_eq!(h.root(), Path::new("/home/u/.smalltalk"));
        assert!(Home::from_env_vars(None, None).is_err());
    }

    #[test]
    fn names() {
        for ok in ["nathan", "fabric-agent", "a", "x.y_z-1"] {
            validate_name(ok).unwrap();
        }
        for bad in ["", "../x", "a/b", ".hidden", "-x", "a..b", "sp ace"] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ids() {
        validate_id("0192f0c4-7c1e-7cc0-8000-000000000000").unwrap();
        assert!(validate_id("../etc").is_err());
        assert!(validate_id("").is_err());
    }
}
