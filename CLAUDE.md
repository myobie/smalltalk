# smalltalk

Machine-local durable mailbox (maildir) for agent sessions and people. Single Rust binary.

## Commands

- Build: `cargo build`
- Test: `cargo test`
- Lint (must pass): `cargo clippy --all-targets -- -D warnings`
- Format: `cargo fmt`
- Real Claude end-to-end (manual only, needs auth): `cargo test --test real_claude -- --ignored --nocapture`

## Layout

- `src/store.rs` maildir + idempotency keys; `src/wait.rs` blocking wait (notify + poll)
- `src/config.rs` config.toml (serde for reads, toml_edit for comment-preserving writes)
- `src/claude/inbox.rs` the undocumented Claude inbox socket protocol (keep it isolated here)
- `src/claude/transcript.rs`, `src/claude/settings.rs` transcript scanning, settings.json merge
- `src/delivery.rs` delivery state + confirmation; `src/hooks.rs` hook handlers
- `src/mcp.rs` rmcp server (stdio + loopback stateless HTTP)
- `src/cli.rs` clap CLI; `src/app.rs` shared operations
- `tests/` integration tests that spawn the binary with temp homes (`tests/common/mod.rs` has the fake inbox socket and fake session helpers)

## Rules

- No test may touch the real home dir, network, or a real Claude: use `SMALLTALK_HOME`/`HOME` temp dirs.
- Library code takes paths from `Home` and env from `Env`; don't read `std::env` outside `cli.rs`/`env.rs`.
- Hooks must always exit 0 quickly; log failures to `<home>/hook.log`.
- Every setup command must have a hand-writable file equivalent (config.toml or Claude settings JSON).
- State files are written atomically (`fsutil::atomic_write`); session registrations are 0600.
