//! Helpers for integration tests: a temp smalltalk home and a way to run
//! the built binary against it with a clean environment.

#![allow(dead_code)]

pub mod fabric;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct TestHome {
    pub dir: tempfile::TempDir,
}

impl TestHome {
    pub fn new() -> TestHome {
        TestHome {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path().join("st")
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    /// A command with no inherited smalltalk/Claude env and HOME pointed at
    /// the temp dir (so nothing touches the real home directory).
    pub fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_smalltalk"));
        for (k, _) in std::env::vars() {
            if k.starts_with("SMALLTALK_") || k.starts_with("CLAUDE_CODE_") {
                c.env_remove(k);
            }
        }
        c.env("SMALLTALK_HOME", self.root());
        c.env("HOME", self.dir.path());
        c.current_dir(self.dir.path());
        c
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "smalltalk {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn ok_stdin(&self, args: &[&str], stdin: &str) -> String {
        let out = self.run_stdin(self.cmd(), args, stdin);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn run_stdin(&self, mut c: Command, args: &[&str], stdin: &str) -> Output {
        let mut child = c
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    pub fn write_config(&self, text: &str) {
        std::fs::create_dir_all(self.root()).unwrap();
        std::fs::write(self.path("config.toml"), text).unwrap();
    }
}

pub fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A fake Claude inbox socket server. Records every connection's frames and
/// checks the auth frame comes first with the right token.
pub struct FakeInbox {
    pub dir: tempfile::TempDir,
    pub path: PathBuf,
    pub token: String,
    pub connections: std::sync::Arc<std::sync::Mutex<Vec<Connection>>>,
}

#[derive(Debug, Clone)]
pub struct Connection {
    pub frames: Vec<serde_json::Value>,
    pub authed: bool,
}

impl FakeInbox {
    pub fn start(token: &str) -> FakeInbox {
        use std::io::BufRead;
        // unix socket paths are short-limited; keep them under /tmp
        let dir = tempfile::Builder::new()
            .prefix("st")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("inbox.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let connections = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let conns = connections.clone();
        let tok = token.to_string();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let frames: Vec<serde_json::Value> = std::io::BufReader::new(stream)
                    .lines()
                    .map_while(Result::ok)
                    .filter_map(|l| serde_json::from_str(&l).ok())
                    .collect();
                let authed = frames
                    .first()
                    .is_some_and(|f| f["type"] == "auth" && f["token"] == tok.as_str());
                conns.lock().unwrap().push(Connection { frames, authed });
            }
        });
        FakeInbox {
            dir,
            path,
            token: token.to_string(),
            connections,
        }
    }

    pub fn wait_for(&self, n: usize) -> Vec<Connection> {
        let start = std::time::Instant::now();
        loop {
            let c = self.connections.lock().unwrap().clone();
            if c.len() >= n || start.elapsed() > std::time::Duration::from_secs(5) {
                return c;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// Drives `smalltalk hook <event>` the way Claude Code would.
pub struct FakeSession<'a> {
    pub home: &'a TestHome,
    pub session_id: String,
    pub transcript: PathBuf,
    pub cwd: PathBuf,
    pub socket: Option<PathBuf>,
    pub token: Option<String>,
    pub name_env: Option<String>,
}

impl<'a> FakeSession<'a> {
    pub fn new(home: &'a TestHome, session_id: &str) -> FakeSession<'a> {
        let cwd = home.dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let transcript = home.dir.path().join(format!("projects/{session_id}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"type\":\"summary\"}\n").unwrap();
        FakeSession {
            home,
            session_id: session_id.into(),
            transcript,
            cwd,
            socket: None,
            token: None,
            name_env: None,
        }
    }

    pub fn payload(&self, fixture: &str) -> String {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture);
        std::fs::read_to_string(p)
            .unwrap()
            .replace("__SESSION__", &self.session_id)
            .replace("__TRANSCRIPT__", self.transcript.to_str().unwrap())
            .replace("__CWD__", self.cwd.to_str().unwrap())
    }

    /// Run a hook; returns (exit code, parsed stdout if any).
    pub fn hook(&self, event: &str, fixture: &str) -> Option<serde_json::Value> {
        let mut c = self.home.cmd();
        c.current_dir(&self.cwd);
        c.env("CLAUDE_CODE_SESSION_ID", &self.session_id);
        if let Some(s) = &self.socket {
            c.env("CLAUDE_CODE_MESSAGING_SOCKET", s);
        }
        if let Some(t) = &self.token {
            c.env("CLAUDE_CODE_MESSAGING_TOKEN", t);
        }
        if let Some(n) = &self.name_env {
            c.env("SMALLTALK_NAME", n);
        }
        let out = self
            .home
            .run_stdin(c, &["hook", event], &self.payload(fixture));
        assert_eq!(out.status.code(), Some(0), "hooks must exit 0");
        let s = String::from_utf8(out.stdout).unwrap();
        if s.trim().is_empty() {
            None
        } else {
            Some(serde_json::from_str(&s).unwrap())
        }
    }

    /// Append a line to the transcript as Claude would.
    pub fn append(&self, line: &str) {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.transcript)
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }
}
