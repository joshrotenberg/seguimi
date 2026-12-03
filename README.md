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

`seguimi plugin status` shows where it is installed.

### Update

Run the same two commands again, then restart open sessions.

### Uninstall

```sh
seguimi plugin uninstall
```

```sh
cargo uninstall seguimi
```

Findings and settings are kept in `~/.local/state/seguimi` and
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
3. Continue working. New findings reach the agent with your next prompt or after
   its next tool call.
4. To see what happened, ask the session to call `followers`, and `updates` with
   the follower ID. A review can finish with no findings. If the state is `error`,
   `followers` with `detail:true` gives the reason.

The bundled guides cover choosing reviewers for a project, common settings and
handling findings. The agent can read them, and so can you:

```sh
seguimi skills list
```

## Choosing the reviewer's provider

A reviewer can use the same provider as the session or the other one. It is a
separate conversation in both cases. The default depends on which CLIs are on
`PATH`:

| On `PATH` | Reviewer with `follow {}` |
| --- | --- |
| Only Claude Code | Claude |
| Only Codex | Codex |
| Both | The provider the session does not use |

With both installed, name the provider to keep the reviewer on the session's own:

- In Claude Code: `follow {"reviewer":"claude"}`
- In Codex: `follow {"reviewer":"codex"}`

The CLI you name must be installed, or its reviews fail.

To use one provider for every new reviewer, in both hosts, set it in
`~/.config/seguimi/config.toml`:

```toml
[defaults]
reviewer = "claude"
```

Restart open sessions after editing the file. To change an existing reviewer, use
`configure {"id":"FOLLOWER_ID","reviewer":"claude"}`.

## How it works

1. A hook registers each session when it starts. The session's host also starts
   `seguimi mcp`, which runs the followers.
2. A follower reads the session's transcript. A review starts when a turn ends,
   after 15 tool calls, or every 5 minutes while the session is active. Each
   follower runs at most 6 reviews an hour. A reload resets that count.
3. Each review starts a separate `claude` or `codex` process with your latest
   request, the recent activity, and the uncommitted and newly committed
   changes. The next review resumes the same reviewer conversation.
4. Hooks give the agent one line for each new finding, with its severity, title
   and link. The agent reads the detail when it needs it.
5. The agent answers a finding with `resolve`, `dismiss` or `ack`. The next review
   checks a resolved finding and can reopen it.

With `push` delivery, the default, a finding of `high` or `critical` severity
blocks the end of a turn once. It does so again on later turns until the agent
answers it.

A follower belongs to one session. When you resume that session, its most
recently active follower comes back with its findings and its conversation.

## Tools and commands

These are MCP tools. Ask the session's agent to use them.

| Tool | Purpose |
| --- | --- |
| `follow` | Attach a reviewer to the current session, or adopt an inactive one. |
| `followers` | List reviewers with their state, finding counts and review budget. |
| `updates` | Read new findings and changes to existing ones. |
| `finding` | Read a finding, or `ack`, `dismiss`, `resolve`, `reopen` or add a `note` to it. |
| `review_now` | Request a review now. |
| `pause`, `resume` | Stop and restart automatic reviews. |
| `configure` | Change the settings of one reviewer. |
| `unfollow` | Remove an active reviewer and its findings. |

| Command | Purpose |
| --- | --- |
| `seguimi plugin install`, `uninstall`, `status` | Manage the plugin in Claude Code and Codex. |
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
`id`. Check the spelling: these tools ignore names they do not know.

Under `[defaults]`:

| Setting | Default | Meaning |
| --- | --- | --- |
| `reviewer` | `"auto"` | `auto`, `claude` or `codex`. See [Choosing the reviewer's provider](#choosing-the-reviewers-provider). |
| `focus` | none | What the reviewer should look for. |
| `model`, `effort` | provider's default | Model name, and `low`, `medium` or `high` effort. To set them per provider, use `[reviewers.claude]` and `[reviewers.codex]`. |
| `delivery` | `"push"` | `push` sends findings to the agent, `offer` announces them, `quiet` waits for `updates`. |
| `min_severity` | `"low"` | Lowest severity sent with prompts and tool calls. |
| `block_severity` | `"high"` | Lowest severity that can stop a turn from ending, with `push` delivery. |
| `turn_end` | `true` | Review when a turn ends. |
| `tool_calls` | `15` | Review after this many tool calls. `0` turns it off. |
| `interval_seconds` | `300` | Review at this interval during activity. `0` turns it off. |
| `reviews_per_hour` | `6` | Limit for each reviewer. `0` turns off reviews. |
| `timeout_seconds` | `120` | Time limit for one review. |

At the top level of the file:

| Setting | Default | Meaning |
| --- | --- | --- |
| `auto_follow` | `false` | Attach a reviewer to every session that has none. |
| `restore` | `true` | Bring a session's reviewer back when the session resumes. |
| `max_concurrent_reviews` | `2` | Reviews running at the same time in one session. |

The [reference](docs/reference.md#configuration) lists the remaining settings and
the environment variables.

## What a reviewer can and cannot do

The policy is fixed. No setting weakens it.

| A reviewer can | A reviewer cannot |
| --- | --- |
| Read files. | Read common credential files, `.env` files, shell history, or saved Claude Code and Codex sessions. |
| Run commands in a read-only sandbox. | Write files or use the network from a command. |
| Report findings. | Use MCP servers, start other agents or run hooks. |

Reads are not limited to the repository. A Claude reviewer also follows the deny
rules in your Claude Code settings. A Codex reviewer does not.

### Who sees the session's content

Each review sends your latest request, recent messages and tool results, and
changed code to the reviewer's provider. That can be a different company from
the one the session uses. [Choosing the reviewer's
provider](#choosing-the-reviewers-provider) says which one it is and how to
change it.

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
- The session is not told when a review fails. `followers` shows it.
- After a reload, only the most recently active reviewer of a session returns on
  its own. `follow` with `adopt` brings back another.
- Work done inside subagents is not in the reviewed activity. Their file changes
  are.
- Claude Code sessions started with `--agent` are not registered and get no
  findings from hooks.
- A new reviewer starts near the latest turn. It does not read the whole session.
- Each review gets at most 24 KiB of activity and 32 KiB of changes. Older
  activity is dropped without a mark.
- If several Codex sessions share a process, a session's reviewer returns after
  its first seguimi call.
- A Claude reviewer can be refused when it searches outside the session's working
  directory. The review does not report this.
- On macOS, a Claude reviewer's sandbox can reach the keychain service. In a
  test it read an item's metadata. Whether it can read a secret is not known.
- Reviews by Claude fail in a directory whose path contains any of
  `[ ] { } * ? \` or unbalanced parentheses.

The [specification](SPEC.md#open-gaps) tracks open gaps and what has been tested.

## Planned and possible features

None of these are built. Details are in the [specification](SPEC.md#12-plans).

Planned:

- Stricter default instructions, with at most three items per review.
- Review pacing with a minimum gap, and back-off when findings are rejected.
- Hourly limits on the lines added to a session.
- A status line when a reviewer fails or stops.
- A recorded outcome and coverage for each review.
- Every reviewer of a session returns after a reload.
- `seguimi report`, with counts of reviews, findings and tokens.
- `review_now` that can wait for the result.
- Closing several findings in one call.
- Renaming "finding" to "item" in the tools and resources.
- Blocking the end of a turn and rechecking resolved findings become opt-in.
- A SQLite store for findings and review history.

Possible:

- Findings shared between sessions.
- Asking a reviewer questions.
- A running summary of a session.
- Write access for followers.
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
