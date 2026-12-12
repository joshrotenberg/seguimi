# seguimi settings

Settings come from three TOML files. None of them can change what a reviewer is allowed to do.

| File | For | May set |
| --- | --- | --- |
| `~/.config/seguimi/config.toml` | You | Every key except `follow.enabled` |
| `<repository>/.seguimi.toml` | A repository, shared and committed | Workspace keys. A budget only goes down from yours. |
| `~/.config/seguimi/workspaces/<hash>.toml` | A repository, private to you | Workspace keys. Wins over `.seguimi.toml`, key by key. |

The first directory is `$SEGUIMI_CONFIG_DIR`, else `$XDG_CONFIG_HOME/seguimi`, else
`~/.config/seguimi`. `<hash>` is the first 16 hex digits of the SHA-256 of the workspace key: the
repository's Git common directory, or the directory. An unknown key or a bad value is a warning in
`seguimi doctor`, and the value falls back to the next file or the default. Hooks and the worker
read the files as they run, so open sessions need no restart after a change.

## Keys

"Reach" says which files may set a key: **user** only your file, **workspace** any file,
**budget** any file, but the repository files only lower it, **repository** the repository files only.

| Key | Default | Values | Reach | Does |
| --- | --- | --- | --- | --- |
| `follow.auto` | `[]` | globs of directories | user | Follow sessions that start in a matching directory. |
| `follow.skip_headless` | `true` | bool | user | Do not follow `claude -p` and `codex exec` sessions by settings. |
| `follow.enabled` | unset | bool | repository | Follow every interactive session in this repository, or none. |
| `defaults.reviewer` | `opposite` | `opposite`, `claude`, `codex`, `alternate` | workspace | The reviewer's provider. `opposite` is the one the session does not use. |
| `defaults.fallback` | `none` | `none`, `same` | user | With `same`, a follower whose reviewer CLI is missing or signed out uses the session's own provider. |
| `defaults.focus` | `auto` | `auto`, `general`, `writing`, `design` | workspace | The focus of new followers. |
| `defaults.trigger_tools` | `15` | 1 to 10000, or `"off"` | workspace | Review during a turn after this many tool calls. |
| `defaults.fresh_after` | `8` | 1 to 1000 | workspace | Start a fresh reviewer conversation after this many reviews. |
| `defaults.fresh_after_kib` | `320` | 16 to 16384 | workspace | Start a fresh conversation before the input sent in it passes this. |
| `defaults.max_open_items` | `30` | 5 to 500 | workspace | Open items per follower. The oldest beyond it close as stale. |
| `defaults.gate` | `false` | bool | workspace | The stop gate, in Claude Code. |
| `reviewer.claude.model` | CLI default | text | workspace | The model of a Claude reviewer. |
| `reviewer.codex.model` | CLI default | text | workspace | The model of a Codex reviewer. |
| `reviewer.codex.effort` | CLI default | `low`, `medium`, `high` | workspace | The reasoning effort of a Codex reviewer. |
| `budget.global_reviews_per_hour` | `30` | 1 to 1000 | user | Reviews in any 60 minutes, all workspaces. |
| `budget.workspace_reviews_per_hour` | `12` | 1 to 1000 | budget | Reviews in any 60 minutes, one workspace. |
| `budget.max_input_kib` | `80` | 8 to 1024 | budget | The most a review sends, the fixed prompt included. |
| `budget.review_timeout_s` | `300` | 10 to 3600 | user | How long a review may run. |
| `budget.worker_idle_timeout_s` | `120` | 0 to 3600 | user | How long the worker waits for work before it exits. |
| `budget.max_parallel_reviews` | `1` | 1 to 16 | user | Reviews at once, of different sessions. |
| `delivery.max_lines_per_hour` | `12` | 0 to 1000 | budget | Item lines per session in any 60 minutes. |
| `delivery.detail_max_bytes` | `2048` | 256 to 65536 | budget | The detail that `item` prints. `--json` has all of it. |
| `delivery.reminder_after_turns` | `3` | 0 to 1000 | workspace | Remind once of a finding still open after this many turns. 0 is never. |
| `items.not_now_ttl_h` | `24` | 0 to 8760 | workspace | Hours a `not_now` point is not raised again. |
| `items.slowdown_after_wrong` | `3` | 1 to 100 | workspace | `wrong` closes in a row that slow a follower down. |
| `items.slowdown_min_gap_min` | `20` | 0 to 1440 | workspace | Minutes between reviews of a slowed follower. |
| `scope.branch_only_auto` | `false` | bool | workspace | A new item on a file that the branch changed shows only on that branch. |
| `retention.closed_items_days` | `90` | 1 to 3650 | user | Days a closed item is kept. Items that a suppression or another item refers to stay. |
| `retention.requests_days` | `7` | 1 to 3650 | user | Days a finished review request is kept. |
| `retention.events_days` | `30` | 1 to 3650 | user | Days the events of `seguimi log` are kept. |
| `retention.shadows_days` | `30` | 1 to 3650 | user | Days the copies of a plain directory with no follower are kept. |
| `feedback.enabled` | `false` | bool | user | A followed session is asked to tell you when the review loop goes wrong, and to suggest an issue in joshrotenberg/seguimi. It never files one on its own. |

## Followers

`[[follower]]` tables list the followers a session gets when settings follow it. Without them it
gets one with the defaults. The tables of the last file that has any are used.

```toml
# .seguimi.toml
[follow]
enabled = true

[[follower]]
focus = "auto"

[[follower]]
focus = "writing"
reviewer = "claude"
label = "docs"
trigger_tools = "off"
```

A `[[follower]]` table takes `focus` (or `custom` with `focus_text`), `reviewer`, `label`,
`trigger_tools` and `gate`.

## Example

```toml
# ~/.config/seguimi/config.toml
[follow]
auto = ["~/Code/*"]

[defaults]
reviewer = "opposite"
trigger_tools = 15

[reviewer.codex]
effort = "medium"

[budget]
workspace_reviews_per_hour = 6
```
