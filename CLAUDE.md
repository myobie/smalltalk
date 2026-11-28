# smalltalk

Machine-local durable mailbox (maildir) for agent sessions and people. Rust: the `smalltalk` binary plus `fabric-smalltalk`, its fabric plugin.

## Commands

- Build: `cargo build`
- Test: `cargo test`
- Lint (must pass): `cargo clippy --all-targets -- -D warnings`
- Format: `cargo fmt`
- Fabric end-to-end: `cargo test --test fabric_e2e` (needs `FABRIC_BIN` or a fabric checkout at `FABRIC_SRC`/`~/Developer/github.com/myobie/fabric--plugins`; `SMALLTALK_SKIP_FABRIC_E2E=1` skips)
- Real Claude end-to-end (manual only, needs auth): `SMALLTALK_E2E_CWD=$HOME/Developer/github.com/myobie cargo test --test real_claude -- --ignored --nocapture --test-threads=1`

## Layout

- `src/store.rs` maildir + idempotency keys; `src/wait.rs` blocking wait (notify + poll)
- `src/config.rs` config.toml (serde for reads, toml_edit for comment-preserving writes)
- `src/claude/inbox.rs` the undocumented Claude inbox socket protocol (keep it isolated here)
- `src/claude/transcript.rs`, `src/claude/settings.rs` transcript scanning, settings.json merge
- `src/delivery.rs` delivery state + confirmation; `src/hooks.rs` hook handlers
- `src/mcp.rs` rmcp server (stdio + loopback stateless HTTP)
- `src/cli.rs` clap CLI (also the `fabric-smalltalk` plugin binary's entry); `src/app.rs` shared operations
- `src/fabric.rs` mail between machines: wire frame, plugin side (`serve`, parts), `fabric connect` client; `src/outbox.rs` outbox, sent record, retries, dead letters
- `tests/` integration tests that spawn the binary with temp homes (`tests/common/mod.rs` has the fake inbox socket and fake session helpers; `tests/common/fabric.rs` runs two real fabric daemons on loopback)

## Rules

- No test may touch the real home dir, network, or a real Claude: use `SMALLTALK_HOME`/`HOME` temp dirs. The fabric e2e uses loopback only (`fabric-test-network`).
- Library code takes paths from `Home` and env from `Env`; don't read `std::env` outside `cli.rs`/`env.rs`.
- Hooks must always exit 0 quickly; log failures to `<home>/hook.log`.
- Every setup command must have a hand-writable file equivalent (config.toml, Claude settings JSON, or fabric's config.toml/peers.toml).
- State files are written atomically (`fsutil::atomic_write`); session registrations are 0600.
