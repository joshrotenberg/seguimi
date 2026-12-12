# seguimi reference

This page has seguimi's tools, commands, items and behavior. [Settings](settings.md) and
[privacy](privacy.md) have their own pages. The [README](../README.md) has the install and a first
use, and [SPEC.md](../SPEC.md) the design and what is tested.

- [Followers](#followers)
- [One-off reviews](#one-off-reviews)
- [Items](#items)
- [Lines](#lines)
- [Pace](#pace)
- [MCP tools](#mcp-tools)
- [Commands](#commands)
- [Codex hosts](#codex-hosts)
- [Saved state](#saved-state)

## Followers

A follower is one reviewer on one session. A session gets one in three ways:

| How | Where |
| --- | --- |
| `follow`, by the agent or `seguimi follow` in the session | That session |
| `follow.auto` globs in `~/.config/seguimi/config.toml` | Sessions whose directory matches |
| `follow.enabled = true` in a repository's `.seguimi.toml` | Interactive sessions in that repository |

Sessions of `claude -p` and `codex exec` are not followed by settings unless `follow.skip_headless`
is `false`. A `[[follower]]` table in a repository file gives its sessions those followers instead
of one with the defaults. After `unfollow`, settings do not follow that session again.

| Setting | Default | Values |
| --- | --- | --- |
| `focus` | `auto` | `general`, `writing`, `design`, or `custom` with `focus_text`. `auto` picks one from the changed files at each review; any other pins it. |
| `focus_text` | none | What to look for, in the user's words. |
| `reviewer` | `opposite` | `claude`, `codex`, or `alternate` (both, taking turns). |
| `label` | none | A short name, shown in lines when a session has more than one follower. |
| `trigger_tools` | 15 | Review during a turn after this many tool calls, or `off`. |
| `workspace` | `auto` | The Git repository, else the directory. `transcript` reviews the conversation alone. |
| `gate` | off | [Stop gate](#lines), Claude Code only. |

A follower reviews when a turn ends and after `trigger_tools` tool calls. Calls of seguimi's own
tools and commands do not count, and a turn that only ran them is not reviewed. One session has one
review at a time; a second follower starts 20 seconds after the first. The session start prints a
`following` line for each follower.

`pause --minutes N` (1 to 480), `resume` and `unfollow` act on the session's followers, or on one
with `--focus`.

A follower is pinned to the workspace where it started. While the session works outside it, reviews
wait, and a status line says so.

## One-off reviews

`review_now` runs one review outside any follower, with a fresh reviewer conversation.

| Argument | Default | Values |
| --- | --- | --- |
| `scope` | `since_last` | `since_last`, `path:<glob>`, `commits:<a>..<b>`, `diff` (the changes since the branch point), `transcript` |
| `focus`, `focus_text` | one that fits the scope | As for `follow` |
| `reviewer` | `opposite` | `claude`, `codex` |
| `wait` | false | Wait and return the items. |
| `timeout_s` | 300 | How long to wait. The review keeps running after. |

Its items are delivered like any other. It counts toward the global hourly cap only.

## Items

An item is a `finding` (something wrong) or a `note` (worth knowing). Its location is a line
(`src/a.rs:42`), a heading (`README.md (Install)`) or a turn of the conversation, with the quote it
rests on. When the file changes, the line is found again by its quote. A review raises at most three
items, and a point that is already open is not raised twice.

Items belong to the workspace, so every session there sees them. `scope --branch-only true` limits
one to the branch it was raised on. `tag` adds a free tag.

| State | Meaning |
| --- | --- |
| `open` | Raised and not closed. |
| `claimed` | The agent closed it as `fixed`. Its follower's next review confirms the fix and closes it, or opens it again with why. |
| `closed` | Closed with a reason, by the agent, a person or the reviewer. |

| Reason | By | Effect |
| --- | --- | --- |
| `fixed` | agent | A claim, as above. A person's `fixed`, or one with no active follower, closes it. |
| `fixed` | reviewer | It saw the fix, with evidence. |
| `wrong` | agent or person | Needs a note. A suppression keeps the point from being raised again in this workspace and focus. Three in a row slow the follower down. |
| `not_now` | agent or person | Not raised again for `not_now_ttl_h` (24 hours). |
| `stale` | anyone | The code it points at is gone. The worker closes an item whose file is gone, or whose quote is gone and two reviews could not tell, and a follower's oldest open items beyond `max_open_items` (30). |

Before an agent closes an item over MCP, it reads it with `item` after the item was last shown, or
the close is refused. A point that comes back after a `fixed` close is a regression, linked to the
old item and listed first. There is no severity.

`seguimi suppressions` lists suppressions, and `seguimi unsuppress ID` lets a point be raised again.
`unsuppress` is refused inside a host session.

## Lines

Items reach the agent only as hook output: one line each, at most 150 characters.

```text
[seguimi] s-7k2q src/cache.rs:42 Price changes are not invalidated; old prices served. (seguimi item s-7k2q)
[seguimi] s-9xd1 README.md (Install) regression of s-4m0a: install step points at removed script. (seguimi item s-9xd1)
[seguimi] 2 notes open (seguimi items --kind note)
```

| When | Prints |
| --- | --- |
| A prompt | New findings, then a count of new notes; a reminder for a finding still open after `reminder_after_turns` turns (3); items just closed as stale; follower trouble. |
| A tool call | One new finding, at most 3 an hour. |
| The session start | The followers, the count of open findings, and with [`feedback.enabled`](settings.md#keys) on, a request to report problems of the review loop. |
| A stop, with the gate on | Open findings not yet shown at a stop. The turn goes on once; the next stop ends it. |

Item lines are capped at `max_lines_per_hour` (12) per session. `item` prints the detail up to
`detail_max_bytes` (2048); `--json` has all of it.

## Pace

| Limit | Default |
| --- | --- |
| Reviews per hour, all workspaces | 30 |
| Reviews per hour, one workspace | 12 |
| Reviews at once | 1 |
| Review time | 300 s |
| Reviewer input | 80 KiB |

A review that has to wait is not dropped: waiting requests merge, and one review covers them. A
failed review backs the follower off for 5, 15, then 60 minutes. A missing CLI, a signed-out
reviewer or a missing sandbox pauses it, with a status line; `resume` after the fix. After
`slowdown_after_wrong` (3) `wrong` closes in a row, a follower waits `slowdown_min_gap_min` (20)
minutes between reviews.

A follower resumes its reviewer conversation, so the reviewer remembers earlier reviews. It starts a
fresh one after `fresh_after` (8) reviews, or before its input passes `fresh_after_kib` (320 KiB).

## MCP tools

| Tool | Arguments | Does |
| --- | --- | --- |
| `follow` | `focus`, `focus_text`, `reviewer`, `label`, `trigger_tools`, `workspace`, `gate` | Adds a follower to this session. |
| `unfollow` | `focus` | Stops followers. |
| `pause` | `minutes`, `focus` | Pauses followers. |
| `resume` | `focus` | Resumes paused followers. |
| `review_now` | `scope`, `focus`, `focus_text`, `reviewer`, `wait`, `timeout_s` | One review. |
| `status` | | Followers, worker, queue and budget. |
| `items` | `state` (`open`, `claimed`, `closed`, `all`), `kind`, `all` | Lists items of this repository, or all with `all`. |
| `item` | `id` | Reads one item. |
| `close` | `id`, `reason`, `note` | Closes an item. |
| `scope` | `id`, `branch_only` | Shows an item on its branch only, or on every branch. |
| `tag` | `id`, `tag`, `remove` | Adds or removes a tag. |

## Commands

The commands that act on a session (`follow`, `unfollow`, `pause`, `resume`, `review-now`,
`status`) use the session they run in, or `--session ID --provider claude|codex`.

| Command | Options |
| --- | --- |
| `seguimi follow` | `--focus`, `--focus-text`, `--reviewer`, `--label`, `--trigger-tools`, `--workspace`, `--gate` |
| `seguimi unfollow`, `resume` | `--focus` |
| `seguimi pause` | `--minutes`, `--focus` |
| `seguimi review-now` | `--scope`, `--focus`, `--focus-text`, `--reviewer`, `--wait`, `--timeout-s` |
| `seguimi items` | `--state`, `--kind`, `--all` |
| `seguimi item ID` | |
| `seguimi close ID REASON` | `--note` |
| `seguimi scope ID` | `--branch-only true\|false` |
| `seguimi tag ID TAG` | `--remove` |
| `seguimi suppressions`, `unsuppress ID` | |
| `seguimi status` | |
| `seguimi log` | `--limit` (20), `--follow`, `--review ID` (one review in full: its cuts and its reply), `--item ID` |
| `seguimi stats` | `--since` (`7d`; such as `90m`, `12h`) |
| `seguimi doctor` | Exits 1 when a check fails. |
| `seguimi plugin install` | `--host claude\|codex`, `--no-register` (write the database and packages only) |
| `seguimi plugin uninstall` | `--host` |
| `seguimi plugin status` | |

All but `plugin install` and `uninstall` take `--json`. `seguimi hook`, `mcp` and `worker` are
started by the hosts and by seguimi itself.

## Codex hosts

- Codex runs plugin hooks only after you trust them. `seguimi doctor` says which are not trusted.
- Commands run inside Codex's shell sandbox cannot open the database. They say so, and the agent
  uses the MCP tools instead.
- In `codex exec`, MCP tools need approval unless the server's `default_tools_approval_mode` is
  `approve`. The Codex package sets it on its server. Do not add a `[mcp_servers.seguimi]` table
  with only that key to `config.toml`: Codex rejects the whole file, and `doctor` fails it.
- The stop gate is not available in Codex yet: `follow` with `gate` is refused there.

## Saved state

| What | Where |
| --- | --- |
| The database: sessions, followers, the queue, reviews, items, the log | `$XDG_STATE_HOME/seguimi/seguimi.db`, on macOS `~/Library/Application Support/seguimi/seguimi.db`, else `~/.local/state/seguimi/seguimi.db` |
| The Codex reviewer's home, with your `auth.json` linked in | `codex-home` next to the database |
| The plugin packages | `$XDG_DATA_HOME/seguimi/plugin/claude` and `codex`, else under `~/.local/share` |
| Settings | `~/.config/seguimi/`, or `$XDG_CONFIG_HOME/seguimi` |

The worker deletes old rows when it starts: closed items after 90 days, finished requests after 7,
events after 30, by the [`[retention]` settings](settings.md#keys). `SEGUIMI_STATE_DIR` and
`SEGUIMI_CONFIG_DIR` move the state and the settings, for tests and trials.
Claude reviewer conversations are kept by Claude Code and listed by `claude --resume`; Codex
reviewer sessions stay in the reviewer's own home.
