# smalltalk

A machine-local, durable mailbox for AI agent sessions (Claude Code and
others) and people. One inbox per name, stored as a plain maildir. A single
binary, `smalltalk`, gives you a CLI, Claude Code hooks, and an MCP server.

```sh
cargo install --path .
smalltalk init --me nathan
smalltalk send fabric-agent "can you check the build?" --expects-reply
smalltalk read                       # nathan's unread mail
smalltalk wait --reply-to <id> --timeout 600
```

## CLI

| Command | What it does |
| --- | --- |
| `smalltalk init [--me NAME]` | Create the home dir and `config.toml` (sets `me` if given). |
| `smalltalk config path\|show\|get KEY\|set KEY VALUE\|unset KEY` | Read or edit `config.toml`. Keys are dotted (`delivery.grace_secs`). Values parse as TOML (`10`, `true`, `["a"]`), otherwise as a string. Writes keep your comments. |
| `smalltalk names list\|add NAME [--description D] [--cwd DIR]...\|remove NAME` | Manage `[names.*]`. `--cwd` maps a working directory (and its subdirectories) to the name. |
| `smalltalk send TO BODY\|- [--from NAME] [--key K] [--expects-reply] [--thread T] [--json]` | Send. Prints the id (`--json`: `{"id","to","duplicate","poked"}`). `-` reads the body from stdin. Repeating a send with the same `--key` to the same inbox is a no-op that returns the original id. |
| `smalltalk read [NAME] [--all] [--json]` | List unread messages (`--all` adds read ones). Does not mark anything read. |
| `smalltalk ack ID [--name NAME]` | Mark read: move from `new` to `cur`. Without `--name` the message is found by id. |
| `smalltalk reply ID BODY\|- [--from NAME] [--key K] [--expects-reply] [--json]` | Send to the original sender with `in_reply_to` set and the thread carried over. |
| `smalltalk wait [NAME] [--from X] [--token T] [--reply-to ID] [--timeout SECS] [--new-only] [--ack] [--poll] [--json]` | Block until a matching unread message is in NAME's inbox. Exits 0 and prints it, or exits 2 on timeout. |
| `smalltalk status [--json]` | Registered Claude sessions and their undelivered mail. |
| `smalltalk install-claude [--settings PATH] [--command CMD] [--print] [--uninstall]` | Merge hooks and `crossSessionInbound` into a Claude settings file (default `~/.claude/settings.json`). |
| `smalltalk hook EVENT` | Claude Code hook entry point (`SessionStart`, `PostToolUse`, `Stop`, `SessionEnd`). |
| `smalltalk mcp [--stdio \| --listen 127.0.0.1:PORT] [--profile P] [--name N]` | MCP server. |

Exit codes: 0 success, 1 error, 2 `wait` timed out.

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
hook.log                       hook errors (hooks never fail Claude)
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
```

Unknown keys are rejected, and `config set` refuses to write a file that
doesn't validate.

## Claude Code integration

### Setup

```sh
smalltalk install-claude                       # ~/.claude/settings.json
smalltalk install-claude --settings .claude/settings.json --command /usr/local/bin/smalltalk
smalltalk install-claude --print               # just print the snippet
```

This merges in the following JSON without touching other settings or hooks.
It is idempotent, and `--uninstall` removes only smalltalk's hooks. To
provision the settings as a file, use this snippet:

```json
{
  "crossSessionInbound": "accept",
  "hooks": {
    "SessionStart": [{"hooks": [{"type": "command", "command": "smalltalk hook SessionStart", "timeout": 10}]}],
    "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "smalltalk hook PostToolUse", "timeout": 10}]}],
    "Stop": [{"hooks": [{"type": "command", "command": "smalltalk hook Stop", "timeout": 10}]}],
    "SessionEnd": [{"hooks": [{"type": "command", "command": "smalltalk hook SessionEnd", "timeout": 10}]}]
  }
}
```

Give each session a name with `SMALLTALK_NAME=fabric-agent claude`, a `cwd`
mapping (`smalltalk names add fabric-agent --cwd ~/src/fabric`), or
`[claude] default_name`. A session that matches none of these is left alone.

### Delivery model

Delivery is at-least-once. A message counts as **taken in** only once it
shows up in the session's transcript, not merely when it was sent.

1. **SessionStart** registers the session in `sessions/<name>.json` (mode
   0600). The registration records the session id, transcript path, inbox
   socket and token (`CLAUDE_CODE_MESSAGING_SOCKET`/`_TOKEN`), Claude's pid,
   cwd, and a timestamp. The token can inject prompts into the session, so it
   never leaves the machine. The hook then hands over any unread mail as
   `additionalContext`, along with a note naming the session's smalltalk name.
2. **send** stores the message. If the recipient has a live registration, it
   also pokes the session's inbox socket right away (best effort, with a 500
   ms timeout). An idle session starts a turn, and a busy one reads the
   message between tool calls. The text includes the real sender, the
   smalltalk id, and the exact `smalltalk reply <id>` / `smalltalk ack <id>`
   commands, because Claude labels the sender "unknown".
3. Each attempt (socket, SessionStart, Stop, PostToolUse) is recorded in
   `delivery/<name>/<id>.json` with the time, session, transcript path, and
   transcript length at that moment.
4. **Confirmation.** On every hook, unconfirmed attempts are checked against
   the transcript. A message is confirmed when its smalltalk id or the socket
   `msg_id` appears after the recorded offset. That covers a peer user event
   (`origin.msg_id`), a queued-command attachment, a Stop-hook
   blocking-error attachment, and a hook additional-context attachment. Acking
   a message also counts as confirmation.
5. **Stop.** First it confirms what it can. Unless `stop_hook_active` is set,
   it then prints `{"decision":"block","reason":...}` with every unconfirmed
   unread message, skipping socket deliveries younger than `grace_secs`, which
   may still be queued. It also reminds about **owed replies**: a message that
   was taken in, has `expects_reply`, and has no message from this name with
   `in_reply_to` set to it. Each message gets at most `max_reply_reminders`
   (2) reminders. When `stop_hook_active` is true, Stop never blocks, so it
   can't loop.
6. **PostToolUse** adds unconfirmed mail as `additionalContext` mid-turn.
   That covers mail that was never delivered and mail whose last attempt is
   older than `grace_secs`.
7. **SessionEnd** marks the registration stale, so sends stop poking it.

Automatic redelivery stops after `max_attempts`. `smalltalk status` shows
what is still pending. Hooks always exit 0 and print nothing on error. Errors
and panics go to `hook.log`.

### The inbox socket (undocumented; verified on Claude Code 2.1.332)

All of this is isolated in `src/claude/inbox.rs`. The client connects to
`$CLAUDE_CODE_MESSAGING_SOCKET` and writes NDJSON:

```
{"type":"auth","token":"<CLAUDE_CODE_MESSAGING_TOKEN>"}
{"msgV":1,"msg_id":"<uuid>","type":"user","message":{"role":"user","content":"<text>"},"priority":"next","session_id":"<session id>"}
```

Then it half-closes the write side. The session accepts only with
`"crossSessionInbound": "accept"`. Acceptance can't be seen on the socket,
which is why confirmation reads the transcript.

### Background sessions (`claude --bg`) and the session's name

A `claude --bg` session does **not** inherit the environment of the shell that
started it: the background supervisor spawns it. `SMALLTALK_NAME=x claude --bg`
therefore names nothing. Give the session its name (and `SMALLTALK_HOME`, and a
`PATH` that finds `smalltalk`) through the settings file's `env` block, which
Claude applies to the session's hooks and Bash commands:

```json
{
  "env": { "SMALLTALK_NAME": "fabric-agent" },
  "crossSessionInbound": "accept",
  "hooks": { "...": "as above" }
}
```

and start it with `claude --bg --settings that-file.json`. A `[names.x] cwd`
mapping in `config.toml` also works, for sessions started in a known folder.
This was verified against Claude Code 2.1.332 by `tests/real_claude.rs`.

## MCP server

```sh
smalltalk mcp                                  # stdio
smalltalk mcp --listen 127.0.0.1:7777          # stateless Streamable HTTP at POST /mcp
smalltalk mcp --listen 127.0.0.1:7778 --profile send-only
```

The server exposes four tools:

| Tool | Notes |
| --- | --- |
| `smalltalk_send` | Arguments: `to`, `body`, plus optional `from`, `key`, `thread`, `expects_reply`. |
| `smalltalk_read` | Arguments: optional `name`, `all`. Annotated `readOnlyHint: true`. |
| `smalltalk_reply` | Arguments: `id`, `body`, plus optional `from`, `key`, `expects_reply`. |
| `smalltalk_ack` | Arguments: `id`, plus optional `name`. |

Writes accept a `key` for idempotency. There is no blocking wait over MCP;
use `smalltalk wait` as a background command instead. HTTP refuses to bind
to non-loopback addresses and checks the `Host` header against loopback
names. `allow_tools`, globally or per profile, hides other tools and refuses
calls to them.

Example `.mcp.json` entry:

```json
{"mcpServers": {"smalltalk": {"command": "smalltalk", "args": ["mcp"], "env": {"SMALLTALK_NAME": "fabric-agent"}}}}
```

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo test --test real_claude -- --ignored --nocapture   # drives a real `claude --bg`; needs auth, costs tokens
```

The tests never touch your real home directory. Each one uses a temp
`SMALLTALK_HOME` and `HOME`, a fake inbox socket server under `/tmp`, and a
fake transcript file that it appends to.
