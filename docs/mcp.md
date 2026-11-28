# MCP server

```sh
smalltalk mcp                                  # stdio
smalltalk mcp --listen 127.0.0.1:7777          # stateless Streamable HTTP at POST /mcp
smalltalk mcp --listen 127.0.0.1:7778 --profile send-only
```

The server exposes four tools:

| Tool | Notes |
| --- | --- |
| `smalltalk_send` | Arguments: `to` (`name`, or `name@peer` for a fabric peer), `body`, plus optional `from`, `key`, `thread`, `expects_reply`. |
| `smalltalk_read` | Arguments: optional `name`, `all`. Annotated `readOnlyHint: true`. |
| `smalltalk_reply` | Arguments: `id`, `body`, plus optional `from`, `key`, `expects_reply`. A reply to `name@peer` mail goes back over fabric. |
| `smalltalk_ack` | Arguments: `id`, plus optional `name`. |

Send and reply return `{"id","to","duplicate","poked","queued"}`, plus a
`note` when the message to `name@peer` was queued in the outbox because the
peer was unreachable; a refusal is a tool error ([fabric.md](fabric.md)).
Writes accept a `key` for idempotency. There is no blocking wait over MCP;
use `smalltalk wait` as a background command instead. HTTP refuses to bind
to non-loopback addresses and checks the `Host` header against loopback
names. `allow_tools`, globally or per profile, hides other tools and refuses
calls to them.

Example `.mcp.json` entry:

```json
{"mcpServers": {"smalltalk": {"command": "smalltalk", "args": ["mcp"], "env": {"SMALLTALK_NAME": "fabric-agent"}}}}
```

`from` defaults to the server's identity (`[mcp] name`, else `me`). Like the
`From:` of an email, it is not authenticated: a caller can set it to anything.
