//! Two real `fabric daemon`s on this machine for end-to-end tests: each
//! [`Machine`] has its own short /tmp fabric home and its own SMALLTALK_HOME,
//! on hermetic networking (a loopback iroh relay and pkarr discovery relay
//! run by `fabric-test-network`, one of fabric's test programs). Nothing
//! reaches the internet.
//!
//! Finding fabric ([`bins`]): `FABRIC_BIN` (with `fabric-test-network` next
//! to it, or at `FABRIC_TEST_NETWORK_BIN`); otherwise a fabric checkout at
//! `FABRIC_SRC` (default `~/Developer/github.com/myobie/fabric--plugins`) is
//! built. With neither, the test fails: `SMALLTALK_SKIP_FABRIC_E2E=1` skips
//! it on purpose.

use super::TestHome;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(30);

pub fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(
            Instant::now() < deadline,
            "timed out after {WAIT:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub struct Bins {
    pub fabric: PathBuf,
    pub network: PathBuf,
}

/// Find or build fabric and its network helper. `None` only when skipping
/// was asked for.
pub fn bins() -> Option<Bins> {
    let skip = std::env::var("SMALLTALK_SKIP_FABRIC_E2E").is_ok_and(|v| v == "1");
    if let Some(fabric) = std::env::var_os("FABRIC_BIN").map(PathBuf::from) {
        let network = std::env::var_os("FABRIC_TEST_NETWORK_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|| fabric.with_file_name("fabric-test-network"));
        assert!(
            fabric.exists(),
            "FABRIC_BIN {} does not exist",
            fabric.display()
        );
        assert!(
            network.exists(),
            "{} does not exist: install fabric's test programs (cargo install --git https://github.com/myobie/fabric fabric-testbins) or set FABRIC_TEST_NETWORK_BIN",
            network.display()
        );
        return Some(Bins { fabric, network });
    }
    let src = std::env::var_os("FABRIC_SRC")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| Path::new(&h).join("Developer/github.com/myobie/fabric--plugins"))
        })
        .filter(|p| p.join("Cargo.toml").exists());
    let Some(src) = src else {
        if skip {
            eprintln!("skipped: SMALLTALK_SKIP_FABRIC_E2E=1 and no fabric found");
            return None;
        }
        panic!(
            "no fabric to test against: set FABRIC_BIN (and FABRIC_TEST_NETWORK_BIN), or FABRIC_SRC to a fabric checkout; \
             SMALLTALK_SKIP_FABRIC_E2E=1 skips this test"
        );
    };
    let target = src.join("target");
    let log = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fabric-build.log");
    let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args([
            "build",
            "-p",
            "fabric",
            "-p",
            "fabric-testbins",
            "--target-dir",
        ])
        .arg(&target)
        .current_dir(&src)
        .stdout(std::fs::File::create(&log).unwrap())
        .stderr(std::fs::File::options().append(true).open(&log).unwrap())
        .status()
        .expect("cargo runs");
    assert!(
        status.success(),
        "building fabric in {} failed; see {}",
        src.display(),
        log.display()
    );
    Some(Bins {
        fabric: target.join("debug/fabric"),
        network: target.join("debug/fabric-test-network"),
    })
}

/// The loopback relay and discovery, alive while `child`'s stdin is open.
pub struct Network {
    child: Child,
    pub toml: String,
    discovery: String,
}

impl Network {
    pub fn start(bin: &Path, dir: &Path) -> Network {
        let mut child = Command::new(bin)
            .arg("--dir")
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("fabric-test-network runs");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let v: Value = serde_json::from_str(&line).expect("fabric-test-network prints JSON");
        Network {
            child,
            toml: v["network"].as_str().unwrap().to_string(),
            discovery: v["discovery"].as_str().unwrap().to_string(),
        }
    }

    /// Has node `id` published its address?
    pub fn published(&self, id: &str) -> bool {
        let rest = self.discovery.trim_start_matches("http://");
        let (hostport, path) = rest.split_once('/').unwrap();
        let Ok(mut s) = std::net::TcpStream::connect(hostport) else {
            return false;
        };
        let _ = write!(
            s,
            "GET /{path}/published/{id} HTTP/1.0\r\nHost: {hostport}\r\n\r\n"
        );
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp.starts_with("HTTP/1.0 200") || resp.starts_with("HTTP/1.1 200")
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One machine: a fabric daemon and a smalltalk home.
pub struct Machine {
    pub label: &'static str,
    pub fabric: PathBuf,
    pub home: PathBuf,
    pub id: String,
    pub st: TestHome,
    daemon: Option<Child>,
}

impl Machine {
    pub fn new(label: &'static str, fabric: &Path, home: PathBuf, network: &str) -> Machine {
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("config.toml"), network).unwrap();
        let mut m = Machine {
            label,
            fabric: fabric.to_path_buf(),
            home,
            id: String::new(),
            st: TestHome::new(),
            daemon: None,
        };
        m.id = m.fabric_ok(&["id"]).trim().to_string();
        m
    }

    pub fn fabric_cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.fabric);
        c.arg("--home")
            .arg(&self.home)
            .args(args)
            .env("FABRIC_HOME", &self.home)
            .env_remove("FABRIC_LOG");
        c
    }

    pub fn fabric_ok(&self, args: &[&str]) -> String {
        let out = self.fabric_cmd(args).stdin(Stdio::null()).output().unwrap();
        assert!(
            out.status.success(),
            "fabric {args:?} on {} failed: {}{}",
            self.label,
            String::from_utf8_lossy(&out.stderr),
            self.log_tail()
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn start(&mut self, net: &Network) {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.home.join("daemon.out"))
            .unwrap();
        let mut c = self.fabric_cmd(&["daemon"]);
        c.stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        self.daemon = Some(c.spawn().expect("fabric daemon starts"));
        let label = self.label;
        wait_until(&format!("{label}'s daemon to answer"), || {
            self.fabric_cmd(&["addr"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        });
        wait_until(&format!("{label} to publish its address"), || {
            net.published(&self.id)
        });
    }

    pub fn stop(&mut self) {
        let _ = self
            .fabric_cmd(&["down"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut child) = self.daemon.take() {
            let deadline = Instant::now() + WAIT;
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    kill_group(&mut child);
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    pub fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.home.join("daemon.out")).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        format!(
            "\n--- {}'s daemon output ---\n{}",
            self.label,
            lines[lines.len().saturating_sub(30)..].join("\n")
        )
    }

    pub fn smalltalk(&self, args: &[&str]) -> Output {
        self.st
            .cmd()
            .env("FABRIC_BIN", &self.fabric)
            .env("FABRIC_HOME", &self.home)
            .args(args)
            .output()
            .unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.smalltalk(args);
        assert!(
            out.status.success(),
            "smalltalk {args:?} on {} failed: {}{}",
            self.label,
            String::from_utf8_lossy(&out.stderr),
            self.log_tail()
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn fails(&self, args: &[&str]) -> String {
        let out = self.smalltalk(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "smalltalk {args:?} on {} should fail: {}",
            self.label,
            String::from_utf8_lossy(&out.stdout)
        );
        String::from_utf8(out.stderr).unwrap()
    }

    /// The rule on this machine for `peer`, replacing any earlier one.
    pub fn grant(&self, peer: &Machine, name: &str, allow: &str) {
        self.fabric_ok(&[
            "trust",
            "add",
            &format!("node:{}", peer.id),
            "--label",
            name,
            "--allow",
            allow,
        ]);
        self.fabric_ok(&["reload-peers"]);
    }
}

fn kill_group(child: &mut Child) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.take() {
            kill_group(&mut child);
        }
    }
}
