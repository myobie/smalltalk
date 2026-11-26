//! Merge smalltalk's hooks and `crossSessionInbound: "accept"` into a Claude
//! Code settings JSON file without clobbering anything else in it.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::path::Path;

use crate::fsutil;

/// (event, matcher) pairs smalltalk hooks into.
pub const EVENTS: [(&str, Option<&str>); 4] = [
    ("SessionStart", None),
    ("PostToolUse", Some("*")),
    ("Stop", None),
    ("SessionEnd", None),
];

pub const HOOK_TIMEOUT_SECS: u64 = 10;

fn hook_command(bin: &str, event: &str) -> String {
    format!("{bin} hook {event}")
}

fn entry(bin: &str, event: &str, matcher: Option<&str>) -> Value {
    let mut e = Map::new();
    if let Some(m) = matcher {
        e.insert("matcher".into(), json!(m));
    }
    e.insert(
        "hooks".into(),
        json!([{"type": "command", "command": hook_command(bin, event), "timeout": HOOK_TIMEOUT_SECS}]),
    );
    Value::Object(e)
}

/// The settings a person can provision by hand (same as what `install`
/// merges in).
pub fn snippet(bin: &str) -> Value {
    let mut hooks = Map::new();
    for (event, matcher) in EVENTS {
        hooks.insert(event.into(), json!([entry(bin, event, matcher)]));
    }
    json!({"crossSessionInbound": "accept", "hooks": Value::Object(hooks)})
}

fn has_command(list: &[Value], command: &str) -> bool {
    list.iter().any(|e| {
        e.get("hooks").and_then(Value::as_array).is_some_and(|hs| {
            hs.iter()
                .any(|h| h.get("command").and_then(Value::as_str) == Some(command))
        })
    })
}

/// Merge into a parsed settings object. Returns whether anything changed.
pub fn merge(settings: &mut Value, bin: &str) -> Result<bool> {
    let obj = settings
        .as_object_mut()
        .context("settings file must contain a JSON object")?;
    let mut changed = false;
    if obj.get("crossSessionInbound").and_then(Value::as_str) != Some("accept") {
        obj.insert("crossSessionInbound".into(), json!("accept"));
        changed = true;
    }
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    let hooks = match hooks.as_object_mut() {
        Some(h) => h,
        None => bail!("\"hooks\" in settings is not an object"),
    };
    for (event, matcher) in EVENTS {
        let list = hooks.entry(event).or_insert_with(|| json!([]));
        let list = match list.as_array_mut() {
            Some(l) => l,
            None => bail!("\"hooks.{event}\" in settings is not an array"),
        };
        if !has_command(list, &hook_command(bin, event)) {
            list.push(entry(bin, event, matcher));
            changed = true;
        }
    }
    Ok(changed)
}

/// Remove smalltalk's hook commands (leaves `crossSessionInbound` alone, as
/// other tools may rely on it). Returns whether anything changed.
pub fn unmerge(settings: &mut Value, bin: &str) -> bool {
    let mut changed = false;
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    for (event, _) in EVENTS {
        let cmd = hook_command(bin, event);
        if let Some(list) = hooks.get_mut(event).and_then(Value::as_array_mut) {
            for e in list.iter_mut() {
                if let Some(hs) = e.get_mut("hooks").and_then(Value::as_array_mut) {
                    let before = hs.len();
                    hs.retain(|h| h.get("command").and_then(Value::as_str) != Some(cmd.as_str()));
                    changed |= hs.len() != before;
                }
            }
            list.retain(|e| {
                e.get("hooks")
                    .and_then(Value::as_array)
                    .is_none_or(|hs| !hs.is_empty())
            });
            if list.is_empty() {
                hooks.remove(event);
            }
        }
    }
    changed
}

fn load(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => serde_json::from_str(&s)
            .with_context(|| format!("{} is not valid JSON; not touching it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn store(path: &Path, settings: &Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    fsutil::atomic_write(path, text.as_bytes(), None)
        .with_context(|| format!("writing {}", path.display()))
}

/// Install into the settings file at `path` (created if missing).
pub fn install(path: &Path, bin: &str) -> Result<bool> {
    let mut settings = load(path)?;
    let changed = merge(&mut settings, bin)?;
    if changed {
        store(path, &settings)?;
    }
    Ok(changed)
}

pub fn uninstall(path: &Path, bin: &str) -> Result<bool> {
    let mut settings = load(path)?;
    let changed = unmerge(&mut settings, bin);
    if changed {
        store(path, &settings)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_into_empty() {
        let mut s = json!({});
        assert!(merge(&mut s, "smalltalk").unwrap());
        assert_eq!(s, snippet("smalltalk"));
        // idempotent
        assert!(!merge(&mut s, "smalltalk").unwrap());
        assert_eq!(s, snippet("smalltalk"));
    }

    #[test]
    fn merge_preserves_existing_settings_and_hooks() {
        let mut s = json!({
            "model": "opus",
            "crossSessionInbound": "hold",
            "permissions": {"allow": ["Bash(ls)"]},
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "other-tool stop"}]}],
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard"}]}]
            }
        });
        assert!(merge(&mut s, "/usr/local/bin/smalltalk").unwrap());
        assert_eq!(s["model"], "opus");
        assert_eq!(s["crossSessionInbound"], "accept");
        assert_eq!(s["permissions"]["allow"][0], "Bash(ls)");
        assert_eq!(s["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "guard");
        let stop = s["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "other-tool stop");
        assert_eq!(
            stop[1]["hooks"][0]["command"],
            "/usr/local/bin/smalltalk hook Stop"
        );
        assert_eq!(s["hooks"]["PostToolUse"][0]["matcher"], "*");
        // key order preserved: model stays first
        assert_eq!(s.as_object().unwrap().keys().next().unwrap(), "model");
    }

    #[test]
    fn merge_rejects_wrong_shapes() {
        assert!(merge(&mut json!([]), "st").is_err());
        assert!(merge(&mut json!({"hooks": []}), "st").is_err());
        assert!(merge(&mut json!({"hooks": {"Stop": {}}}), "st").is_err());
    }

    #[test]
    fn unmerge_removes_only_ours() {
        let mut s =
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "other"}]}]}});
        merge(&mut s, "st").unwrap();
        assert!(unmerge(&mut s, "st"));
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(s["hooks"].get("SessionStart").is_none());
        assert!(!unmerge(&mut s, "st"));
    }

    #[test]
    fn install_file_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("nested/settings.json");
        assert!(install(&p, "st").unwrap());
        assert!(!install(&p, "st").unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v, snippet("st"));
        assert!(uninstall(&p, "st").unwrap());
    }

    #[test]
    fn install_refuses_invalid_json() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("settings.json");
        std::fs::write(&p, "{ not json").unwrap();
        assert!(install(&p, "st").is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{ not json");
    }
}
