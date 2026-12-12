# Working on seguimi

seguimi attaches read-only reviewers to a running Claude Code or Codex session.

[SPEC.md](SPEC.md) is the design: the parts, the reviewer policy, and what is verified, missing or
untested. Read it before you change behavior.

## Where things are

Hooks enqueue, one worker runs the reviewer, and all state is one SQLite file. The README is for
users, `docs/` has the reference, settings and privacy pages, and `skills/seguimi.md` is the skill
that both plugins carry.

| Path | Content |
| --- | --- |
| `crates/seguimi-core/src/db.rs`, `db/` | The database: path, access by role, schema and migrations |
| `crates/seguimi-core/src/session.rs`, `process.rs` | Host sessions and the process identity that binds a command to one |
| `crates/seguimi-core/src/workspace.rs`, `follower.rs`, `git.rs` | What a follower is pinned to (a Git repository, a plain directory or a transcript alone), followers, and the Git questions (branch, merge base) |
| `crates/seguimi-core/src/queue.rs` | Requests, coalescing, claim and its gates (caps, pause, back-off, slow-down after wrong closes), recovery, the worker lock and spawn |
| `crates/seguimi-core/src/input/` | What a reviewer gets: the transcript filter (`transcript.rs`), Git changes (`changes.rs`), shadow copies of a plain directory (`shadow.rs`), redaction (`redact.rs`), and the body with its budgets, cap and recorded cuts (`body.rs`), which last of all cuts open items: other followers' first, then their detail, then this follower's oldest |
| `crates/seguimi-core/src/prompt.rs`, `items.rs` | The fixed prompt and reply schema; items from a reply (dedupe, suppressions, regressions, not_now window, scope keys, `branch_only`, tags), reviewer results and stale checks, lines re-resolved by quote, item list, detail, close, scope and tag, an agent's `fixed` close as a claim that the follower's next review confirms or reopens, the age-out of a follower's oldest open items past `max_open_items`, and suppressions made by `wrong` closes with the run of wrong closes that slows a follower |
| `crates/seguimi-core/src/retention.rs` | What the worker deletes when it starts: old closed items that nothing refers to, finished requests, events and shadows, by the `[retention]` windows |
| `crates/seguimi-core/src/events.rs` | The event log: follows, pauses, resumes, reviews, items raised and closed, suppressions and gate blocks, written in the transaction of the change; read by `seguimi log` |
| `crates/seguimi-core/src/failure.rs` | Failure classes from reviewer error text, which ones pause a follower, and back-off times |
| `crates/seguimi-core/src/config.rs` | The three config files, which keys each may set, precedence, warnings, `follow.auto` globs |
| `crates/seguimi-core/src/focus.rs` | Focus presets and their text, auto choice from changed files, checks on caller focus text |
| `crates/seguimi-core/src/oneoff.rs` | One-off reviews: scopes, what a request carries, and its status |
| `crates/seguimi-core/src/delivery.rs` | The only writer of hook output: item lines at the prompt, one new finding at a tool call, reminders, stale lines, status lines, the open count at session start and the Claude Stop gate (once per item and per user turn), with their caps and delivery records. No severity: regressions first, then the oldest |
| `crates/seguimi-core/src/reviewer.rs`, `reviewer/` | Starting a Codex or Claude reviewer under the fixed policy, the Codex reviewer's own home (`codex-home` in the state directory, with the user's `auth.json` linked in), and the import of Claude deny rules |
| `crates/seguimi/src/controls.rs` | `unfollow`, `pause`, `resume` for CLI and MCP |
| `crates/seguimi/src/oneoff.rs` | `review-now` and MCP `review_now`, with the wait |
| `crates/seguimi/src/main.rs`, `hook.rs`, `follow.rs`, `worker.rs`, `items.rs` | The binary: the host hook, the worker and the commands, among them `suppressions` and `unsuppress` (CLI only, refused inside a host session) |
| `crates/seguimi/src/log.rs`, `status.rs`, `stats.rs`, `doctor.rs` | The read-only commands, all with `--json`: the event log and one review in full, followers with the worker, queue and budget, counts per focus and reviewer, and the checks of the CLIs, sign-in, sandbox, database and host plugins |
| `crates/seguimi/src/mcp.rs` | The stdio MCP server: `items`, `item`, `status`, `close`, `scope`, `tag`, `follow`, `review_now` and the controls. It remembers the `item` reads of its session, and `close` needs one since the item was last shown |
| `crates/seguimi/src/feedback.rs` | The `feedback.enabled` line at session start and after `follow`, with the build stamp |
| `crates/seguimi/src/plugin.rs` | `plugin install`, `uninstall` and `status`: the database, the Claude Code and Codex packages (hooks, MCP server, skill) and their registration with each host's `plugin` commands, the refusal of a setup by hand, and the Codex package's MCP approval mode. Host settings files are read, never written |
| `dev/smoke.sh` | The live smoke: one real Claude Code session and a real Codex reviewer, in a scratch directory |
| `crates/seguimi/tests/fakes/` | The fake `codex` and `claude` that integration tests put on `PATH` |
| `crates/seguimi/tests/`, `tests/payloads/` | Integration tests through the binary, with recorded hook payloads |
| `crates/seguimi/tests/shapes/` | The recorded shapes (keys and value types) of the JSON of `log`, `status`, `stats` and `doctor`. `SEGUIMI_BLESS=1` records new ones |
| `crates/seguimi/tests/fixtures/` | Recorded Claude Code and Codex transcripts for the transcript filter |
| `harness/` | `seguimi-harness`: drives real Claude Code sessions in a private tmux server against a seguimi build, with scratch state under `target/harness/<run>/`. Runs only with `--yes`, by the lead session |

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
  temporary directories and the fake CLIs. For live tests, point `SEGUIMI_STATE_DIR` at a scratch
  directory.
- **Tool outputs are compact.** IDs, statuses, titles and counts come first. Long text is cut and
  marked. Lists have small pages, and more detail is an option. Every document that a tool returns
  has a schema.
- **A released migration never changes.** The schema starts at version 1 for 0.1.0 and only moves
  forward. State of builds before the rewrite is not read.
- **Docs change with the code.** Update `SPEC.md`, the [README](README.md), [docs/](docs) and the
  skill in `skills/` in the same pull request. Each fact has one home, and other places link to it.

## Branches and commits

- Work on a feature branch and open a pull request. Never commit to `main`.
- Use conventional commits, such as `fix: ...` or `docs: ...`, also for branch names and titles.
- Write plain, short sentences. No em dashes and no marketing tone.

## Scope of 0.1.0

The first release is small on purpose. It is not a way to run agents, share findings between
sessions or react to outside events. [docs/release-scope.md](docs/release-scope.md) lists what stays
and what is parked. Open an issue before you add a feature or bring a parked one back.

Tests set `HOME` to a temp dir and unset `XDG_CONFIG_HOME` and `SEGUIMI_CONFIG_DIR`, so config comes from `$HOME/.config/seguimi` of the test. Tests move time with `SEGUIMI_CLOCK_OFFSET_MS` (milliseconds added to the clock of hooks, the worker and the CLI; reviewer processes ignore it).
