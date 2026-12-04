# seguimi reference

This is the detailed reference for seguimi's tools, settings and behavior. Start
with the [README](../README.md) for installation and a first use. The
[specification](../SPEC.md) has the design and its current status.

- [Sessions](#sessions)
- [MCP tools](#mcp-tools)
- [MCP resources](#mcp-resources)
- [Items](#items)
- [Configuration](#configuration)
- [Pace](#pace)
- [Reviewer policy](#reviewer-policy)
- [Reviews of reviewers](#reviews-of-reviewers)
- [Review input](#review-input)
- [Saved state](#saved-state)
- [Restart](#restart)

## Sessions

A hook registers each session under its host process when it starts. If that hook
was missed, the next one registers the session. `follow {}` uses the registration
of the nearest host. When several sessions share a Codex process, it uses the
session that Codex names in the tool call, or lists the candidates.

Without a registration, for example because Codex's hooks are not trusted, pass the
session: `follow {"session":"SESSION_ID","provider":"codex"}`. The ID is also in
the name of the transcript file. A unique prefix works too.

When the session moves to another directory or worktree, its next review uses that
one, in a fresh reviewer conversation. Moving into a subdirectory of the same
working tree changes nothing. Claude deny rules of the directory where reviews began
stay in force. `cwd` in `followers` is the directory that a review now would cover.

Claude Code can put a session back into the directory it started in at any time. If that
directory, or the one below it that the session is in, is not in Git, reviews stay in the
last repository that the session was in. This ends when the session moves anywhere else.
`followers` then shows the session's directory as `cwd` and the reviewed one as
`repository`, and `coverage` names the repository. Without a repository, the prompt and
`coverage` say why there is no diff.

**Known limit:** a session that edits a repository only by path, without entering it,
gets no diff.

## MCP tools

| Tool | Arguments and behavior |
| --- | --- |
| `follow` | `{}` adds a reviewer to the current session. Pass `session` and optionally `provider` for another session, and any [setting](#configuration). |
| `followers` | Lists the active followers, and the inactive ones of this session and working directory. `all:true` includes other directories, and `id` selects one follower from any of them. At most ten inactive ones are listed, and `more_inactive` counts the rest. To list the next ones, pass the ID of the last one as `after`, with the same `all`. `detail:true` adds settings, the owner, and the full last review with its warnings. |
| `updates` | Pass `id` to read the pending changes, up to `limit` (default 10), and move the shared cursor. With `after`, the reply has the changes after that position, without the one at it. A position ahead of the shared cursor leaves the cursor where it is, so the changes in between stay pending and can still be pushed. Events are `new`, `reopened` and `raised_again`. `more` counts what is left, and `detail:true` adds detail and evidence. For an inactive follower the reply has `inactive`, and nothing changes: pass `after:0` for all its changes, and then the `cursor` of each reply. |
| `item` | Pass `id` (an ID or an item URI) and `action`: `get`, `ack`, `dismiss`, `resolve`, `reopen` or `comment`. `text` is the comment, or the reason for `ack`, `dismiss` or `resolve`. For those three, `ids` takes up to 50 items in place of `id`, and the result has an entry with the `status` or an `error` for each. `unchanged` means that the item already had that status. For `get`, `fields` selects fields, `max_chars` caps long text, and `comments_limit` sets how many comments are included (default 5). |
| `review_now` | Pass `id` to request a review, also when `automatic` is off. An exhausted hourly budget rejects it. `wait_seconds` (1 to 300, below the host's limit for a tool call) waits for a review that includes the work up to the request. The state is `completed` with the `review` (for a failed one with the start of its `error`), `nothing_new`, `queued` if a review may still run, or `cancelled` if the follower stopped or its budget no longer allows the review. |
| `configure` | Pass `id` and settings, for example `{"id":"FOLLOWER_ID","min_severity":"high"}`. A running review is cancelled and starts again under the new settings. The state is `queued` when a review from `review_now` waits or starts again. Changing the provider, model or effort starts a fresh reviewer conversation. |
| `unfollow` | Pass `id` to stop the follower, cancel its review and hide it with its items, which are deleted after `retention_days`. Also removes an inactive follower, including one of an earlier session, if no server is using it. |

In `followers`, `state` is `idle`, `reviewing`, `waiting_for_store`, `error` or
`inactive`. `items` counts by status, `open` counts new items and delivered findings,
and `unread` counts the changes that `updates` has not read. `budget` shows the
hourly limit and when the next review is possible. `last_outcome` and `failures` say
how reviews ended, and `held` shows a trigger that waits (see [Pace](#pace)).
`version` has the version and commit of the server.

Times are Unix milliseconds. Errors are JSON with an `error` text, except for
arguments that do not fit a tool's schema. Those are rejected in plain text, starting
with `Invalid input`.

A session that was resumed can still have the tool definitions of an older build.
`pause`, `resume` and `follow` with `adopt` do nothing there, and the error says what
to use.

## MCP resources

| Resource URI | Document |
| --- | --- |
| `seguimi://items/{id}` | One item, as `item` with `get` returns it. `?fields=title,detail&max_chars=400` and `comments_limit` work as in the tool. |
| `seguimi://skills/{name}` | The `setup`, `patterns` and `items` guides, as Markdown. |
| `seguimi://schemas/{name}` | Schemas for `item`, `follower`, `update` and `review`. |

`resources/list` has the guides and schemas. Items are read by their URI.

Items were called findings before. The old names are not listed and still work
until the first release: the `finding` tool, its `note` action and `notes_limit`,
`seguimi://findings/` URIs, and the `findings` guide and schema.

## Items

A `finding` expects a fix or a decision. A `note` is something the agent should
know, and is closed once it is delivered. Other kinds are stored and shown as
given. Reviewers are asked for `medium`, `high` or `critical`. An item without a
severity counts as `medium` for `min_severity`.

### Status

| Status | Meaning |
| --- | --- |
| `new` | The agent has not seen it. |
| `delivered` | A hook sent it, or `updates` listed it in the followed session. |
| `acked`, `dismissed`, `resolved` | Closed with that action. |
| `expired` | Nobody dealt with it for `retention_days`. |

`reopen` returns an item to `new`. If a later review reports a resolved or expired
point again, its item reopens with the new detail as a comment. A resolved item does
so at most twice. After that it stays `resolved`, and one line asks the agent to ask
the user before another fix. Later repeats are dropped, and so are those of a
dismissed or acked item. The review counts them in `repeats`.

Each review tells the reviewer what was already raised, the reasons for dismissals,
and the titles of open items from the session's other followers. This is at most
8 KiB. A resumed conversation gets only what changed.

### Delivery

Hooks add one `[seguimi]` line for each new item at or above `min_severity`, with its
kind, severity, title and URI, and the follower's label if it has one. The most severe
items come first. A prompt or a tool call brings at most three of these lines from one
follower and five in total, and a follower sends at most 12 in an hour. One line then
says how many items are waiting.

A prompt or a tool call can also bring a status line, at most four in an hour. It is
about a follower that keeps failing, has ended or was not restored, the first review
of a new follower, reviews without coverage, back-off, or a used-up hourly limit.

### Coverage

Each review records whether the reviewer saw what the review is about: the
changed files and what the focus names.

| `level` | Meaning |
| --- | --- |
| `full` | It saw all it needed. |
| `partial` | Something it needed stayed unseen, or it tried commands and none could run. seguimi also records this when a Claude reviewer's read of a changed file, or of a path named in the focus, was denied. |
| `none` | It could not see what the review is about. seguimi also records this when a review had no activity and no diff. |
| `unknown` | The reply did not say. |

`reason` says what was missing. A private file, such as `.env`, counts only when the
focus names it.

## Configuration

Put TOML in `$XDG_CONFIG_HOME/seguimi/config.toml` (defaulting to
`$HOME/.config/seguimi/config.toml`) or set `SEGUIMI_CONFIG` to a file. These are the
defaults:

```toml
retention_days = 30

[hooks]
enabled = true

[defaults]
reviewer = "auto"
tell_user = "mention"
automatic = true
reviews_per_hour = 12
min_severity = "medium"
capture_diff = true

# Optional
# focus = "Error handling and regressions"
# model = "model-name"
# effort = "medium"

# [reviewers.claude]
# model = "claude-model-name"
# effort = "low"
```

`follow` and `configure` accept the settings under `[defaults]`, which then apply to
that follower. They also accept `label`, a name of up to 40 characters without double
quotes or square brackets. An empty one removes it.

| Setting | Meaning |
| --- | --- |
| `reviewer` | `auto` is the session's own provider, `other` the one it does not use, and `claude` or `codex` the one named. `follow` fails if that provider's CLI is not on `PATH`. An existing follower keeps its provider until you set `reviewer`. |
| `model`, `effort` | The tool's arguments come first, then the provider's table under `[reviewers]`, then `[defaults]`. Effort is `low`, `medium` or `high`. |
| `focus` | What the reviewer should look for. |
| `tell_user` | `never` (only when the user must decide), `mention` (in passing) or `detailed` (a short list now and then). |
| `automatic` | With it off, only `review_now` starts a review. Items of earlier reviews still reach the session. Passing it to `configure` also ends back-off. |
| `reviews_per_hour` | Limit for each follower. Zero turns off all reviews, also from `review_now`. |
| `min_severity` | `low`, `medium`, `high` or `critical`. Items below it are only in `updates`. |
| `capture_diff` | Whether the reviewer gets diffs of the code changes. `SEGUIMI_CAPTURE_DIFF`, set to `true` or `false`, replaces the value in the settings file for new followers. |
| `hooks.enabled` | With it off, sessions are not registered and no items are sent. |
| `retention_days` | When a server starts, it removes items that were closed for that long and followers that were not used for that long. Items that were open for that long become `expired`. |

An unknown name is an error. An older build does not know `automatic`, so it does not
start with a settings file that has it.

### Retired settings

These settings have no effect. `followers` names the ones that it found in the
settings file, the environment or a saved follower. `follow` and `configure` ignore the
ones for a reviewer with a warning, except `profile` and `native_args`.

| Settings | Now |
| --- | --- |
| `turn_end`, `tool_calls`, `interval_seconds` | `automatic` turns all automatic reviews on or off. A saved follower that was paused, or had all three off, has it off. |
| `min_tool_calls`, `min_gap_seconds`, `idle_seconds`, `timeout_seconds`, `initial_context_bytes`, `rotate_after_input_tokens`, `max_items`, `max_reopens`, `lines_per_delivery`, `lines_per_hook`, `lines_per_hour`, `max_concurrent_reviews`, `restore`, `max_depth` | The earlier default always applies. |
| `auto_follow`, `delivery`, `stop_block`, `block_severity`, `rechecks`, `profile`, `profiles`, `native_args` | Removed. Items that waited with `quiet` or `offer` delivery are not sent. `updates` and `item` still read them. |
| `tell_user = "verbose"` | Means `detailed`. |
| An environment variable for a setting, such as `SEGUIMI_MODEL` | Settings come from the settings file, `follow` and `configure`. The exception is `SEGUIMI_CAPTURE_DIFF`, which still works. |

## Pace

With `automatic` on, three things trigger a review: the end of a turn, also an
interrupted one, 15 tool calls, and five minutes within five minutes of activity.
A trigger does not always start a review. `held` in `followers` then has the trigger,
the reason, when it happened (`since`) and, if it is known, when the wait ends
(`until`).

| `reason` | Meaning | What happens next |
| --- | --- | --- |
| `floor` | Fewer than three tool calls since the last review, and no changed files. | A later trigger reviews the work too. |
| `gap` | The last review ended less than five minutes ago. | One review starts when the gap ends. |
| `budget` | `reviews_per_hour` reviews ran in the last hour. | One review starts when the next is possible. |
| `failures` | The last review failed. | One review starts after the delay, or after `configure` if the follower stopped. |
| `back_off` | Earlier reviews were rejected. | One review starts when the 30 minutes end, or as soon as back-off does. |

seguimi's own tool calls do not count, and a turn with no other calls does not
start a review. `review_now` waits only for the budget. A restart does not reset the
gap or the budget. A server runs at most two reviews at the same time, and each
follower one. A review can take 120 seconds and keeps at most three items.

A review is rejected when all its items were dismissed, were repeats of closed
items, or were findings that nobody touched through two later user prompts. After
two rejected reviews in a row, at most one automatic review starts every 30 minutes,
counted from the last review that worked.
An item that is acknowledged or resolved, a new focus and `configure` with
`automatic` end this.

After a failed review, the next one covers the same work, and the failed one uses no
budget. Timeouts, rate limits, network errors and unknown errors delay automatic
reviews by 5, 15 and then 60 minutes. After two errors in a row caused by sign-in, the
reviewer CLI, a missing sandbox or an unsafe path, the follower stops until
`configure` or a successful `review_now`.

## Reviewer policy

Every launch sends the prompt on stdin in the target's working directory
with a JSON Schema for the final answer. Reviewers can read and run
sandboxed commands. The fixed policy disables writes, MCP, agents and
hooks.

- Codex uses `exec` and `exec resume` with a per-launch permissions profile and
  approvals set to `never`. It ignores user config and rules, disables plugins,
  apps, hooks and `multi_agent`, and sets `agents.enabled=false`. Web search,
  image generation, browser and computer use, and goal tools are disabled.
  The project's `AGENTS.md` and skills are not loaded. Your own `~/.codex/AGENTS.md` is.
  The profile denies writes, command network access, and the same fixed
  private paths, `.env` files and key files as Claude Code.
- Claude Code uses print mode with an empty strict MCP configuration, empty
  setting sources and `dontAsk` permissions. It requires the sandbox and
  exposes Read, Glob, Grep, sandboxed Bash and StructuredOutput. The launcher
  imports up to 500 valid deny rules from user and project settings, and up to 500
  more from a directory the session moved to. Skipped rules, invalid JSON and files
  over 1 MiB produce a review warning. A file that cannot be opened does not. Fixed rules deny access to credential and history files,
  `.env`, `.env.*`, `.envrc`, key files (`*key*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.kdbx` and SSH
  keys), native transcript directories, and seguimi state and
  configuration. Commands starting with `security`, `gh auth` and `git credential`
  are denied too. This is a prefix match, so not a complete barrier.
- The child environment uses an allowlist for operating system settings and
  certificates, plus the selected provider's sign-in and endpoint variables.
  For Claude, enabled Bedrock and Vertex routing switches admit the
  corresponding cloud credentials.

### Linux

Claude Code's sandbox needs the packages `bubblewrap` and `socat`. Without them, every
review by Claude fails. The session is told after the first one, and the `review_now`
reply has the error text.

In some containers the sandbox starts and the reviewer can read files, but none of its
commands can run, for example because `/proc` cannot be mounted. Such reviews have the
coverage `partial`.

## Reviews of reviewers

seguimi never follows a reviewer, because that would not end. A server inside a
reviewer has no tools and no resources, and hooks do nothing there. seguimi recognizes
a reviewer by the server that started it, by `SEGUIMI_REVIEWER_DEPTH` or its old name
`DUE_WORKER_DEPTH` above zero, by its saved records, and by the fixed start of a
reviewer prompt. `follow` refuses such a session.

## Review input

Each review sends the latest user request, bounded assistant text, tool calls and
available results, the focus, and the uncommitted and newly committed changes.
`[seguimi]` lines are left out. A new follower starts at the latest turn boundary in
the last 65,536 bytes of the transcript. The changes share a 32 KiB budget. Shortened
text is marked in the prompt and noted in the review's `warnings`.

The contents of small untracked text files are included. Files with credential names,
such as `.env`, private keys and password databases, are listed by path only. For a
Claude reviewer, so are files that its imported deny rules block. The
[specification](../SPEC.md#prompt) lists every pattern. seguimi redacts common secret
shapes before sending anything, but a prompt can still contain private project
content.

The next review resumes the same reviewer conversation. After a review that timed out,
or whose last model call had more than 200,000 input tokens, it starts a fresh one.

If a reply is not valid JSON, seguimi reads what it can, and otherwise asks the
reviewer once more within the same budget slot. `warnings` names what was lost.

## Saved state

Host registrations and follower state live under `SEGUIMI_STATE_DIR` or
`$XDG_STATE_HOME/seguimi` (default `$HOME/.local/state/seguimi`). Followers,
items and reviews are in `journal.db`, a SQLite database that needs a local disk.
Hooks skip a busy database.

The journal also records the times, counts, sizes, IDs and directories of reviews,
hook output and tool results. `seguimi report [--days N] [--json]` counts them, for 7
days by default. When the journal is busy, they go to `review-log.jsonl`. `unfollow`
leaves the follower's items out of the report.

`seguimi --version` prints the version, the commit and whether the tree was clean. A
build without Git metadata takes the commit from `SEGUIMI_BUILD_COMMIT` or
`GITHUB_SHA`.

## Restart

A new server restores every follower of its session with its ID, settings, items,
read position and reviewer conversation. It catches up on at most 512 KiB of the
transcript, and the next review's `transcript_note` says when that skipped something
or when the transcript was replaced.

Each active follower holds a lease. While another server has it, `followers` shows
`leased_elsewhere`, and the new server keeps trying. After three failed attempts for
another reason, `restore_error` says why, and the session gets one line. `configure`
and `review_now` try again.

A follower stays with its session. The one of an ended session is inactive:
`followers` with `all:true` lists it, `updates` and `item` read its items, and
`unfollow` removes it. A follower that an older build moved to another session keeps its earlier items,
and they are not sent to the later session until a review there reports one again.
