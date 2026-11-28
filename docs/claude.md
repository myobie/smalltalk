# Claude Code integration

## Setup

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

A name is a mailbox. Only one running session can hold it at a time: a
second session that starts with the same name while the first is still
running is told so and gets no mail. Later sessions can reuse the name.

Give each session a name with `SMALLTALK_NAME=fabric-agent claude`, a `cwd`
mapping (`smalltalk names add fabric-agent --cwd ~/src/fabric`), or
`[claude] default_name`. A session that matches none of these is left alone.

## Delivery model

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
   blocking-error attachment, and a hook additional-context attachment. A
   confirmed message is acked (moved to `cur/`) automatically, and acking a
   message by hand also counts as confirmation.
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

Mail from another machine ([fabric.md](fabric.md)) is stored and poked by
the receiving machine's `fabric-smalltalk serve`, then follows exactly these
steps. Its sender reads `name@peer`, and the `smalltalk reply <id>` shown in
the text sends the reply back over fabric. A reply that is still in the
outbox (or a dead letter) counts as sent for owed-reply reminders.

Automatic redelivery stops after `max_attempts`. `smalltalk status` shows
what is still pending. Hooks always exit 0 and print nothing on error. Errors
and panics go to `hook.log`. Hooks also start a background outbox retry when
one is due (see [fabric.md](fabric.md)); they never wait for it.

## The inbox socket (undocumented; verified on Claude Code 2.1.332)

All of this is isolated in `src/claude/inbox.rs`. The client connects to
`$CLAUDE_CODE_MESSAGING_SOCKET` and writes NDJSON:

```
{"type":"auth","token":"<CLAUDE_CODE_MESSAGING_TOKEN>"}
{"msgV":1,"msg_id":"<uuid>","type":"user","message":{"role":"user","content":"<text>"},"priority":"next","session_id":"<session id>"}
```

Then it half-closes the write side. The session accepts only with
`"crossSessionInbound": "accept"`. Acceptance can't be seen on the socket,
which is why confirmation reads the transcript.

## Background sessions (`claude --bg`) and the session's name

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

and start it with `claude --bg --settings that-file.json`. A session that
replies to mail from other machines also needs `FABRIC_BIN` (or a `PATH`
that finds `fabric`) there, and `FABRIC_HOME` if fabric's home is not the
default. A `[names.x] cwd`
mapping in `config.toml` also works, for sessions started in a known folder.
This was verified against Claude Code 2.1.332 by `tests/real_claude.rs`.
