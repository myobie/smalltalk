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
    about = "A durable mailbox for agents and people, on this machine and over fabric"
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
    /// Mail to other machines over fabric: serve, parts, install.
    #[command(subcommand)]
    Fabric(FabricCmd),
    /// List mail to other machines that is waiting for its peer, or retry it.
    Outbox {
        #[command(subcommand)]
        cmd: Option<OutboxCmd>,
        #[arg(long)]
        json: bool,
    },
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
pub enum FabricCmd {
    /// The plugin side: read one message frame from stdin, store it, answer
    /// on stdout. Started by the fabric daemon per stream.
    Serve,
    /// The plugin's parts: this machine's mailbox names.
    Parts {
        #[arg(long)]
        json: bool,
    },
    /// Expose smalltalk on fabric (`fabric expose smalltalk --exec --plugin
    /// smalltalk -- fabric-smalltalk serve --home HOME`) and show how to
    /// grant it.
    Install {
        /// Print the config.toml entry and the commands instead of running.
        #[arg(long)]
        print: bool,
        /// Remove the exposure instead (`fabric unexpose smalltalk`).
        #[arg(long)]
        uninstall: bool,
        /// The plugin program (default: fabric-smalltalk next to smalltalk).
        #[arg(long)]
        program: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum OutboxCmd {
    /// List queued messages (the default).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Try to deliver every queued message now.
    Retry {
        #[arg(long)]
        json: bool,
        /// Quiet, and skip if another retry is running (used by the
        /// automatic retry).
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Give up on a queued message.
    Drop { id: String },
    /// Dead letters: mail that expired (`[fabric] outbox_max_age`) or was
    /// refused on retry. Lists them by default.
    Dead {
        #[command(subcommand)]
        cmd: Option<DeadCmd>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum DeadCmd {
    /// List dead letters (the default).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Put dead letters back in the outbox with a fresh clock and try them now.
    Retry {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Delete dead letters for good.
    Drop {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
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
    if matches!(cli.command, Command::Fabric(FabricCmd::Serve)) {
        return fabric_serve(home, &env);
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
        let app = App::open(home2)?.with_env(&env);
        let out = hooks::handle(&app, &env, ev, &payload, chrono::Utc::now());
        if ev != hooks::Event::SessionEnd {
            crate::outbox::kick(&app);
        }
        out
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

/// Open the app with this process's environment, and give the outbox a
/// chance to retry in the background.
fn open(home: Home, env: &Env) -> Result<App> {
    let app = App::open(home)?.with_env(env);
    crate::outbox::kick(&app);
    Ok(app)
}

/// Print a send's id, and say so on stderr when it was queued.
fn print_send(out: &crate::app::SendOutcome, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(out)?);
    } else {
        println!("{}", out.id);
    }
    if let Some(note) = &out.note {
        eprintln!("smalltalk: {note}");
    }
    Ok(())
}

fn process_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

/// `smalltalk fabric serve` / `fabric-smalltalk serve`: one stream.
fn fabric_serve(home: Home, env: &Env) -> ExitCode {
    let result = (|| -> Result<()> {
        let peer = crate::fabric::Peer::from_vars(process_var)?;
        let app = App::open(home)?.with_env(env);
        crate::fabric::serve(
            &app,
            &peer,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        )
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("smalltalk: {e:#}");
            ExitCode::from(1)
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "fabric-smalltalk",
    version,
    about = "smalltalk's fabric plugin: delivers mail from other machines (docs/fabric.md)"
)]
struct PluginCli {
    #[command(subcommand)]
    command: PluginCmd,
}

#[derive(Subcommand, Debug)]
enum PluginCmd {
    /// Serve one stream (the fabric daemon runs this per stream).
    Serve {
        /// smalltalk home (default: SMALLTALK_HOME, else ~/.smalltalk).
        #[arg(long)]
        home: Option<PathBuf>,
    },
    /// List the parts a grant can name: this machine's mailboxes.
    Parts {
        #[arg(long)]
        json: bool,
        /// The exposure's serve arguments (fabric passes them after `--`).
        #[arg(last = true)]
        serve_args: Vec<String>,
    },
}

/// Entry point of the `fabric-smalltalk` binary.
pub fn fabric_plugin_main() -> ExitCode {
    let cli = PluginCli::parse();
    let env = Env::from_process();
    let resolve = |explicit: Option<PathBuf>| match explicit {
        Some(h) => Ok(Home::new(h)),
        None => Home::from_env_vars(process_var("SMALLTALK_HOME"), process_var("HOME")),
    };
    match cli.command {
        PluginCmd::Serve { home } => match resolve(home) {
            Ok(h) => fabric_serve(h, &env),
            Err(e) => {
                eprintln!("smalltalk: {e:#}");
                ExitCode::from(1)
            }
        },
        PluginCmd::Parts { json, serve_args } => {
            let home = serve_args
                .iter()
                .position(|a| a == "--home")
                .and_then(|i| serve_args.get(i + 1))
                .map(PathBuf::from);
            let r = resolve(home)
                .and_then(App::open)
                .and_then(|app| crate::fabric::print_parts(&app, json));
            match r {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("smalltalk: {e:#}");
                    ExitCode::from(1)
                }
            }
        }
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
            let app = open(home.clone(), &env)?;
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
            let app = open(home, &env)?;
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
            print_send(&out, json)?;
        }
        Command::Read { name, all, json } => {
            let app = open(home, &env)?;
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
            let app = open(home, &env)?;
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
            let app = open(home, &env)?;
            let from = app.resolve_name(&env, from.as_deref())?;
            let out = app.reply(&from, &id, read_body(body)?, key, expects_reply)?;
            print_send(&out, json)?;
        }
        Command::Wait(args) => return wait_cmd(home, env, args),
        Command::Status { json } => status_cmd(home, &env, json)?,
        Command::Mcp {
            stdio: _,
            listen,
            profile,
            name,
        } => {
            let app = open(home, &env)?;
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
        Command::Fabric(cmd) => fabric_cmd(home, &env, cmd)?,
        Command::Outbox { cmd, json } => outbox_cmd(home, &env, cmd, json)?,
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

fn fabric_cmd(home: Home, env: &Env, cmd: FabricCmd) -> Result<()> {
    use crate::fabric;
    match cmd {
        FabricCmd::Serve => unreachable!("handled in main"),
        FabricCmd::Parts { json } => fabric::print_parts(&App::open(home)?, json)?,
        FabricCmd::Install {
            print,
            uninstall,
            program,
        } => {
            let app = App::open(home)?.with_env(env);
            let fabric_bin = app.fabric_bin.clone();
            if uninstall {
                let args = ["unexpose", fabric::SERVICE];
                if print {
                    println!("{} {}", fabric_bin.display(), args.join(" "));
                    return Ok(());
                }
                run_fabric(&fabric_bin, &args.map(String::from))?;
                return Ok(());
            }
            let program = match program {
                Some(p) => std::path::absolute(p)?,
                None => fabric::default_program(env.exe.as_deref())?,
            };
            crate::fsutil::ensure_dir(app.home.root())?;
            let home_dir = std::fs::canonicalize(app.home.root())?;
            let argv = fabric::exposure_argv(&program, &home_dir);
            let args = fabric::install_args(&argv);
            if print {
                println!("# command:\n{} {}\n", fabric_bin.display(), args.join(" "));
                println!(
                    "# or in fabric's config.toml (applies at the next daemon start):\n{}",
                    fabric::exposure_toml(&argv)
                );
            } else {
                run_fabric(&fabric_bin, &args)?;
                println!("exposed {} on fabric: {}", fabric::SERVICE, argv.join(" "));
                println!();
            }
            print!("{}", fabric::trust_hint());
        }
    }
    Ok(())
}

fn run_fabric(bin: &std::path::Path, args: &[String]) -> Result<()> {
    let status = std::process::Command::new(bin)
        .args(args)
        .status()
        .with_context(|| {
            format!(
                "cannot run {} (set FABRIC_BIN or put fabric on PATH)",
                bin.display()
            )
        })?;
    if !status.success() {
        bail!("{} {} failed with {status}", bin.display(), args.join(" "));
    }
    Ok(())
}

fn print_retried(
    results: &[(crate::outbox::Entry, crate::outbox::Retried)],
    json: bool,
) -> Result<()> {
    use crate::outbox::Retried;
    if json {
        let v: Vec<_> = results
            .iter()
            .map(|(e, r)| {
                let mut v = serde_json::to_value(r).expect("serializes");
                v["id"] = e.message.id.clone().into();
                v["to"] = e.message.to.clone().into();
                v
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else if results.is_empty() {
        eprintln!("nothing to retry");
    } else {
        for (e, r) in results {
            let (what, why) = match r {
                Retried::Delivered => ("delivered", String::new()),
                Retried::StillQueued { reason } => ("still queued", format!(": {reason}")),
                Retried::Refused { reason } => {
                    ("refused, now a dead letter", format!(": {reason}"))
                }
                Retried::Expired { reason } => {
                    ("expired, now a dead letter", format!(": {reason}"))
                }
            };
            println!("{}  to {}  {what}{why}", e.message.id, e.message.to);
        }
    }
    Ok(())
}

fn outbox_cmd(home: Home, env: &Env, cmd: Option<OutboxCmd>, json: bool) -> Result<()> {
    use crate::outbox;
    let app = App::open(home)?.with_env(env);
    match cmd.unwrap_or(OutboxCmd::List { json }) {
        OutboxCmd::List { json: j } => {
            let entries = outbox::list(&app.home)?;
            if json || j {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                eprintln!("the outbox is empty");
            } else {
                for e in &entries {
                    println!(
                        "{}  to {}  queued {}  {} attempt{}  {}",
                        e.message.id,
                        e.message.to,
                        e.queued_at.to_rfc3339(),
                        e.attempts,
                        if e.attempts == 1 { "" } else { "s" },
                        e.last_error.as_deref().unwrap_or("")
                    );
                }
            }
        }
        OutboxCmd::Retry {
            json: j,
            background,
        } => {
            if background {
                if let Err(e) = outbox::retry(&app, false) {
                    hooks::log(&app.home, &format!("outbox retry: {e:#}"));
                }
                return Ok(());
            }
            let results = outbox::retry(&app, true)?.unwrap_or_default();
            print_retried(&results, json || j)?;
        }
        OutboxCmd::Drop { id } => {
            if !outbox::drop_entry(&app.home, &id)? {
                bail!("{id} is not in the outbox");
            }
        }
        OutboxCmd::Dead { cmd, json: dj } => match cmd.unwrap_or(DeadCmd::List { json: dj }) {
            DeadCmd::List { json: j } => {
                let entries = outbox::dead(&app.home)?;
                if json || dj || j {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                } else if entries.is_empty() {
                    eprintln!("no dead letters");
                } else {
                    for d in &entries {
                        println!(
                            "{}  to {}  {:?} {}  {}",
                            d.entry.message.id,
                            d.entry.message.to,
                            d.kind,
                            d.dead_at.to_rfc3339(),
                            d.reason
                        );
                    }
                }
            }
            DeadCmd::Retry {
                id,
                all: _,
                json: j,
            } => {
                let ids: Vec<String> = id.into_iter().collect();
                let results = outbox::retry_dead(&app, &ids)?;
                print_retried(&results, json || dj || j)?;
            }
            DeadCmd::Drop {
                id,
                all: _,
                json: j,
            } => {
                let ids: Vec<String> = match id {
                    Some(id) => {
                        if !outbox::drop_dead(&app.home, &id)? {
                            bail!("{id} is not in the dead letters");
                        }
                        vec![id]
                    }
                    None => {
                        let mut v = vec![];
                        for d in outbox::dead(&app.home)? {
                            outbox::drop_dead(&app.home, &d.entry.message.id)?;
                            v.push(d.entry.message.id);
                        }
                        v
                    }
                };
                if json || dj || j {
                    println!("{}", serde_json::json!({ "dropped": ids }));
                }
            }
        },
    }
    Ok(())
}

fn wait_cmd(home: Home, env: Env, args: WaitArgs) -> Result<ExitCode> {
    let app = open(home, &env)?;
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

fn status_cmd(home: Home, env: &Env, json: bool) -> Result<()> {
    let app = open(home, env)?;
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
    }
    if !json {
        let queued = crate::outbox::list(&app.home)?.len();
        let dead = crate::outbox::dead(&app.home)?.len();
        if queued > 0 || dead > 0 {
            println!(
                "outbox: {queued} queued, {dead} dead (smalltalk outbox, smalltalk outbox dead)"
            );
        }
    }
    if !json {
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
