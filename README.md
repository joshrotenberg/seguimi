# seguimi

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange)](Cargo.toml)

seguimi gives a running Claude Code or Codex session an independent reviewer. The reviewer is a
separate, read-only Claude or Codex process, by default of the other provider. It reads what the
session did after each turn, or during a long one, and raises items. The session's agent sees each
item as a line that starts with `[seguimi]`, checks it, and fixes it or closes it with a reason. The
reviewer confirms fixes at its next review.

- **Start:** [Install](#install) · [First use](#first-use) · [Items](#items)
- **Use:** [Tools and commands](#tools-and-commands) · [Settings](#settings) · [What a reviewer can and cannot do](#what-a-reviewer-can-and-cannot-do) · [Limits](#known-limits)
- **Details:** [Reference](docs/reference.md) · [All settings](docs/settings.md) · [Privacy](docs/privacy.md) · [Design and status](SPEC.md)

## Install

You need macOS or Linux (real sessions were tested on macOS only), Rust 1.95 or newer, and Claude
Code or Codex on `PATH` and signed in. One is enough; a reviewer of the other provider needs that
CLI too.

```sh
cargo install --git https://github.com/joshrotenberg/seguimi --locked
```

```sh
seguimi plugin install
```

The second command creates the database and installs the plugin (hooks, MCP server and a skill) in
each host whose CLI is on `PATH`. `--host claude` or `--host codex` installs one. For Codex it also
sets `default_tools_approval_mode = "approve"` for seguimi's server in `~/.codex/config.toml`. Then:

- **Claude Code:** restart open sessions.
- **Codex:** trust seguimi's hooks when Codex asks (or in `/hooks`), then restart open sessions.

If seguimi is already set up by hand in a host's settings, `install` refuses, so it does not run twice.

| To | Do this |
| --- | --- |
| Check the setup | `seguimi doctor`, or `seguimi plugin status` for the plugins only |
| Update | Run both commands again and restart open sessions. |
| Uninstall | `seguimi plugin uninstall`, then `cargo uninstall seguimi`. The database and settings stay. |

## First use

1. In a session, ask for a reviewer: *Let's have seguimi review this work.* The agent calls
   `follow`, and the session gets a follower: one reviewer pinned to this repository (or directory).
2. Give the session a task. A review runs when the turn ends, and during a turn after 15 tool calls.
3. Items reach the agent with your next prompt, or at its next tool call. Many reviews have none.
4. `seguimi status` shows the followers, the queue and the budget. `seguimi log` shows what
   happened, and `seguimi stats` what became of the items.

To follow sessions without asking, list directories in `follow.auto` of the
[settings file](#settings), or set `follow.enabled = true` in a repository's `.seguimi.toml`.

## Items

An item is a finding (something wrong) or a note (worth knowing), at a line, a heading or a turn of
the conversation, with the quote it rests on. A review raises at most three. The agent reads one
with `item`, checks it against the files, and closes it:

| Reason | Meaning |
| --- | --- |
| `fixed` | Fixed. The reviewer confirms it at its next review, or opens it again with why. |
| `wrong` | The item is wrong, with a note. The reviewer may not raise the same point again. |
| `not_now` | Right, but not now. Not raised again for 24 hours. |
| `stale` | The code it points at is gone. |

A point closed as `fixed` that comes back is a regression and is listed first. There is no
severity. The [reference](docs/reference.md#items) has the whole life of an item.

## Tools and commands

The agent uses the MCP tools; you can use the same operations from the shell. Inside Codex's shell
sandbox the CLI cannot open the database, so Codex sessions use the tools.

| Tool | Command | Does |
| --- | --- | --- |
| `follow` | `seguimi follow` | Add a reviewer to this session. |
| `unfollow`, `pause`, `resume` | same | Stop, pause or resume this session's reviewers. |
| `review_now` | `seguimi review-now` | One review now, of a scope you name. |
| `items`, `item` | same | List items, or read one. |
| `close`, `scope`, `tag` | same | Close an item, limit it to its branch, tag it. |
| `status` | `seguimi status` | Followers, worker, queue and budget. |
| | `seguimi log`, `stats` | What happened, and counts per focus and reviewer. |
| | `seguimi suppressions`, `unsuppress` | Points closed as wrong, and letting one be raised again. |
| | `seguimi doctor` | Check the CLIs, sign-in, sandbox, database and plugins. |
| | `seguimi plugin install`, `uninstall`, `status` | Manage the plugins. |

Every read command takes `--json`. The [reference](docs/reference.md) has the arguments.

## Settings

| File | For |
| --- | --- |
| `~/.config/seguimi/config.toml` | You: defaults, budgets, `follow.auto` |
| `<repository>/.seguimi.toml` | A repository, shared: whether to follow, which followers. It can lower a budget, not raise it. |
| `~/.config/seguimi/workspaces/<hash>.toml` | A repository, private. Wins over `.seguimi.toml`. |

```toml
# ~/.config/seguimi/config.toml
[follow]
auto = ["~/Code/*"]

[defaults]
reviewer = "opposite"   # opposite, claude, codex or alternate
trigger_tools = 15      # or "off"

[budget]
workspace_reviews_per_hour = 12
```

[All settings](docs/settings.md) lists every key with its default. `seguimi doctor` warns about
unknown keys and bad values.

## What a reviewer can and cannot do

These limits are fixed. No setting changes them.

| A reviewer can | A reviewer cannot |
| --- | --- |
| Read files, **also outside the repository** | Read common credential files, `.env` files, most private key files, shell history, or saved sessions |
| Run commands in a read-only sandbox | Write files, or use the network from a command |
| Raise items | Use MCP servers, start agents or run hooks |

- **What is sent:** the latest request, recent activity of the session, and the changes, with
  common secret shapes removed. What the reviewer opens is sent as it is.
- **Who gets it:** the reviewer's provider. Claude reviews go to Anthropic and Codex reviews to
  OpenAI, unless [variables in the environment](docs/privacy.md#who-gets-it) say otherwise.
- **Usage:** reviews use your own sign-in and count toward its usage.

[Privacy](docs/privacy.md) has the details.

## Known limits

- Windows is not supported.
- Work inside subagents is not reviewed, only their file changes.
- The stop gate works in Claude Code only.
- Codex hooks run only after you trust them.

[SPEC.md](SPEC.md#status) lists what was tested live, the open gaps and what is untested.

## Contributing

See [AGENTS.md](AGENTS.md). Report problems in
[GitHub issues](https://github.com/joshrotenberg/seguimi/issues).

## License

[MIT](LICENSE-MIT) or [Apache License 2.0](LICENSE-APACHE), at your option.
