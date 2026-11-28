# Mail between machines (fabric)

`smalltalk send agent@desk "hi"` delivers to the mailbox `agent` on the
[fabric](https://github.com/myobie/fabric) peer `desk`. There it is mail like
any other: it lands in the maildir, a live Claude session holding `agent` is
poked, and confirmation, auto-ack and owed-reply reminders work as they do
locally. `smalltalk reply` to it goes back the same way.

A bare `name` is always local. `name@peer` is remote, where `peer` is a name
this machine's fabric has for the peer (a `[[trust]]` node rule's `name`) or
its node id. This works everywhere an address goes: `send`, `reply`, the MCP
tools, `wait --from`.

## Setup

On every machine that should receive mail (do both sides for replies):

```sh
smalltalk fabric install
```

which runs

```sh
fabric expose smalltalk --exec --plugin smalltalk -- /path/to/fabric-smalltalk serve --home /path/to/.smalltalk
```

The file equivalent, in fabric's `config.toml` (read at the next daemon
start; `smalltalk fabric install --print` prints it with your paths):

```toml
[[exposes]]
protocol = "smalltalk"
plugin = "smalltalk"
type = "exec"
argv = ["/path/to/fabric-smalltalk", "serve", "--home", "/path/to/.smalltalk"]
```

`fabric-smalltalk` is installed next to `smalltalk` by `cargo install`. The
paths are absolute so the daemon needs neither `PATH` nor `SMALLTALK_HOME`.
`smalltalk fabric install --uninstall` runs `fabric unexpose smalltalk`.

Then let each sending peer in. Parts are mailbox names, so a grant can name
one mailbox or all of them:

```sh
fabric trust add node:<laptop id> --label laptop --allow plugin:smalltalk         # every mailbox
fabric trust add node:<laptop id> --label laptop --allow plugin:smalltalk/agent   # only agent
```

```toml
# peers.toml (then `fabric reload-peers`)
[[trust]]
who = "node:<laptop id>"
name = "laptop"
allow = ["plugin:smalltalk/agent"]
deny = ["plugin:smalltalk/secrets"]   # a denied mailbox wins over plugin:smalltalk
```

`fabric plugin parts smalltalk` (or `smalltalk fabric parts`) lists the
mailboxes: `me`, `[names.*]`, `[claude] default_name`, registered sessions,
and every inbox on disk.

## Who a message is from

The receiver sets `from` to `<claimed sender>@<peer>`, where `peer` is the
receiver's fabric name for the sending machine (or its full node id if it has
none, so a reply can still be routed). The machine part comes from fabric's
authenticated handshake and cannot be forged; a frame that names a machine is
rejected. The name part is the sender's claim, as with local mail and email.
Locally, `--from` must be a plain name: only mail that arrived over fabric
carries `@`.

Each machine uses its own names for its peers. If `laptop` calls the other
machine `desk` and `desk` calls it `laptop`, mail from `x` on laptop arrives
on desk as `x@laptop`, and a reply from `agent` arrives on laptop as
`agent@desk`.

## What a send does

`smalltalk send agent@desk BODY` runs `fabric connect desk smalltalk --wait
<[fabric] connect_wait_secs>` (fabric from `FABRIC_BIN`, else `PATH`), writes
one frame, and reads one answer.

| Outcome | What you see |
| --- | --- |
| Delivered | the id, exit 0. The message is recorded in `sent/<id>.json`. |
| Peer unreachable (fabric exit 69: offline, unreachable, local daemon down) | the id, exit 0, `queued: true`, and a note on stderr. The message waits in `outbox/`. |
| Refused: no grant (fabric exit 77) | exit 1: `desk does not grant smalltalk to this machine`. Nothing is kept. |
| Refused: mailbox not granted or unknown | exit 1: `desk refused the message: ...`. Nothing is kept. |
| Refused: desk does not serve smalltalk, or desk is not a fabric peer | exit 1, with what to run. |
| fabric is not installed | exit 1, naming `FABRIC_BIN`. |

The message id is the same on both machines, so `smalltalk wait --reply-to
ID` on the sender wakes for the reply, and `in_reply_to`/`thread` survive the
hop.

## The outbox

Queued mail is retried in the background by later smalltalk runs (`send`,
`reply`, `read`, `wait`, `status`, `mcp` calls, Claude hooks), at most every
`[fabric] retry_secs`, and right away by:

```sh
smalltalk outbox                # list
smalltalk outbox retry          # try every queued message now
smalltalk outbox drop ID        # give up on one
```

Retries are safe to repeat: the receiver keeps the id and ignores one it
already has.

### Dead letters

A queued message moves to `dead/` when a retry finds it older than `[fabric]
outbox_max_age` (default `3d`, counted from when it was first queued; reason
`expired after 3d, last error: ...`), or when the peer refuses it on retry
(its grant was removed, the mailbox is gone). Either way a notice from
`smalltalk` lands in the sender's own inbox saying which, with the reason,
the original text, and the command to try again; its `in_reply_to` is the
original id, so a `wait --reply-to` wakes up. Nothing is dropped silently.

```sh
smalltalk outbox dead                      # list (kind: expired or refused)
smalltalk outbox dead retry ID|--all       # back to the outbox with a fresh clock, tried now
smalltalk outbox dead drop ID|--all        # delete for good
```

All take `--json`. `smalltalk status` shows how many messages are queued and
dead.

```toml
[fabric]                  # or: smalltalk config set fabric.<key> <value>
connect_wait_secs = 5     # how long a send waits for an away peer before queueing
retry_secs = 30           # automatic retries at most this often
outbox_max_age = "3d"     # then a queued message becomes a dead letter (s, m, h, d; e.g. 1h30m)
```

## The wire

The sender writes one JSON line and half-closes:

```json
{"v":1,"type":"deliver","to":"agent","from":"x","id":"019abc...","created_at":"2026-11-28T10:00:00Z","body":"hi","thread":"...","in_reply_to":"...","key":"...","expects_reply":true}
```

`fabric-smalltalk serve` (also `smalltalk fabric serve`) answers one line and
exits:

```json
{"v":1,"ok":true,"id":"019abc...","duplicate":false,"poked":true}
{"v":1,"ok":false,"code":"not_permitted","message":"..."}
```

Codes: `bad_frame`, `unsupported_version`, `not_permitted` (checked before
whether the mailbox exists, so nothing leaks), `unknown_mailbox` (never
created on demand), `internal` (retried by the sender).

## Testing

`tests/fabric.rs` drives the sending side against a fake `fabric`.
`tests/fabric_e2e.rs` starts two real `fabric daemon`s with their own short
`/tmp` homes and smalltalk homes, on a loopback relay and discovery server
(`fabric-test-network`, one of fabric's test programs), and covers delivery
into a live session, replies, part grants, refusals, the outbox, and dead
letters (expiry with a short `outbox_max_age`, then `outbox dead retry`). It uses
`FABRIC_BIN` (with `fabric-test-network` beside it or at
`FABRIC_TEST_NETWORK_BIN`), else builds the fabric checkout at `FABRIC_SRC`
(default `~/Developer/github.com/myobie/fabric--plugins`), else fails;
`SMALLTALK_SKIP_FABRIC_E2E=1` skips it on purpose. `tests/real_claude.rs`
has an ignored `real_claude_over_fabric` that does the round trip with a real
Claude session on the receiving side.
