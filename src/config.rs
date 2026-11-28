//! `<home>/config.toml`: who am I by default, known names, and settings.
//!
//! Reads go through serde (with defaults); writes go through `toml_edit` so
//! that commands like `smalltalk config set` update a hand-written file in
//! place, keeping its comments and layout.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use toml_edit::{DocumentMut, Item, Table, Value};

use crate::fsutil;
use crate::paths::validate_name;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Default identity for the CLI (`--from`, `read`, `wait`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<String>,
    /// Known names. Inbox directories are created for these by `init`, and
    /// `cwd` maps working directories to a name (used by hooks).
    #[serde(default)]
    pub names: BTreeMap<String, NameConfig>,
    #[serde(default)]
    pub delivery: DeliveryConfig,
    #[serde(default)]
    pub wait: WaitConfig,
    #[serde(default)]
    pub claude: ClaudeConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub fabric: FabricConfig,
}

/// Mail to other machines over fabric (`name@peer`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct FabricConfig {
    /// How long a send waits for an away peer before queueing the message
    /// in the outbox, in seconds.
    pub connect_wait_secs: f64,
    /// Minimum time between automatic outbox retries, in seconds.
    pub retry_secs: u64,
    /// A queued message older than this (from when it was first queued)
    /// moves to the dead letters at the next retry. A duration such as
    /// `3d`, `12h`, `1h30m`, `90s`.
    pub outbox_max_age: String,
}

impl FabricConfig {
    pub fn outbox_max_age(&self) -> Result<chrono::Duration> {
        parse_duration(&self.outbox_max_age).context("fabric.outbox_max_age")
    }
}

/// Parse a duration: one or more `<number><unit>` with units `s`, `m`, `h`,
/// `d` (`3d`, `1h30m`, `90s`). Must be more than zero.
pub fn parse_duration(s: &str) -> Result<chrono::Duration> {
    let mut total: i64 = 0;
    let mut num = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit: i64 = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => bail!("invalid duration {s:?}: use e.g. 3d, 12h, 1h30m, 90s"),
        };
        if num.is_empty() {
            bail!("invalid duration {s:?}: a unit needs a number before it");
        }
        let n: i64 = num.parse().context("duration number too large")?;
        total = n
            .checked_mul(unit)
            .and_then(|x| total.checked_add(x))
            .context("duration too large")?;
        num.clear();
    }
    if !num.is_empty() {
        bail!("invalid duration {s:?}: {num} needs a unit (s, m, h or d)");
    }
    if total <= 0 {
        bail!("invalid duration {s:?}: must be more than zero");
    }
    Ok(chrono::Duration::seconds(total))
}

impl Default for FabricConfig {
    fn default() -> Self {
        FabricConfig {
            connect_wait_secs: 5.0,
            retry_secs: 30,
            outbox_max_age: "3d".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NameConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Working directories (and their subdirectories) that belong to this name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cwd: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct DeliveryConfig {
    /// Poke a live Claude session's inbox socket on send.
    pub poke: bool,
    /// Connect/write timeout for the socket poke, in milliseconds.
    pub socket_timeout_ms: u64,
    /// How long a socket delivery may stay unconfirmed before hooks hand the
    /// message over again, in seconds.
    pub grace_secs: u64,
    /// Stop automatic redelivery of a message after this many attempts.
    pub max_attempts: u32,
    /// How many times the Stop hook reminds about an owed reply.
    pub max_reply_reminders: u32,
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        DeliveryConfig {
            poke: true,
            socket_timeout_ms: 500,
            grace_secs: 10,
            max_attempts: 5,
            max_reply_reminders: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct WaitConfig {
    /// Poll interval for `smalltalk wait` (also the safety rescan interval
    /// when filesystem notifications are used), in milliseconds.
    pub poll_interval_ms: u64,
}

impl Default for WaitConfig {
    fn default() -> Self {
        WaitConfig {
            poll_interval_ms: 250,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClaudeConfig {
    /// Name for Claude sessions when neither `SMALLTALK_NAME` nor a `cwd`
    /// mapping applies. Unset means such sessions are not registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpConfig {
    /// Identity used by the MCP server when a tool call has no `from`/`name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Allowed tools. Unset means all tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_tools: Option<Vec<String>>,
    /// Named listener profiles, selected with `smalltalk mcp --profile P`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, McpProfile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_tools: Option<Vec<String>>,
}

impl Config {
    /// Load from `path`; a missing file is the default config.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(s) => Config::parse(&s).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn parse(s: &str) -> Result<Config> {
        let cfg: Config = toml::from_str(s)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(me) = &self.me {
            validate_name(me)?;
        }
        if let Some(n) = &self.claude.default_name {
            validate_name(n)?;
        }
        for name in self.names.keys() {
            validate_name(name)?;
        }
        self.fabric.outbox_max_age()?;
        Ok(())
    }

    /// Map a working directory to a name via `[names.X] cwd = [...]`. The
    /// longest matching directory wins.
    pub fn name_for_cwd(&self, cwd: &Path) -> Option<String> {
        let mut best: Option<(usize, &String)> = None;
        for (name, nc) in &self.names {
            for dir in &nc.cwd {
                let dir_path = PathBuf::from(dir);
                if cwd.starts_with(&dir_path) {
                    let len = dir_path.components().count();
                    if best.is_none_or(|(l, _)| len > l) {
                        best = Some((len, name));
                    }
                }
            }
        }
        best.map(|(_, n)| n.clone())
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }
}

/// The file `smalltalk init` writes when there is no config yet.
pub fn template(me: Option<&str>) -> String {
    let me_line = match me {
        Some(m) => format!("me = {}\n", Value::from(m)),
        None => "# me = \"nathan\"\n".to_string(),
    };
    format!(
        r#"# smalltalk configuration. Every `smalltalk config`/`names` command edits
# this file; you can also edit it by hand.

# Default identity for the CLI (send --from, read, wait).
{me_line}
# Known names. `cwd` maps working directories to a name for Claude hooks.
# [names.fabric-agent]
# description = "the fabric repo agent"
# cwd = ["/Users/me/src/fabric"]

# [delivery]
# poke = true               # poke live Claude sessions on send
# socket_timeout_ms = 500
# grace_secs = 10           # wait this long for a socket delivery to show up
# max_attempts = 5
# max_reply_reminders = 2

# [wait]
# poll_interval_ms = 250

# [claude]
# default_name = "claude"   # name for sessions with no SMALLTALK_NAME/cwd match

# [mcp]
# name = "nathan"
# allow_tools = ["smalltalk_send", "smalltalk_read", "smalltalk_reply", "smalltalk_ack"]
# [mcp.profiles.send-only]
# allow_tools = ["smalltalk_send"]

# Mail to name@peer goes over fabric (docs/fabric.md).
# [fabric]
# connect_wait_secs = 5     # wait this long for an away peer, then queue in the outbox
# retry_secs = 30           # retry the outbox at most this often
# outbox_max_age = "3d"     # then a queued message moves to the dead letters
"#
    )
}

/// An editable view of the config file that preserves formatting.
pub struct ConfigFile {
    path: PathBuf,
    doc: DocumentMut,
}

impl ConfigFile {
    pub fn open(path: &Path) -> Result<ConfigFile> {
        let text = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let doc =
            DocumentMut::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        Ok(ConfigFile {
            path: path.to_path_buf(),
            doc,
        })
    }

    pub fn from_str(path: &Path, text: &str) -> Result<ConfigFile> {
        Ok(ConfigFile {
            path: path.to_path_buf(),
            doc: DocumentMut::from_str(text)?,
        })
    }

    /// Set a dotted key (`me`, `delivery.grace_secs`, `names.bob.cwd`). The
    /// value is parsed as TOML if possible (`10`, `true`, `["a"]`), otherwise
    /// taken as a string.
    pub fn set(&mut self, key: &str, raw: &str) -> Result<()> {
        let value = parse_value(raw);
        let parts = split_key(key)?;
        let (last, tables) = parts.split_last().expect("non-empty");
        let table = table_path(self.doc.as_table_mut(), tables)?;
        match table.get_mut(last) {
            // Replace in place so the key's comments and spacing survive.
            Some(Item::Value(existing)) => {
                let decor = existing.decor().clone();
                *existing = value;
                *existing.decor_mut() = decor;
            }
            _ => {
                table.insert(last, Item::Value(value));
            }
        }
        Ok(())
    }

    /// Remove a dotted key. Returns whether it existed.
    pub fn unset(&mut self, key: &str) -> Result<bool> {
        let parts = split_key(key)?;
        let (last, tables) = parts.split_last().expect("non-empty");
        let mut table = self.doc.as_table_mut();
        for t in tables {
            match table.get_mut(t).and_then(Item::as_table_mut) {
                Some(next) => table = next,
                None => return Ok(false),
            }
        }
        Ok(table.remove(last).is_some())
    }

    /// Add or update `[names.NAME]`.
    pub fn add_name(
        &mut self,
        name: &str,
        description: Option<&str>,
        cwds: &[String],
    ) -> Result<()> {
        validate_name(name)?;
        let names = table_path(self.doc.as_table_mut(), &["names".to_string()])?;
        names.set_implicit(true);
        if !names.contains_key(name) {
            names.insert(name, Item::Table(Table::new()));
        }
        let entry = names
            .get_mut(name)
            .and_then(Item::as_table_mut)
            .context("names entry is not a table")?;
        if let Some(d) = description {
            entry.insert("description", Item::Value(Value::from(d)));
        }
        if !cwds.is_empty() {
            let mut existing: Vec<String> = entry
                .get("cwd")
                .and_then(Item::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            for c in cwds {
                if !existing.contains(c) {
                    existing.push(c.clone());
                }
            }
            let mut arr = toml_edit::Array::new();
            for c in existing {
                arr.push(c);
            }
            entry.insert("cwd", Item::Value(Value::Array(arr)));
        }
        Ok(())
    }

    pub fn remove_name(&mut self, name: &str) -> bool {
        self.doc
            .get_mut("names")
            .and_then(Item::as_table_mut)
            .is_some_and(|t| t.remove(name).is_some())
    }

    /// Validate against the schema, then write atomically.
    pub fn save(&self) -> Result<Config> {
        let text = self.doc.to_string();
        let cfg = Config::parse(&text).context("refusing to write an invalid config")?;
        fsutil::atomic_write(&self.path, text.as_bytes(), None)
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(cfg)
    }
}

fn split_key(key: &str) -> Result<Vec<String>> {
    let parts: Vec<String> = key.split('.').map(str::to_string).collect();
    if parts.iter().any(|p| p.is_empty()) {
        bail!("invalid key {key:?}");
    }
    Ok(parts)
}

fn table_path<'a>(mut table: &'a mut Table, path: &[String]) -> Result<&'a mut Table> {
    for p in path {
        if !table.contains_key(p) {
            let mut t = Table::new();
            t.set_implicit(true);
            table.insert(p, Item::Table(t));
        }
        table = table
            .get_mut(p)
            .and_then(Item::as_table_mut)
            .with_context(|| format!("{p} is not a table"))?;
    }
    Ok(table)
}

fn parse_value(raw: &str) -> Value {
    match Value::from_str(raw) {
        Ok(v) => v.decorated(" ", ""),
        Err(_) => Value::from(raw).decorated(" ", ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(&dir.path().join("config.toml")).unwrap();
        assert_eq!(cfg, Config::default());
        assert_eq!(cfg.delivery.max_reply_reminders, 2);
        assert!(cfg.delivery.poke);
    }

    #[test]
    fn template_parses() {
        let cfg = Config::parse(&template(Some("nathan"))).unwrap();
        assert_eq!(cfg.me.as_deref(), Some("nathan"));
        Config::parse(&template(None)).unwrap();
    }

    #[test]
    fn rejects_unknown_keys_and_bad_names() {
        assert!(Config::parse("bogus = 1").is_err());
        assert!(Config::parse("[delivery]\nbogus = 1").is_err());
        assert!(Config::parse("me = \"../x\"").is_err());
    }

    #[test]
    fn set_preserves_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "# my comment\nme = \"a\"\n").unwrap();
        let mut f = ConfigFile::open(&path).unwrap();
        f.set("me", "nathan").unwrap();
        f.set("delivery.grace_secs", "30").unwrap();
        f.set("mcp.allow_tools", r#"["smalltalk_send"]"#).unwrap();
        f.set("delivery.poke", "false").unwrap();
        let cfg = f.save().unwrap();
        assert_eq!(cfg.me.as_deref(), Some("nathan"));
        assert_eq!(cfg.delivery.grace_secs, 30);
        assert!(!cfg.delivery.poke);
        assert_eq!(
            cfg.mcp.allow_tools,
            Some(vec!["smalltalk_send".to_string()])
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my comment\n"), "{text}");
        assert!(text.contains("[delivery]"), "{text}");
    }

    #[test]
    fn invalid_set_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut f = ConfigFile::open(&path).unwrap();
        f.set("delivery.grace_secs", "\"soon\"").unwrap();
        assert!(f.save().is_err());
        assert!(!path.exists());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3d").unwrap().num_seconds(), 3 * 86400);
        assert_eq!(parse_duration("1h30m").unwrap().num_seconds(), 5400);
        assert_eq!(parse_duration("90s").unwrap().num_seconds(), 90);
        assert_eq!(parse_duration(" 2s ").unwrap().num_seconds(), 2);
        for bad in [
            "",
            "3",
            "d",
            "3w",
            "0s",
            "-1d",
            "1.5h",
            "99999999999999999999d",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        assert!(Config::parse("[fabric]\noutbox_max_age = \"soon\"").is_err());
        let c = Config::parse("[fabric]\noutbox_max_age = \"2s\"").unwrap();
        assert_eq!(c.fabric.outbox_max_age().unwrap().num_seconds(), 2);
        assert_eq!(Config::default().fabric.outbox_max_age, "3d");
    }

    #[test]
    fn unset_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut f =
            ConfigFile::from_str(&path, "me = \"a\"\n[delivery]\ngrace_secs = 3\n").unwrap();
        assert!(f.unset("delivery.grace_secs").unwrap());
        assert!(!f.unset("delivery.nope").unwrap());
        assert!(!f.unset("nope.nope").unwrap());
        let cfg = f.save().unwrap();
        assert_eq!(cfg.delivery.grace_secs, 10);
    }

    #[test]
    fn names_and_cwd_mapping() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut f = ConfigFile::open(&path).unwrap();
        f.add_name("fabric", Some("fabric agent"), &["/src/fabric".into()])
            .unwrap();
        f.add_name("fabric-ui", None, &["/src/fabric/ui".into()])
            .unwrap();
        f.add_name("fabric", None, &["/src/fabric".into(), "/src/fab2".into()])
            .unwrap();
        let cfg = f.save().unwrap();
        assert_eq!(cfg.names["fabric"].cwd, vec!["/src/fabric", "/src/fab2"]);
        assert_eq!(
            cfg.names["fabric"].description.as_deref(),
            Some("fabric agent")
        );
        assert_eq!(
            cfg.name_for_cwd(Path::new("/src/fabric/x")).as_deref(),
            Some("fabric")
        );
        assert_eq!(
            cfg.name_for_cwd(Path::new("/src/fabric/ui/y")).as_deref(),
            Some("fabric-ui")
        );
        assert_eq!(cfg.name_for_cwd(Path::new("/src/fabricator")), None);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[names.fabric]"), "{text}");

        let mut f = ConfigFile::open(&path).unwrap();
        assert!(f.remove_name("fabric-ui"));
        let cfg = f.save().unwrap();
        assert!(!cfg.names.contains_key("fabric-ui"));
        assert!(f.add_name("../bad", None, &[]).is_err());
    }
}
