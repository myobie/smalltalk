# Reference

## CLI

| Command | What it does |
| --- | --- |
| `smalltalk init [--me NAME]` | Create the home dir and `config.toml` (sets `me` if given). |
| `smalltalk config path\|show\|get KEY\|set KEY VALUE\|unset KEY` | Read or edit `config.toml`. Keys are dotted (`delivery.grace_secs`). Values parse as TOML (`10`, `true`, `["a"]`), otherwise as a string. Writes keep your comments. |
| `smalltalk names list\|add NAME [--description D] [--cwd DIR]...\|remove NAME` | Manage `[names.*]`. `--cwd` maps a working directory (and its subdirectories) to the name. |
| `smalltalk send TO BODY\|- [--from NAME] [--key K] [--expects-reply] [--thread T] [--json]` | Send. `TO` is a name here or `name@peer` on a fabric peer ([fabric.md](fabric.md)). Prints the id (`--json`: `{"id","to","duplicate","poked","queued"}`, plus `note` when queued). `-` reads the body from stdin. Repeating a send with the same `--key` to the same inbox is a no-op that returns the original id. |
| `smalltalk read [NAME] [--all] [--json]` | List unread messages (`--all` adds read ones). Does not mark anything read. |
| `smalltalk ack ID [--name NAME]` | Mark read: move from `new` to `cur`. Without `--name` the message is found by id. |
| `smalltalk reply ID BODY\|- [--from NAME] [--key K] [--expects-reply] [--json]` | Send to the original sender (over fabric for `name@peer`) with `in_reply_to` set and the thread carried over. |
| `smalltalk wait [NAME] [--from X] [--token T] [--reply-to ID] [--timeout SECS] [--new-only] [--ack] [--poll] [--json]` | Block until a matching unread message is in NAME's inbox. Exits 0 and prints it, or exits 2 on timeout. |
| `smalltalk status [--json]` | Registered Claude sessions and their undelivered mail; without `--json`, also how many messages are queued and dead in the outbox. |
| `smalltalk install-claude [--settings PATH] [--command CMD] [--print] [--uninstall]` | Merge hooks and `crossSessionInbound` into a Claude settings file (default `~/.claude/settings.json`). |
| `smalltalk fabric install [--print] [--uninstall] [--program PATH]` | Expose this machine's mailboxes on fabric (`fabric expose smalltalk --exec --plugin smalltalk -- fabric-smalltalk serve --home HOME`) and print how to grant a peer. `--print` prints the `[[exposes]]` entry instead. |
| `smalltalk fabric serve` / `smalltalk fabric parts [--json]` | The plugin side, also `fabric-smalltalk serve [--home DIR]` / `parts`. `serve` is run by the fabric daemon per stream. |
| `smalltalk outbox [list] [--json]` / `outbox retry [--json]` / `outbox drop ID` | Mail to `name@peer` waiting for its peer: list, retry now, give up. |
| `smalltalk outbox dead [list] [--json]` / `outbox dead retry ID\|--all [--json]` / `outbox dead drop ID\|--all [--json]` | Dead letters (expired after `outbox_max_age`, or refused on retry): list, put back with a fresh clock and try now, delete. |
| `smalltalk hook EVENT` | Claude Code hook entry point (`SessionStart`, `PostToolUse`, `Stop`, `SessionEnd`). |
| `smalltalk mcp [--stdio \| --listen 127.0.0.1:PORT] [--profile P] [--name N]` | MCP server. |

Exit codes: 0 success (including a send queued in the outbox), 1 error
(including a peer refusing a send), 2 `wait` timed out.

**Addresses.** A bare name is a mailbox on this machine. `name@peer` is a
mailbox on a fabric peer, named as this machine's fabric names it (or by node
id). Mail that arrives from another machine has `from` set to
`<sender>@<peer>`; local `--from` must be a plain name.

**Identity.** Commands that need "who am I" (`send`, `read`, `reply`, `wait`)
use, in order: the explicit flag or argument, `SMALLTALK_NAME`, the Claude
session this process runs inside (matched by `CLAUDE_CODE_SESSION_ID` to a
registration, so `smalltalk send` from Claude's Bash tool is signed with the
session's name), a `cwd` mapping, then `me` from config.

**wait filters.** `--from` matches the sender. `--reply-to ID` matches
`in_reply_to`. `--token T` matches a message whose `thread` or `key` equals T
or whose body contains T. Filters combine with AND. Unread messages that
already match return at once unless you pass `--new-only`. `wait` watches
`new/` with filesystem notifications and rescans on a timer in case an event
is missed. `--poll` uses polling only, and polling is also the fallback if a
watcher can't be created.

`wait` is built for agents: run it as a background command (for example,
Claude Code's Bash with `run_in_background`). The harness wakes the agent
when the command exits:

```sh
smalltalk wait --reply-to "$ID" --timeout 1800 --ack --json
```

## Files

Everything lives under `$SMALLTALK_HOME` (default `~/.smalltalk`):

```
config.toml                    settings (see below)
mail/<name>/tmp/               messages being written
mail/<name>/new/<id>.json      unread
mail/<name>/cur/<id>.json      read / acked
keys/<name>/<sha256(key)>      idempotency key claims (contain the message id)
sessions/<name>.json           Claude session registration (0600; dir 0700)
delivery/<name>/<id>.json      per-message delivery state
delivery/<name>/.lock          lock for delivery state updates
outbox/<id>.json               mail to name@peer waiting for its peer (message, attempts, last error)
outbox/.lock, outbox/.last_retry   retry lock and time of the last retry
dead/<id>.json                 dead letters: the outbox entry plus dead_at, kind (expired|refused), reason
sent/<id>.json                 mail delivered to other machines (matches replies)
hook.log                       hook and background outbox retry errors (hooks never fail Claude)
```

A message file is JSON:

```json
{
  "id": "019abc12-...-uuidv7",
  "from": "nathan",
  "to": "fabric-agent",
  "created_at": "2026-11-26T10:00:00Z",
  "body": "can you check the build?",
  "thread": "optional",
  "in_reply_to": "optional message id",
  "key": "optional idempotency key",
  "expects_reply": true
}
```

A send writes to `tmp/`, fsyncs, renames into `new/` (atomic), and fsyncs the
directory. Ids are UUIDv7, so they sort by time. An idempotency key is claimed
with an exclusive create of `keys/<name>/<sha256>` before the rename into
`new/`, so concurrent sends with one key produce one message. If a claim
points at a message that never landed (say, after a crash), the next send
takes the claim over.

## Config: every command has a file equivalent

The commands only edit `config.toml`. You can also provision the file by
hand:

```toml
me = "nathan"                      # smalltalk init --me nathan

[names.fabric-agent]               # smalltalk names add fabric-agent \
description = "fabric repo agent"  #   --description "fabric repo agent" \
cwd = ["/Users/nathan/src/fabric"] #   --cwd /Users/nathan/src/fabric

[delivery]                         # smalltalk config set delivery.<key> <value>
poke = true                        # poke live Claude sessions on send
socket_timeout_ms = 500
grace_secs = 10                    # how long a delivery can stay unconfirmed before it's redelivered
max_attempts = 5                   # stop automatic redelivery after this many attempts
max_reply_reminders = 2

[wait]
poll_interval_ms = 250

[claude]
default_name = "claude"            # for sessions with no SMALLTALK_NAME or cwd match; unset = don't register

[mcp]
name = "nathan"                    # identity for MCP calls that don't name one (default: me)
allow_tools = ["smalltalk_send", "smalltalk_read", "smalltalk_reply", "smalltalk_ack"]

[mcp.profiles.send-only]           # smalltalk mcp --listen 127.0.0.1:7777 --profile send-only
allow_tools = ["smalltalk_send"]

[fabric]                           # mail to name@peer (docs/fabric.md)
connect_wait_secs = 5              # wait this long for an away peer, then queue in the outbox
retry_secs = 30                    # automatic outbox retries at most this often
outbox_max_age = "3d"              # then a queued message becomes a dead letter (s, m, h, d)
```

`FABRIC_BIN` names the fabric binary (default: `fabric` on `PATH`).

Unknown keys are rejected, and `config set` refuses to write a file that
doesn't validate.

## Tests

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo test --test real_claude -- --ignored --nocapture   # drives a real `claude --bg`; needs auth, costs tokens
```

The tests never touch your real home directory: each uses a temp
`SMALLTALK_HOME` and `HOME`, a fake inbox socket and a fake transcript.
`tests/fabric_e2e.rs` runs two real fabric daemons on loopback; it needs
fabric (see [fabric.md](fabric.md#testing)) and fails without it unless
`SMALLTALK_SKIP_FABRIC_E2E=1`.
