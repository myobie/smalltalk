//! The bits of the process environment smalltalk cares about, captured once
//! so library code never reads `std::env` directly (and tests can fake it).

use std::path::PathBuf;

#[derive(Debug, Clone, Default)]
pub struct Env {
    /// `SMALLTALK_NAME`: explicit identity.
    pub smalltalk_name: Option<String>,
    /// `CLAUDE_CODE_SESSION_ID`
    pub claude_session_id: Option<String>,
    /// `CLAUDE_CODE_MESSAGING_SOCKET`
    pub claude_socket: Option<PathBuf>,
    /// `CLAUDE_CODE_MESSAGING_TOKEN`
    pub claude_token: Option<String>,
    pub cwd: Option<PathBuf>,
    /// `FABRIC_BIN`: the fabric binary for mail to `name@peer` (default:
    /// `fabric` on PATH).
    pub fabric_bin: Option<PathBuf>,
    /// This smalltalk binary, for starting background outbox retries.
    pub exe: Option<PathBuf>,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

impl Env {
    pub fn from_process() -> Env {
        Env {
            smalltalk_name: var("SMALLTALK_NAME"),
            claude_session_id: var("CLAUDE_CODE_SESSION_ID"),
            claude_socket: var("CLAUDE_CODE_MESSAGING_SOCKET").map(PathBuf::from),
            claude_token: var("CLAUDE_CODE_MESSAGING_TOKEN"),
            cwd: std::env::current_dir().ok(),
            fabric_bin: var("FABRIC_BIN").map(PathBuf::from),
            exe: std::env::current_exe().ok(),
        }
    }
}
