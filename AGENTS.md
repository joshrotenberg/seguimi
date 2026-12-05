# Working on seguimi

seguimi attaches read-only reviewers to a running Claude Code or Codex session.

[SPEC.md](SPEC.md) is the design: the parts, the reviewer policy, and what is verified, missing or
untested. Read it before you change behavior.

## Where things are

| Path | Content |
| --- | --- |
| `src/mcp.rs`, `src/documents.rs`, `src/resources.rs` | The MCP server: tools, the documents they return, and resources |
| `src/follower.rs`, `src/turns.rs`, `src/limits.rs` | When reviews start, and the fixed limits |
| `src/reviewer.rs`, `src/deny.rs` | Starting a reviewer under the fixed policy |
| `src/prompt.rs`, `src/changes.rs`, `src/items.rs` | What a reviewer gets, and its reply |
| `src/hook.rs`, `src/delivery.rs` | Host hooks, and what they add to a session |
| `src/state.rs`, `src/journal.rs` | Saved state |
| `src/session/` | Reading and redacting transcripts |
| `src/plugin.rs`, `skills/` | The plugin for both hosts, and the bundled guides |
| `tests/prototype.rs`, `tests/fixtures/` | Integration tests with fake reviewer CLIs |
| `dev/` | Live tests with the real CLIs, run by hand |

## Checks

Run all four before every push. CI runs them on macOS and Linux.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo +1.95 check --all-targets
```

## Rules

- **The reviewer policy is fixed.** A reviewer reads files and runs sandboxed read-only commands. It
  cannot write, use the network from a command, reach MCP servers, start agents or run hooks, and it
  gets only the environment variables on the allowlist. No setting may weaken this. Check a change
  to the launch options against the real CLIs, and record the result in `SPEC.md`.
- **Tests never touch the real machine.** They do not read or write `~/.claude`, `~/.codex`,
  `~/.config`, `~/.local/state` or `~/.local/share`, and do not start a real `claude` or `codex`. Use
  temporary directories and the fake CLIs. For live tests, point `SEGUIMI_STATE_DIR`,
  `SEGUIMI_CONFIG` and `SEGUIMI_RUNTIME_DIR` at a scratch directory. The last one needs a build with
  debug assertions, as `cargo build` makes. A release build ignores it.
- **Tool outputs are compact.** IDs, statuses, titles and counts come first. Long text is cut and
  marked. Lists have small pages, and more detail is an option. Every document that a tool returns
  has a schema.
- **Saved state outlives a build.** Followers of older builds must load, and going back to the
  previous build must work. A released migration never changes.
- **Docs change with the code.** Update `SPEC.md`, the [README](README.md), [docs/](docs) and the
  guides in `skills/` in the same pull request. Each fact has one home, and other places link to it.

## Branches and commits

- Work on a feature branch and open a pull request. Never commit to `main`.
- Use conventional commits, such as `fix: ...` or `docs: ...`, also for branch names and titles.
- Write plain, short sentences. No em dashes and no marketing tone.

## Scope of 0.1.0

The first release is small on purpose. It is not a way to run agents, share findings between
sessions or react to outside events. [docs/release-scope.md](docs/release-scope.md) lists what stays
and what is parked. Open an issue before you add a feature or bring a parked one back.
