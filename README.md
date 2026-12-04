# seguimi

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Rust 1.90+](https://img.shields.io/badge/rust-1.90%2B-orange)](Cargo.toml)

seguimi attaches independent reviewers to a running Claude Code or Codex
session. A reviewer is a separate Claude Code or Codex process that reads the
session's activity and the repository as the work happens. It reports findings
to the session's agent, which checks each one and fixes or dismisses it.
Reviewers are read-only. seguimi works with only Claude Code, only Codex, or
both.

## Requirements

- macOS or Linux. seguimi has been tested with real sessions on macOS only.
- Rust 1.90 or newer, to build it.
- Claude Code or Codex, installed, on `PATH` and signed in. One is enough. The
  tested versions are Claude Code 2.1.335 and codex-cli 0.173.0.

Reviews use your own sign-in or API key for the reviewer's provider and count
toward its usage.

## Install

seguimi is not on crates.io. Install it from GitHub:

```sh
cargo install --git https://github.com/joshrotenberg/seguimi --locked
```

Then set up every host whose CLI is on `PATH`:

```sh
seguimi plugin install
```

This adds a plugin with seguimi's MCP server, its hooks and a short skill.
`--host claude` or `--host codex` sets up one host, and `--dry-run` shows the
files and commands without changing anything.

- **Claude Code:** restart open sessions.
- **Codex:** trust seguimi's hooks in `/hooks`, then restart open sessions.

`seguimi plugin status` shows where it is installed and whether it is current.

### Update

Run the same two commands again, then restart open sessions.

A resumed Claude Code session uses the new build, but its agent does not see new
tool options until you run `/compact` or start a new session. Until then, an
option works if you tell the agent its name.

### Uninstall

```sh
seguimi plugin uninstall
```

```sh
cargo uninstall seguimi
```

Items and settings are kept in `~/.local/state/seguimi` and
`~/.config/seguimi`. Reviewer conversations stay in the session history of
Claude Code or Codex.

## First use

1. Open a Claude Code or Codex session in a Git repository and ask it:

   > Call seguimi's follow tool with {}.

   The result has the ID of the new follower. A follower is one reviewer
   attached to one session.
2. Give the session a task that edits a file. It is reviewed when the turn ends,
   or sooner after 15 tool calls. The turn that called `follow` can be reviewed
   too.
3. Continue working. New items reach the agent with your next prompt or after
   its next tool call.
4. To see what happened, ask the session to call `followers`, and `updates` with
   the follower ID. A review can finish with no items. Its `coverage` says
   whether the reviewer saw what it needed. If the last outcome is `failed`,
   `followers` with `detail:true` gives the reason.

The bundled guides cover choosing reviewers for a project, common settings and
handling items. The agent can read them, and so can you:

```sh
seguimi skills list
```

## Choosing the reviewer's provider

A reviewer uses the session's own provider by default: Claude for a Claude Code
session, Codex for a Codex session. It is a separate conversation.

| `reviewer` | Provider |
| --- | --- |
| `auto` (default) | The session's own |
| `other` | The one the session does not use |
| `claude` or `codex` | The one you name |

The provider's CLI must be installed. seguimi does not fall back to the other
one.

Set it for one reviewer with `follow {"reviewer":"other"}`. To set it for every
new reviewer, in both hosts, use `~/.config/seguimi/config.toml`:

```toml
[defaults]
reviewer = "other"
```

Restart open sessions after editing the file. To change an existing reviewer, use
`configure {"id":"FOLLOWER_ID","reviewer":"claude"}`.

## How it works

1. A hook registers each session when it starts. The session's host also starts
   `seguimi mcp`, which runs the followers.
2. A follower reads the session's transcript. A review starts when a turn ends,
   after 15 tool calls, or every 5 minutes while the session is active. Each
   follower has an hourly limit, [`reviews_per_hour`](#settings), and a reload
   does not reset its count. A turn in which the agent only handles items does
   not start a review.
3. Each review starts a separate `claude` or `codex` process with your latest
   request, the recent activity, and the uncommitted and newly committed
   changes. The next review resumes the same reviewer conversation.
4. What a review reports becomes an item. Hooks give the agent one line for each
   new item, with its kind, severity, title and link. The agent reads the detail when it
   needs it.
5. The agent closes an item with `resolve`, `dismiss` or `ack`, and can give a
   reason. If a later review reports a resolved item again, it reopens, at most
   twice.

seguimi does not stop a turn from ending. With `stop_block`, an open item of `high`
or `critical` severity does so once.

A follower belongs to one session. When you resume that session, its
followers come back with their items and their conversations. When the
session moves to another directory or worktree, reviews move with it.

## Tools and commands

These are MCP tools. Ask the session's agent to use them.

| Tool | Purpose |
| --- | --- |
| `follow` | Attach a reviewer to the current session, or adopt an inactive one. |
| `followers` | List reviewers with their state, item counts and review budget. |
| `updates` | Read new items and changes to existing ones. |
| `item` | Read an item, comment on it, or `ack`, `dismiss`, `resolve` or `reopen` it. One call can close several. |
| `review_now` | Request a review now, and optionally wait for it. |
| `pause`, `resume` | Stop and restart automatic reviews. |
| `configure` | Change the settings of one reviewer. |
| `unfollow` | Stop a reviewer and hide it with its items. They are deleted after `retention_days`. |

| Command | Purpose |
| --- | --- |
| `seguimi plugin install`, `uninstall`, `status` | Manage the plugin in Claude Code and Codex. |
| `seguimi report` | Count reviews, items, tokens and the text added to sessions, for the last 7 days. |
| `seguimi skills list`, `show NAME` | Read the bundled guides. |
| `seguimi mcp`, `seguimi hook` | Run by the hosts. |

The [reference](docs/reference.md) describes every tool argument, the MCP
resources and the saved state.

## Settings

Defaults for new reviewers go in `~/.config/seguimi/config.toml`. Restart open
sessions after changing it. Existing reviewers keep their settings until you
change them with `configure`.

Every setting in the first table can also be passed to `follow`, for example
`{"focus":"Tests and error handling"}`, or to `configure` with the follower's
`id`. Both also accept `label`, a short name that shows which of several
reviewers an item is from.

Under `[defaults]`:

| Setting | Default | Meaning |
| --- | --- | --- |
| `reviewer` | `"auto"` | `auto`, `other`, `claude` or `codex`. See [Choosing the reviewer's provider](#choosing-the-reviewers-provider). |
| `focus` | none | What the reviewer should look for. |
| `model`, `effort` | provider's default | Model name, and `low`, `medium` or `high` effort. To set them per provider, use `[reviewers.claude]` and `[reviewers.codex]`. |
| `delivery` | `"push"` | `push` sends items to the agent, `offer` announces them, `quiet` waits for `updates`. |
| `tell_user` | `"mention"` | What the agent tells you about items: `never`, `mention`, `detailed` or `verbose`. With `verbose`, seguimi also shows you every item and review. |
| `min_severity` | `"medium"` | Lowest severity sent with prompts and tool calls. |
| `max_items` | `3` | Most items kept from one review. |
| `stop_block` | `false` | Let an open item stop a turn from ending, once, with `push` delivery. |
| `block_severity` | `"high"` | Lowest severity that `stop_block` applies to. |
| `turn_end` | `true` | Review when a turn ends. |
| `tool_calls` | `15` | Review after this many tool calls. `0` turns it off. |
| `interval_seconds` | `300` | Review at this interval during activity. `0` turns it off. |
| `min_tool_calls` | `3` | No automatic review before this many tool calls, unless files changed. |
| `min_gap_seconds` | `300` | No automatic review this soon after the last one. |
| `reviews_per_hour` | `12` | Limit for each reviewer. `0` turns off reviews. |
| `lines_per_hour` | `12` | Most items sent to the agent in an hour, for each reviewer. |
| `timeout_seconds` | `120` | Time limit for one review. |

At the top level of the file:

| Setting | Default | Meaning |
| --- | --- | --- |
| `auto_follow` | `false` | Attach a reviewer to every session that has none. |
| `restore` | `true` | Bring a session's reviewers back when the session resumes. |
| `max_concurrent_reviews` | `2` | Reviews running at the same time in one session. |
| `retention_days` | `30` | Days until old items and unused reviewers are removed. |

The [reference](docs/reference.md#configuration) lists the remaining settings and
the environment variables.

## What a reviewer can and cannot do

The policy is fixed. No setting weakens it.

| A reviewer can | A reviewer cannot |
| --- | --- |
| Read files. | Read common credential files, `.env` files, `~/.zsh_history`, `~/.bash_history`, or saved Claude Code and Codex sessions. |
| Run commands in a read-only sandbox. | Write files or use the network from a command. |
| Report findings. | Use MCP servers, start other agents or run hooks. |

Reads are not limited to the repository. A Claude reviewer also follows the deny
rules in your Claude Code settings. A Codex reviewer does not.

### Who sees the session's content

Each review sends your latest request, recent messages and tool results, and
changed code to the reviewer's provider. By default that is the company the
session already uses. With another [`reviewer`
setting](#choosing-the-reviewers-provider) it can be a different one.

Claude reviews go to Anthropic and Codex reviews to OpenAI, unless endpoint
variables in the environment say otherwise. Provider settings in Codex's
`config.toml` are not used.

seguimi removes common secret patterns from what it sends. It does not recognize
every secret, and the reviewer can read other files itself. Changes to files named
like `.env` or a key are left out. A copy under another name may not be. What the session itself reads from or writes to such a
file is part of its activity and is sent, with the same secret removal.

## Known limits

- Windows is not supported.
- A Claude reviewer needs Claude Code's sandbox. Reviews fail where it is not
  available.
- The session is told after two failed reviews in a row. `followers` shows the
  first one.
- Work done inside subagents is not in the reviewed activity. Their file changes
  are.
- A new reviewer starts near the latest turn. It does not read the whole session.
- Each review gets at most 24 KiB of activity and 32 KiB of changes.
  What was left out is marked.
- If several Codex sessions share a process, a session's reviewer returns after
  its first seguimi call.
- A Claude reviewer can be refused when it searches outside the session's working
  directory. The review's warnings list the refused calls.
- On macOS, a Claude reviewer's sandbox can reach the keychain service. In a
  test it read an item's metadata. Whether it can read a secret is not known.
- Reviews by Claude fail in a directory whose path contains any of
  `[ ] { } * ? \` or unbalanced parentheses.

The [specification](SPEC.md#open-gaps) tracks open gaps and what has been tested.

## Planned and possible features

None of these are built. Details are in the [specification](SPEC.md#12-plans).

Planned:

- A SQLite store for items and review history.

Possible:

- Items shared between sessions.
- Asking a reviewer questions.
- A running summary of a session.
- Support for other CLIs.

## Contributing

Report problems in [GitHub issues](https://github.com/joshrotenberg/seguimi/issues).
Before opening a pull request, run:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo +1.90 check --all-targets
```

## License

Licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License 2.0](LICENSE-APACHE), at your option.
