# seguimi

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)
[![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange)](Cargo.toml)

seguimi attaches independent reviewers to a running Claude Code or Codex session.
A reviewer is a separate Claude Code or Codex process. It reads the work as it
happens and reports problems to the session's agent, which checks each one. It
cannot change anything.

- **Start:** [Install](#install) · [First use](#first-use) · [Provider](#choosing-the-reviewers-provider)
- **Use:** [Tools](#tools-and-commands) · [Settings](#settings) · [Permissions and privacy](#what-a-reviewer-can-and-cannot-do) · [Limits](#known-limits)
- **Details:** [Reference](docs/reference.md) · [All settings](docs/settings.md) · [Privacy](docs/privacy.md) · [Design](SPEC.md)

## Install

You need:

- macOS or Linux. Real sessions were tested on macOS only.
- Rust 1.95 or newer.
- Claude Code or Codex, on `PATH` and signed in. One is enough.

```sh
cargo install --git https://github.com/joshrotenberg/seguimi --locked
```

```sh
seguimi plugin install
```

The second command adds the MCP server, hooks and a short skill to every host it
finds. `--host claude` or `--host codex` sets up one, and `--dry-run` only shows the
changes. Then:

- **Claude Code:** restart open sessions.
- **Codex:** trust seguimi's hooks in `/hooks`, then restart open sessions.

If seguimi was already set up by hand, `install` refuses, or warns for a file in a repository.
The [design](SPEC.md#plugin) lists the files it checks and how host profiles share the package.

| To | Do this |
| --- | --- |
| See what is installed | `seguimi plugin status` |
| Update | Run both install commands again and restart open sessions. |
| Uninstall | `seguimi plugin uninstall`, then `cargo uninstall seguimi`. [Saved state](docs/reference.md#saved-state) stays. |

## First use

1. Open a session in a Git repository and tell it: *Let's use seguimi to review all work.*
   The agent attaches one reviewer, called a follower, to the session.
2. Give the session a task that edits a file. It is reviewed when the turn ends, or
   sooner after 15 tool calls. The next automatic review waits five minutes.
3. Keep working. New items reach the agent with your next prompt or its next tool
   call. Many reviews have none.
4. To see what happened, ask for `followers`, and for `updates` with the follower's ID.
   `coverage` in `followers` says whether the reviewer saw what it needed. If a review
   failed, `detail:true` adds the reason.

Reviewers [come back](docs/reference.md#restart) when you resume the session. A new session starts without one.
When you start a larger task there, the agent may offer one.

`seguimi skills list` shows guides for choosing reviewers and handling items. The
agent can read them too.

## What a reviewer looks for

Every reviewer gets the same standing instructions. With `follow {}`, and no default `focus`
in the [settings file](#settings), that is all it gets. It reports a point only when ignoring
it has a real cost:

- the result is wrong, or work has to be done again
- something that the latest request requires is missing
- data, security or money is at risk
- the user believes a statement of the session that the files or a command result disprove
- a decision costs the user something real, and they have probably not noticed

It stays silent about what the user asked for, also when it looks like a mistake, and about
what could be wrong without evidence. The same goes for what the session already dealt with
if the files confirm it, and how the session responded to an earlier item. It stays silent about
how the session runs its work, such as whether it watches CI or hands a step back to the user,
because the host gives the session rules that the reviewer cannot see. That does not cover a step
the user asked for, a step that puts data, security or money at risk, or a false statement about
the work. It also stays silent about style, names, routine
changes and how the session's messages are worded. The instructions
tell it that most reviews end with no items. They are in [`src/prompt.rs`](src/prompt.rs).

A `focus` is any text up to 4,096 bytes that each review gets with these instructions, after
the same redaction as the transcript, such as `follow {"focus":"Check the work against PLAN.md"}`. With a focus, the reviewer:

- reports what the focus asks for, rated medium or higher, also what the standing
  instructions tell it to stay silent about. With a higher `min_severity`, items below it
  wait in `updates`.
- reports other points only when they are high or critical
- reports nothing else if the focus says so

## Choosing the reviewer's provider

| `reviewer` | Provider |
| --- | --- |
| `auto` (default) | The session's own |
| `other` | The one the session does not use |
| `claude` or `codex` | The one you name |

Set it for one reviewer with `follow {"reviewer":"other"}`, or for all new ones in the
[settings file](#settings). The provider's CLI must be installed.

## Tools and commands

Ask the session's agent to use these tools. The
[reference](docs/reference.md#mcp-tools) has their arguments.

| Tool | Purpose |
| --- | --- |
| `follow`, `unfollow` | Attach or remove a reviewer. |
| `followers` | List reviewers with their state and budget. |
| `updates` | Read new and changed items. |
| `item` | Read, comment on or close an item. |
| `review_now` | Request a review now. |
| `configure` | Change a reviewer's settings. |

| Command | Purpose |
| --- | --- |
| `seguimi plugin install`, `uninstall`, `status` | Manage the plugin. |
| `seguimi report` | Count reviews, items and tokens of the last 7 days. |
| `seguimi skills list`, `show NAME` | Read the guides. |

## Settings

Pass a setting to `follow`, or to `configure` with the follower's `id`:

```text
follow {"focus":"Tests and error handling"}
configure {"id":"FOLLOWER_ID","min_severity":"high"}
```

Defaults for new reviewers go in `~/.config/seguimi/config.toml`. Restart open sessions
after changing it.

```toml
[defaults]
reviewer = "other"
reviews_per_hour = 6
```

[All settings](docs/settings.md) has the full list with defaults.

## What a reviewer can and cannot do

These limits are fixed. A focus changes what a reviewer looks for, and other settings change
its provider, model, pace and what reaches the agent. None of them lets it do what the right
column lists.

| A reviewer can | A reviewer cannot |
| --- | --- |
| Read files, **also outside the repository** | Read common credential files, `.env` files, most private key files, `~/.zsh_history`, `~/.bash_history`, or saved sessions |
| Run commands in a read-only sandbox | Write files, or use the network from a command |
| Report items | Use MCP servers, start agents or run hooks |

- **What is sent:** your latest request, recent messages and tool results, and changed
  code. Common secret patterns are removed, but not every secret is recognized.
- **What the reviewer opens is sent too:** files and command output, with no secrets removed.
- **Who gets it:** the reviewer's provider. Claude reviews go to Anthropic and Codex
  reviews to OpenAI, unless [variables in the environment](docs/privacy.md#who-gets-it) say otherwise.
- **Usage:** reviews use your own sign-in or API key and count toward its usage.
- **Keychain:** on macOS, a reviewer's commands cannot read the keychain files in
  `~/Library/Keychains`. A Claude reviewer's commands can still reach the keychain service.

[Privacy](docs/privacy.md) has the details.

## Known limits

- Windows is not supported.
- Claude reviews need Claude Code's sandbox. They fail in a directory whose path has
  any of `[ ] { } * ? \` or unbalanced parentheses.
- A new reviewer starts near the latest turn. It does not read the whole session.
- Work inside subagents is not reviewed, but their file changes are.

The [specification](SPEC.md#open-gaps) has all open gaps and what was tested.

## Contributing

See [AGENTS.md](AGENTS.md). Report problems in
[GitHub issues](https://github.com/joshrotenberg/seguimi/issues).

## License

[MIT](LICENSE-MIT) or [Apache License 2.0](LICENSE-APACHE), at your option.
