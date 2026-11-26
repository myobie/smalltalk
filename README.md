# smalltalk

A durable, machine-local inbox for agent sessions and people. One inbox per
name, stored as a plain maildir. Mail sent to a running Claude Code session
is delivered into it right away.

```sh
cargo install --git https://github.com/myobie/smalltalk
smalltalk init --me nathan
smalltalk install-claude              # hooks for Claude Code
```

```sh
smalltalk send fabric-agent "can you check the build?" --expects-reply
smalltalk read
smalltalk reply <id> "on it"
smalltalk wait --reply-to <id> --timeout 600
```

Name a Claude session with `SMALLTALK_NAME=fabric-agent claude`, or map a
folder to a name with `smalltalk names add fabric-agent --cwd ~/src/fabric`.

Every command that changes setup also has a hand-written file equivalent in
`~/.smalltalk/config.toml` or Claude's settings JSON.

## Docs

- [Reference](docs/reference.md): commands, files, config
- [Claude Code](docs/claude.md): hooks, delivery, background sessions
- [MCP server](docs/mcp.md): stdio and loopback HTTP

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

MIT
