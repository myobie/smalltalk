//! `smalltalk hook <event>`: Claude Code hook handlers.
//!
//! Handlers return the JSON (if any) to print on stdout. The CLI wrapper
//! guarantees hooks never fail Claude: errors and panics are logged to
//! `<home>/hook.log` and the process exits 0 with no output.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

use crate::app::App;
use crate::claude::transcript;
use crate::delivery::{self, Attempt, Pending, Via};
use crate::env::Env;
use crate::message::Message;
use crate::paths::validate_name;
use crate::session::{self, Registration};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Payload {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<PathBuf>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub stop_hook_active: bool,
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
}

impl Payload {
    pub fn parse(s: &str) -> Result<Payload> {
        if s.trim().is_empty() {
            return Ok(Payload::default());
        }
        Ok(serde_json::from_str(s)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    SessionStart,
    Stop,
    PostToolUse,
    SessionEnd,
}

impl Event {
    pub fn parse(s: &str) -> Option<Event> {
        match s {
            "SessionStart" | "session-start" => Some(Event::SessionStart),
            "Stop" | "stop" => Some(Event::Stop),
            "PostToolUse" | "post-tool-use" => Some(Event::PostToolUse),
            "SessionEnd" | "session-end" => Some(Event::SessionEnd),
            _ => None,
        }
    }
}

/// Which smalltalk name is this session? For SessionStart: `SMALLTALK_NAME`,
/// then a `cwd` mapping, then `[claude] default_name`. Later events first
/// look up the registration made for this session id.
fn session_name(app: &App, env: &Env, p: &Payload, event: Event) -> Option<String> {
    if event != Event::SessionStart
        && let Some(sid) = &p.session_id
        && let Ok(Some(r)) = session::find_by_session(&app.home, sid)
    {
        return Some(r.name);
    }
    let cwd = p.cwd.as_deref().or(env.cwd.as_deref());
    env.smalltalk_name
        .clone()
        .or_else(|| cwd.and_then(|c| app.config.name_for_cwd(c)))
        .or_else(|| app.config.claude.default_name.clone())
        .filter(|n| validate_name(n).is_ok())
}

fn register(app: &App, env: &Env, p: &Payload, name: &str, now: DateTime<Utc>) -> Result<()> {
    let session_id = p
        .session_id
        .clone()
        .or_else(|| env.claude_session_id.clone())
        .unwrap_or_default();
    session::save(
        &app.home,
        &Registration {
            name: name.to_string(),
            session_id,
            transcript_path: p.transcript_path.clone(),
            socket: env.claude_socket.clone(),
            token: env.claude_token.clone(),
            pid: std::os::unix::process::parent_id(),
            cwd: p.cwd.clone().or_else(|| env.cwd.clone()),
            registered_at: now,
            stale: false,
            ended_at: None,
        },
    )
}

/// Register if this name has no usable registration (e.g. smalltalk was
/// installed mid-session). Never steals a live registration from another
/// session.
fn ensure_registered(app: &App, env: &Env, p: &Payload, name: &str, now: DateTime<Utc>) {
    let existing = session::load(&app.home, name).ok().flatten();
    let needs = match &existing {
        None => true,
        Some(r) => r.stale && Some(&r.session_id) != p.session_id.as_ref(),
    };
    if needs && p.session_id.is_some() {
        let _ = register(app, env, p, name, now);
    }
}

fn record(
    app: &App,
    name: &str,
    p: &Payload,
    via: Via,
    msgs: &[Message],
    now: DateTime<Utc>,
) -> Result<()> {
    let offset = p
        .transcript_path
        .as_deref()
        .map(transcript::len)
        .unwrap_or(0);
    for m in msgs {
        delivery::record_attempt(
            &app.home,
            name,
            &m.id,
            Attempt {
                via,
                at: now,
                session_id: p.session_id.clone().unwrap_or_default(),
                transcript_path: p.transcript_path.clone(),
                transcript_offset: offset,
                socket_msg_id: None,
            },
        )?;
    }
    Ok(())
}

fn age_secs(p: &Pending, now: DateTime<Utc>) -> Option<i64> {
    p.state
        .as_ref()
        .and_then(|s| s.last_attempt())
        .map(|a| (now - a.at).num_seconds())
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

pub fn handle(
    app: &App,
    env: &Env,
    event: Event,
    p: &Payload,
    now: DateTime<Utc>,
) -> Result<Option<Value>> {
    let Some(name) = session_name(app, env, p, event) else {
        return Ok(None);
    };
    match event {
        Event::SessionStart => session_start(app, env, p, &name, now),
        Event::Stop => stop(app, env, p, &name, now),
        Event::PostToolUse => post_tool_use(app, env, p, &name, now),
        Event::SessionEnd => {
            if let Some(sid) = &p.session_id {
                session::mark_stale(&app.home, &name, sid)?;
            }
            Ok(None)
        }
    }
}

fn session_start(
    app: &App,
    env: &Env,
    p: &Payload,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Option<Value>> {
    // One running session per name: a name is a mailbox, and two sessions
    // reading one mailbox would race each other for its mail.
    if let Some(held) = session::load(&app.home, name)?
        && Some(&held.session_id) != p.session_id.as_ref()
        && held.is_running()
    {
        return Ok(Some(json!({
            "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": format!(
                "smalltalk: the mailbox `{name}` is already open in another running session ({}). \
                 This session will not receive its mail. Start it with SMALLTALK_NAME=<other name> to give it its own.",
                held.session_id
            )}
        })));
    }
    register(app, env, p, name, now)?;
    app.store.ensure_inbox(name)?;
    let msgs: Vec<Message> = delivery::pending(app, name)?
        .into_iter()
        .map(|x| x.message)
        .collect();
    let mut text = format!(
        "smalltalk: this session receives mail as `{name}`. Send with `smalltalk send <to> \"<text>\"`, \
         list unread with `smalltalk read`, reply with `smalltalk reply <id> \"<text>\"`, \
         mark handled with `smalltalk ack <id>`."
    );
    if !msgs.is_empty() {
        text.push_str(&delivery::format_bundle(
            &format!(
                "\n\nYou have {} unread message{}:",
                msgs.len(),
                plural(msgs.len())
            ),
            &msgs,
        ));
        record(app, name, p, Via::SessionStart, &msgs, now)?;
    }
    Ok(Some(json!({
        "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}
    })))
}

fn stop(
    app: &App,
    env: &Env,
    p: &Payload,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Option<Value>> {
    ensure_registered(app, env, p, name, now);
    delivery::confirm(app, name, now)?;
    if p.stop_hook_active {
        // Claude is already continuing because of a Stop hook; blocking
        // again risks a loop. Anything pending waits for the next stop.
        return Ok(None);
    }
    let grace = app.config.delivery.grace_secs as i64;
    let msgs: Vec<Message> = delivery::pending(app, name)?
        .into_iter()
        .filter(|x| {
            // A fresh socket delivery may still be queued in the session.
            let fresh_socket = x
                .state
                .as_ref()
                .and_then(|s| s.last_attempt())
                .is_some_and(|a| a.via == Via::Socket)
                && age_secs(x, now).is_some_and(|age| age < grace);
            !fresh_socket
        })
        .map(|x| x.message)
        .collect();
    let owed = delivery::owed_replies(app, name)?;
    if msgs.is_empty() && owed.is_empty() {
        return Ok(None);
    }
    let mut reason = String::new();
    if !msgs.is_empty() {
        reason.push_str(&delivery::format_bundle(
            &format!(
                "You have {} new smalltalk message{}. Handle them before stopping:",
                msgs.len(),
                plural(msgs.len())
            ),
            &msgs,
        ));
        record(app, name, p, Via::Stop, &msgs, now)?;
    }
    for (m, _) in &owed {
        let n = delivery::bump_reminder(app, name, &m.id)?;
        if !reason.is_empty() {
            reason.push_str("\n\n");
        }
        let preview: String = m.body.chars().take(120).collect();
        reason.push_str(&format!(
            "[smalltalk] You owe {} a reply to message {} (\"{}\"). Reply with: smalltalk reply {} \"<your reply>\" (reminder {} of {})",
            m.from, m.id, preview, m.id, n, app.config.delivery.max_reply_reminders
        ));
    }
    Ok(Some(json!({"decision": "block", "reason": reason})))
}

fn post_tool_use(
    app: &App,
    env: &Env,
    p: &Payload,
    name: &str,
    now: DateTime<Utc>,
) -> Result<Option<Value>> {
    ensure_registered(app, env, p, name, now);
    delivery::confirm(app, name, now)?;
    let grace = app.config.delivery.grace_secs as i64;
    let msgs: Vec<Message> = delivery::pending(app, name)?
        .into_iter()
        .filter(|x| age_secs(x, now).is_none_or(|age| age >= grace))
        .map(|x| x.message)
        .collect();
    if msgs.is_empty() {
        return Ok(None);
    }
    let text = delivery::format_bundle(
        &format!(
            "You have {} new smalltalk message{} (deal with {} before you stop):",
            msgs.len(),
            plural(msgs.len()),
            if msgs.len() == 1 { "it" } else { "them" }
        ),
        &msgs,
    );
    record(app, name, p, Via::PostToolUse, &msgs, now)?;
    Ok(Some(json!({
        "hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}
    })))
}

/// Append a line to `<home>/hook.log` (best effort).
pub fn log(app_home: &crate::paths::Home, line: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(app_home.root());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(app_home.hook_log())
    {
        let _ = writeln!(f, "{} {}", Utc::now().to_rfc3339(), line);
    }
}
