//! Command-line interface.

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::app::App;
use crate::claude::settings;
use crate::config::{self, Config, ConfigFile};
use crate::env::Env;
use crate::hooks;
use crate::message::Message;
use crate::paths::Home;
use crate::store::{Folder, NewMessage};
use crate::wait;

#[derive(Parser, Debug)]
#[command(
    name = "smalltalk",
    version,
    about = "A machine-local, durable mailbox for agents and people"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Create the smalltalk home and config.toml.
    Init {
        /// Default identity to write as `me`.
        #[arg(long)]
        me: Option<String>,
    },
    /// Read or edit config.toml.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Manage known names (`[names.*]` in config.toml).
    #[command(subcommand)]
    Names(NamesCmd),
    /// Send a message. BODY of `-` reads stdin.
    Send {
        to: String,
        body: String,
        #[arg(long)]
        from: Option<String>,
        /// Idempotency key: repeating a send with the same key to the same
        /// inbox is a no-op.
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        expects_reply: bool,
        #[arg(long)]
        thread: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// List unread messages.
    Read {
        name: Option<String>,
        /// Include read (acked) messages.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Mark a message read (move it from new to cur).
    Ack {
        id: String,
        /// Inbox to look in (default: wherever the id is).
        #[arg(long)]
        name: Option<String>,
    },
    /// Reply to a message: goes to its sender with in_reply_to set.
    Reply {
        id: String,
        body: String,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        expects_reply: bool,
        #[arg(long)]
        json: bool,
    },
    /// Block until a matching message arrives. Exit 0 with the message, 2 on
    /// timeout.
    Wait(WaitArgs),
    /// Run an MCP server (stdio by default, or Streamable HTTP on loopback).
    Mcp {
        #[arg(long, conflicts_with = "listen")]
        stdio: bool,
        /// Serve stateless Streamable HTTP at POST /mcp on this loopback
        /// address, e.g. 127.0.0.1:7777.
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        /// Use `[mcp.profiles.PROFILE]` from config (name, allow_tools).
        #[arg(long)]
        profile: Option<String>,
        /// Identity for calls that do not name one.
        #[arg(long)]
        name: Option<String>,
    },
    /// Show Claude session registrations and delivery state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Claude Code hook entry point (reads the hook payload on stdin).
    Hook { event: String },
    /// Merge smalltalk's hooks and crossSessionInbound into a Claude
    /// settings.json.
    InstallClaude {
        /// Settings file (default ~/.claude/settings.json).
        #[arg(long)]
        settings: Option<PathBuf>,
        /// How hooks invoke smalltalk.
        #[arg(long, default_value = "smalltalk")]
        command: String,
        /// Print the settings snippet instead of writing.
        #[arg(long)]
        print: bool,
        /// Remove smalltalk's hooks instead.
        #[arg(long)]
        uninstall: bool,
    },
}

#[derive(Args, Debug)]
pub struct WaitArgs {
    pub name: Option<String>,
    #[arg(long)]
    pub from: Option<String>,
    /// Match thread or key equal to TOKEN, or body containing it.
    #[arg(long)]
    pub token: Option<String>,
    /// Match replies to this message id.
    #[arg(long)]
    pub reply_to: Option<String>,
    /// Seconds to wait (default: forever).
    #[arg(long)]
    pub timeout: Option<f64>,
    /// Ignore messages already unread when the wait starts.
    #[arg(long)]
    pub new_only: bool,
    /// Ack the message before exiting.
    #[arg(long)]
    pub ack: bool,
    /// Poll instead of using filesystem notifications.
    #[arg(long)]
    pub poll: bool,
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Print the effective config (with defaults).
    Show,
    /// Print one value of the effective config.
    Get { key: String },
    /// Set a dotted key (value parsed as TOML, else string).
    Set { key: String, value: String },
    /// Remove a dotted key.
    Unset { key: String },
}

#[derive(Subcommand, Debug)]
pub enum NamesCmd {
    List,
    /// Add or update a name; creates its inbox.
    Add {
        name: String,
        #[arg(long)]
        description: Option<String>,
        /// Working directory that maps to this name (repeatable).
        #[arg(long)]
        cwd: Vec<String>,
    },
    Remove {
        name: String,
    },
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = Env::from_process();
    let home = match Home::from_env_vars(
        std::env::var("SMALLTALK_HOME").ok(),
        std::env::var("HOME").ok(),
    ) {
        Ok(h) => h,
        Err(e) => {
            if matches!(cli.command, Command::Hook { .. }) {
                return ExitCode::SUCCESS;
            }
            eprintln!("smalltalk: {e:#}");
            return ExitCode::from(1);
        }
    };
    if let Command::Hook { event } = &cli.command {
        run_hook(&home, &env, event);
        return ExitCode::SUCCESS;
    }
    match run(cli, home, env) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("smalltalk: {e:#}");
            ExitCode::from(1)
        }
    }
}

/// Hooks must never fail Claude: always exit 0, log problems.
fn run_hook(home: &Home, env: &Env, event: &str) {
    let mut input = String::new();
    let _ = std::io::stdin()
        .take(16 * 1024 * 1024)
        .read_to_string(&mut input);
    let home2 = home.clone();
    let env = env.clone();
    let event_s = event.to_string();
    let result = std::panic::catch_unwind(move || -> Result<Option<serde_json::Value>> {
        let Some(ev) = hooks::Event::parse(&event_s) else {
            bail!("unknown hook event {event_s:?}");
        };
        let payload = hooks::Payload::parse(&input)?;
        let app = App::open(home2)?;
        hooks::handle(&app, &env, ev, &payload, chrono::Utc::now())
    });
    match result {
        Ok(Ok(Some(out))) => {
            let mut stdout = std::io::stdout();
            let _ = writeln!(stdout, "{out}");
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => hooks::log(home, &format!("hook {event}: {e:#}")),
        Err(_) => hooks::log(home, &format!("hook {event}: panicked")),
    }
}

fn read_body(body: String) -> Result<String> {
    if body == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s)
    } else {
        Ok(body)
    }
}

fn print_message(m: &Message, folder: Option<Folder>) {
    let mut tags = vec![];
    if folder == Some(Folder::Cur) {
        tags.push("read".to_string());
    }
    if m.expects_reply {
        tags.push("expects reply".to_string());
    }
    if let Some(t) = &m.thread {
        tags.push(format!("thread {t}"));
    }
    if let Some(r) = &m.in_reply_to {
        tags.push(format!("reply to {r}"));
    }
    let tags = if tags.is_empty() {
        String::new()
    } else {
        format!("  [{}]", tags.join(", "))
    };
    println!(
        "{}  from {}  {}{}",
        m.id,
        m.from,
        m.created_at.to_rfc3339(),
        tags
    );
    for line in m.body.lines() {
        println!("    {line}");
    }
}

fn message_json(m: &Message, folder: Folder) -> serde_json::Value {
    let mut v = serde_json::to_value(m).expect("message serializes");
    v["status"] = serde_json::json!(match folder {
        Folder::New => "unread",
        Folder::Cur => "read",
    });
    v
}

fn run(cli: Cli, home: Home, env: Env) -> Result<ExitCode> {
    match cli.command {
        Command::Init { me } => {
            if let Some(m) = &me {
                crate::paths::validate_name(m)?;
            }
            let path = home.config_path();
            if path.exists() {
                if let Some(m) = &me {
                    let mut f = ConfigFile::open(&path)?;
                    f.set("me", m)?;
                    f.save()?;
                }
            } else {
                crate::fsutil::atomic_write(
                    &path,
                    config::template(me.as_deref()).as_bytes(),
                    None,
                )?;
            }
            let app = App::open(home.clone())?;
            crate::fsutil::ensure_dir(&home.mail_dir())?;
            crate::fsutil::ensure_private_dir(&home.sessions_dir())?;
            if let Some(m) = &app.config.me {
                app.store.ensure_inbox(m)?;
            }
            for n in app.config.names.keys() {
                app.store.ensure_inbox(n)?;
            }
            println!("{}", path.display());
        }
        Command::Config(cmd) => config_cmd(&home, cmd)?,
        Command::Names(cmd) => names_cmd(&home, cmd)?,
        Command::Send {
            to,
            body,
            from,
            key,
            expects_reply,
            thread,
            json,
        } => {
            let app = App::open(home)?;
            let from = app.resolve_name(&env, from.as_deref())?;
            let out = app.send(NewMessage {
                from,
                to,
                body: read_body(body)?,
                thread,
                in_reply_to: None,
                key,
                expects_reply,
            })?;
            if json {
                println!("{}", serde_json::to_string(&out)?);
            } else {
                println!("{}", out.id);
            }
        }
        Command::Read { name, all, json } => {
            let app = App::open(home)?;
            let name = app.resolve_name(&env, name.as_deref())?;
            let msgs = app.read(&name, all)?;
            if json {
                let v: Vec<_> = msgs.iter().map(|(m, f)| message_json(m, *f)).collect();
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else if msgs.is_empty() {
                eprintln!("no {}messages for {name}", if all { "" } else { "unread " });
            } else {
                for (m, f) in &msgs {
                    print_message(m, Some(*f));
                }
            }
        }
        Command::Ack { id, name } => {
            let app = App::open(home)?;
            let prefer = app.try_resolve_name(&env, None).ok().flatten();
            let (inbox, moved) = app.ack(&id, name.as_deref(), prefer.as_deref())?;
            if !moved {
                eprintln!("{id} was already read in {inbox}'s inbox");
            }
        }
        Command::Reply {
            id,
            body,
            from,
            key,
            expects_reply,
            json,
        } => {
            let app = App::open(home)?;
            let from = app.resolve_name(&env, from.as_deref())?;
            let out = app.reply(&from, &id, read_body(body)?, key, expects_reply)?;
            if json {
                println!("{}", serde_json::to_string(&out)?);
            } else {
                println!("{}", out.id);
            }
        }
        Command::Wait(args) => return wait_cmd(home, env, args),
        Command::Status { json } => status_cmd(home, json)?,
        Command::Mcp {
            stdio: _,
            listen,
            profile,
            name,
        } => {
            let app = App::open(home)?;
            let server = crate::mcp::Server::from_config(app, profile.as_deref(), name)?;
            if let Some(addr) = &listen {
                crate::mcp::check_loopback(addr)?;
            }
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                match listen {
                    Some(addr) => {
                        let listener = tokio::net::TcpListener::bind(addr).await?;
                        eprintln!(
                            "smalltalk mcp listening on http://{}/mcp",
                            listener.local_addr()?
                        );
                        crate::mcp::serve_http(server, listener).await
                    }
                    None => crate::mcp::serve_stdio(server).await,
                }
            })?;
        }
        Command::Hook { .. } => unreachable!("handled in main"),
        Command::InstallClaude {
            settings: path,
            command,
            print,
            uninstall,
        } => {
            if print {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&settings::snippet(&command))?
                );
                return Ok(ExitCode::SUCCESS);
            }
            let path = match path {
                Some(p) => p,
                None => PathBuf::from(std::env::var("HOME").context("HOME not set")?)
                    .join(".claude/settings.json"),
            };
            let changed = if uninstall {
                settings::uninstall(&path, &command)?
            } else {
                settings::install(&path, &command)?
            };
            println!(
                "{} {}",
                if changed { "updated" } else { "unchanged" },
                path.display()
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn wait_cmd(home: Home, env: Env, args: WaitArgs) -> Result<ExitCode> {
    let app = App::open(home)?;
    let name = app.resolve_name(&env, args.name.as_deref())?;
    let opts = wait::Options {
        filter: wait::Filter {
            from: args.from,
            token: args.token,
            reply_to: args.reply_to,
        },
        timeout: args.timeout.map(Duration::from_secs_f64),
        mode: if args.poll {
            wait::Mode::Poll
        } else {
            wait::Mode::Notify
        },
        poll_interval: Duration::from_millis(app.config.wait.poll_interval_ms.max(10)),
        new_only: args.new_only,
    };
    match wait::wait(&app.store, &name, &opts)? {
        Some(m) => {
            let mut folder = Folder::New;
            if args.ack {
                app.store.ack(&name, &m.id)?;
                folder = Folder::Cur;
            }
            if args.json {
                println!("{}", serde_json::to_string(&message_json(&m, folder))?);
            } else {
                print_message(&m, None);
            }
            Ok(ExitCode::SUCCESS)
        }
        None => {
            eprintln!("timed out waiting for mail for {name}");
            Ok(ExitCode::from(2))
        }
    }
}

fn status_cmd(home: Home, json: bool) -> Result<()> {
    let app = App::open(home)?;
    let regs = crate::session::all(&app.home)?;
    let mut out = vec![];
    for r in &regs {
        let pending = crate::delivery::pending(&app, &r.name)?;
        out.push(serde_json::json!({
            "name": r.name,
            "session_id": r.session_id,
            "live": r.is_live(),
            "stale": r.stale,
            "cwd": r.cwd,
            "registered_at": r.registered_at,
            "pending": pending.iter().map(|p| serde_json::json!({
                "id": p.message.id,
                "from": p.message.from,
                "attempts": p.state.as_ref().map(|s| s.attempts.len()).unwrap_or(0),
            })).collect::<Vec<_>>(),
        }));
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if out.is_empty() {
        eprintln!("no Claude sessions registered");
    } else {
        for (r, o) in regs.iter().zip(&out) {
            println!(
                "{}  session {}  {}  {} pending",
                r.name,
                r.session_id,
                if r.is_live() {
                    "live"
                } else if r.stale {
                    "ended"
                } else {
                    "unreachable"
                },
                o["pending"].as_array().map(|a| a.len()).unwrap_or(0)
            );
        }
    }
    Ok(())
}

fn config_cmd(home: &Home, cmd: ConfigCmd) -> Result<()> {
    let path = home.config_path();
    match cmd {
        ConfigCmd::Path => println!("{}", path.display()),
        ConfigCmd::Show => print!("{}", Config::load(&path)?.to_toml()?),
        ConfigCmd::Get { key } => {
            let cfg = Config::load(&path)?;
            let mut v = toml::Value::try_from(&cfg)?;
            for part in key.split('.') {
                v = v
                    .get(part)
                    .cloned()
                    .with_context(|| format!("{key} is not set"))?;
            }
            match v {
                toml::Value::String(s) => println!("{s}"),
                toml::Value::Table(t) => print!("{}", toml::to_string_pretty(&t)?),
                other => println!("{other}"),
            }
        }
        ConfigCmd::Set { key, value } => {
            let mut f = ConfigFile::open(&path)?;
            f.set(&key, &value)?;
            f.save()?;
        }
        ConfigCmd::Unset { key } => {
            let mut f = ConfigFile::open(&path)?;
            if f.unset(&key)? {
                f.save()?;
            }
        }
    }
    Ok(())
}

fn names_cmd(home: &Home, cmd: NamesCmd) -> Result<()> {
    let path = home.config_path();
    match cmd {
        NamesCmd::List => {
            let cfg = Config::load(&path)?;
            for (name, nc) in &cfg.names {
                let mut line = name.clone();
                if let Some(d) = &nc.description {
                    line.push_str(&format!("  {d}"));
                }
                if !nc.cwd.is_empty() {
                    line.push_str(&format!("  ({})", nc.cwd.join(", ")));
                }
                println!("{line}");
            }
        }
        NamesCmd::Add {
            name,
            description,
            cwd,
        } => {
            let cwd: Vec<String> = cwd
                .into_iter()
                .map(|c| {
                    std::fs::canonicalize(&c)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or(c)
                })
                .collect();
            let mut f = ConfigFile::open(&path)?;
            f.add_name(&name, description.as_deref(), &cwd)?;
            f.save()?;
            crate::store::Store::new(home.clone()).ensure_inbox(&name)?;
        }
        NamesCmd::Remove { name } => {
            let mut f = ConfigFile::open(&path)?;
            if f.remove_name(&name) {
                f.save()?;
            } else {
                bail!("{name} is not in config");
            }
        }
    }
    Ok(())
}
