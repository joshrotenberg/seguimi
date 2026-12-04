# seguimi reference

This is the detailed reference for seguimi's tools, resources, settings and
behavior. Start with the [README](../README.md) for installation and a first
use. The [specification](../SPEC.md) has the design and its current status.

- [Sessions](#sessions)
- [MCP tools](#mcp-tools)
- [MCP resources](#mcp-resources)
- [Configuration](#configuration)
- [Reviewer policy](#reviewer-policy)
- [Recursion depth](#recursion-depth)
- [Review input and local state](#review-input-and-local-state)
- [Restart and adoption](#restart-and-adoption)

## Sessions

On macOS and Linux, SessionStart registers each session under the nearest
non-shell host's PID and process start time. If that hook was missed, the next
one registers the session. SessionEnd removes the ending session's
registration. Registering also prunes registrations for hosts that are gone.

Codex 0.173 can run several TUI sessions through one app-server daemon.
ChatGPT desktop can also start the MCP server from the Codex configuration.
Seguimi checks the nearest host only. When Codex names a session in a tool
call, `follow {}` uses its matching registration. Without a named session,
`follow {}` uses the sole registration or lists the candidate session IDs,
providers, working directories and registration start times. With no matching
registration, pass `{"session":"SESSION_ID","provider":"codex"}` using the
session ID from the provider or its transcript filename.
Explicit follows prefer the absolute working directory from a matching
hook registration. Otherwise Codex reads its first transcript record up
to 4 MiB. Claude looks for the first recorded directory within 4 MiB,
then checks the transcript tail. The follow fails if it cannot resolve
an absolute directory.

When the session moves to another directory or worktree, its next review uses
that one, and a fresh reviewer conversation starts. Moving into a subdirectory
of the same working tree changes nothing. Claude deny rules of the directory where
reviews began stay in force.

## MCP tools

| Tool | Arguments and behavior |
| --- | --- |
| `follow` | `{}` selects the current session. The result can suggest up to three inactive followers in the same working directory. Pass `{"session":"SESSION_ID","provider":"codex"}` to select a session explicitly. A unique ID prefix also works. Pass `{"adopt":"FOLLOWER_ID"}` to reactivate an inactive follower under your registered session. Add `session` and optionally `provider` to retarget it. Pass per-follower settings as additional fields. |
| `followers` | Lists local live followers, the session's own inactive ones, and inactive followers in its working directory. Pass `all:true` to include other directories. At most ten inactive followers are listed, and `more_inactive` counts the rest. Default rows include id, label, state, reviewer provider, delivery, target, focus (120 characters), item counts, budget, last review summary with its `coverage`, and how the last review ended (`last_outcome`). After a failed review, `failures` shows how many failed in a row and why. `held` shows a trigger that has not started a review yet (see [Pace](#pace)). `last_review_skip_at` shows when a manual check last found no changes during this activation. Pass `detail:true` for settings, reviewer provenance, review warnings, ownership, restore and lease information, and build identity. Ignored configuration keys appear in top-level `warnings`. |
| `updates` | For active followers. Pass `id` and optionally `after` and `limit` (default 10). Each summary has id, event, kind, severity, status, title and URI. Events include `new`, `reopened`, `raised_again`, `recheck_confirmed` and `disputed`, and an item with several events has several rows. The status is the one after this call, which can mark an item `delivered` (see [Status and recheck](#status-and-recheck)). The result includes the follower's label, the next cursor and a `more` count. Pass `detail:true` for detail and evidence. |
| `item` | Pass `id` (an ID or an item URI) and `action`: `get`, `ack`, `dismiss`, `resolve`, `reopen` or `comment`. Pass `text` for a comment, or as the reason for `ack`, `dismiss` or `resolve`. The reason is kept as a comment. For those three, `ids` takes up to 50 items in place of `id`. The result then has one entry for each item, with its new `status` or an `error`. Nothing changes if one of them is not an ID. For `get`, use `fields` to select fields and `max_chars` to cap long strings. Use `comments_limit` and `rechecks_limit` to include more history, or zero for none. Id and status are always included. An unknown name in `fields` is rejected with the accepted ones. |
| `review_now` | Pass `id` to request a review outside the automatic schedule. Add `wait_seconds` (1 to 300, below the host's limit for a tool call) to wait for a review that includes the work up to the request. If it ends in time, the state is `completed` and `review` has its `reason`, `completed_at`, `failed`, `coverage` and item counts by severity, or by kind for items without one. When they apply, it also has `failure` (the error class), `stopped` (automatic reviews wait for a change), `rechecks_confirmed`, `repeats` and `dropped`. If seguimi shortened the reviewer's input, `input_shortened` says where to read what was cut. `coverage` is still the reviewer's own judgment. Returns `nothing_new` if the worker quickly finds nothing to review, or `queued` if a review may still run. A paused follower or an exhausted hourly budget rejects the request. A first manual review can use the latest existing turn. With `rechecks`, a resolution qualifies as a change until its first recheck. |
| `pause`, `resume` | Pass `id` to suspend or resume review triggers. A running review can finish while paused. |
| `configure` | Pass `id` and settings fields, for example `{"id":"FOLLOWER_ID","delivery":"quiet"}`. Reconfiguration cancels an active review and restores its trigger under the new settings. Changing the reviewer provider, model or effort starts a fresh conversation on the next review. A reply from an earlier configuration cannot save its reviewer ID. |
| `unfollow` | Pass `id` to stop the follower, cancel any running review and hide it with its items. They stay in `journal.db` until a server start deletes them after `retention_days`. Also removes an inactive follower, including one of an earlier session, if no server is using it. |

Errors are JSON with an `error` text, except for arguments that do not fit a tool's
schema. Those are rejected in plain text, starting with `Invalid input`.

State-changing calls return the id, resulting status or state, and
`updated_at`. `follow` and `configure` also return the `reviewer` with its
provider and why it was selected. An implicit `follow` can also suggest adoption candidates.
Item actions can edit an owned inactive follower's stored items
without starting it, provided no other server holds its lease. With
`rechecks`, resolving an item this way leaves a pending recheck for the
restored follower.

## MCP resources

`resources/list` uses the same project scope as `followers`. It lists
follower documents, their item indexes, up to 50 of the newest live
items, the guides, and the five schema resources. A raw MCP client can pass
`{"cursor":"all"}` to list follower documents and indexes across projects.
Specific URIs and `item get` can read any stored item or follower.
Tool and resource timestamps use Unix milliseconds. The store also writes
the legacy review start time in seconds for older readers.

Both `followers` and the follower resource show counts by status. `open`
counts new items, delivered findings, and disputed ones while `rechecks` is on. `unread` counts items after the
read cursor. The `budget` object shows the hourly `limit`, reviews `used` and
`next_available_at` in Unix milliseconds. A refused review reports when one
becomes available.

`seguimi --version` prints the version, the commit and whether the tree was
clean, for example `seguimi 0.1.0 (81243eda3c9b, clean)`. Every `followers`
result carries the same text in `version`. The detailed follower view and its
resource also report `build.version`, `build.commit` and `build.tree`, and MCP
initialization includes the commit in the server version and description.
The build script reads the revision from Git. For a build without Git
metadata, supply `SEGUIMI_BUILD_COMMIT` or `GITHUB_SHA`; otherwise it reports
`unknown`.

| Resource URI | JSON document |
| --- | --- |
| `seguimi://items/{id}` | The item ID, follower, target session, kind, severity (null when the reviewer gave none), title, detail, evidence, fingerprint, status, timestamps, originating review, transcript range, comments and rechecks. Evidence is free text or a list of paths with optional line numbers. |
| `seguimi://followers/{follower_id}` | Follower settings and target, reviewer and last review, state, item counts, owner and restore information. |
| `seguimi://followers/{follower_id}/items` | Summary index with id, kind, severity, status, title and URI. Use `?limit=10&after=ITEM_ID` to page. |
| `seguimi://skills/{name}` | The `setup`, `patterns` and `items` guides, as Markdown. |
| `seguimi://schemas/{name}` | Static schemas for `item`, `follower`, `items-index`, `update` and `review`. |

Read any of these with `resources/read`. Use the schema resources to
check field names before requesting detail. An item view keeps full detail
and evidence, and the five latest comments and verdicts, with counts of earlier
entries. Use `comments_limit` and `rechecks_limit` in the tool or URI to change
these limits. Both the tool and a URI such as
`seguimi://items/{id}?fields=title,detail&max_chars=400` support
projection and character limits. Follower projections always include
`id` and `state`. An empty query (`?` or `?fields=`) uses the default
view. Truncated text includes its original
character count. An item's ID stays the same when it
is updated or reopened. The originating review includes reviewer provenance
and the CLI version when the launcher observed one. Item timestamps and the review's
completion time are Unix milliseconds.
The transcript range uses byte offsets with an inclusive start and exclusive
end. Items created before this format have null creation times, ranges
and review attribution when that information is unavailable.

Clients can subscribe to a URI with `resources/subscribe` and unsubscribe
with `resources/unsubscribe`, including a query string when used.
A `notifications/resources/updated` frame identifies the URI whose
requested view changed. Review completions and item
actions update subscribers, and the server also observes delivery changes
made by hooks. When a follower is added, restored, adopted or removed, or
a review adds items, `notifications/resources/list_changed` tells
the client to refresh discovery.

Items were called findings before. The old names are not listed and still work
until the first release: the `finding` tool, its `note` action and
`notes_limit`, `seguimi://findings/` and `/findings` URIs, the `findings` guide
and schemas, and the setting `notes_per_delivery`.

### Kind and severity

A `finding` expects a fix or a decision. A `note` is something the agent should
know, and is closed once it is delivered. Other kinds are stored and shown as
given. Reviewers are asked for `medium`, `high` or `critical`. An item without a
severity counts as `medium` for `min_severity`.

### Coverage

Each review records whether the reviewer saw what the review is about: the
changed files and what the focus names.

| `level` | Meaning |
| --- | --- |
| `full` | It saw all it needed. |
| `partial` | Something it needed stayed unseen. seguimi also records this when a Claude reviewer's read of a changed file, or of a path named in the focus, was denied. |
| `none` | It could not see what the review is about. seguimi also records this when a review had no activity and no diff. |
| `unknown` | The reply did not say. |

`reason` says what was missing. A private file, such as `.env`, counts only
when the focus names it. The session gets one status line after a review
with `none` or two in a row with `partial`, except with `quiet` delivery.

### Status and recheck

New items start as `new`. Push delivery or a Stop block moves them to
`delivered`, and so does reading it with `updates` in the followed session. An offer leaves the status unchanged. The `ack` and `dismiss`
actions set `acked` and `dismissed` and suppress hook delivery. `comment`
appends timestamped text without changing the status. `reopen` returns an
item to `new` and makes it eligible for delivery again. An item that nobody
dealt with for `retention_days` becomes `expired`. If a later review reports the
same point again, the item reopens.

`resolve` sets `resolved`. If a later review reports the same point again, the
item returns to `new` with the new detail as a comment, and emits `reopened`.
This happens at most `max_reopens` times (2 by default, 0 for no limit) since
the last manual reopen. At the limit the item stays `resolved` and emits
`raised_again` once, with a comment. The session gets one line that says how often it
reopened and asks the agent to ask the user before another fix. With `quiet`
delivery the same text is the `hint` in `updates`. Later repeats are dropped, and so
are those that match a dismissed or acked item. The review counts them in `repeats`.

Each review tells the reviewer what was already raised: its open, dismissed,
acked and resolved items, the reasons for dismissals, and the titles of open
items from the session's other followers. This is at most 8 KiB. A resumed
conversation gets only what changed.

#### With `rechecks`

The next review asks the reviewer to confirm the
fix or report it still open. Each recheck records its review id, verdict,
time and detail. Confirmation leaves the item resolved and emits
`recheck_confirmed`. A still-open result typically returns it to `new`,
appends a comment and emits `reopened`. A missing verdict appears as
`pending` until the next review with fresh input.
Use `review_now` to request the check outside the automatic schedule.

After two recheck-driven reopens by default, another still-open verdict
sets `disputed`. Push or offer delivers it once with the reopen count and
asks the host to consult the user before another fix. A dispute bypasses
minimum delivery severity and never blocks Stop. Resolving it schedules
no recheck. Manually reopening it resets the count and allows rechecks
again. Set `max_reopens = 0` to disable disputes.
While `rechecks` is off, a disputed item counts as closed and is not delivered.

## Configuration

Put TOML in `$XDG_CONFIG_HOME/seguimi/config.toml` (defaulting to
`$HOME/.config/seguimi/config.toml`) or set `SEGUIMI_CONFIG` to a file.

```toml
auto_follow = false
restore = true
max_depth = 0
max_concurrent_reviews = 2
retention_days = 30

[hooks]
enabled = true

[defaults]
reviewer = "auto"
delivery = "push"
tell_user = "mention"
turn_end = true
interval_seconds = 300
idle_seconds = 300
tool_calls = 15
min_tool_calls = 3
min_gap_seconds = 300
reviews_per_hour = 12
min_severity = "medium"
max_items = 3
stop_block = false
block_severity = "high"
rechecks = false
lines_per_delivery = 3
lines_per_hook = 5
lines_per_hour = 12
capture_diff = true
initial_context_bytes = 65536
max_reopens = 2
rotate_after_input_tokens = 200000

# Optional reviewer settings
# effort = "medium"
# focus = "Error handling and regressions"
# timeout_seconds = 120

# [reviewers.claude]
# model = "claude-model-name"
# effort = "low"

# [reviewers.codex]
# model = "codex-model-name"
# effort = "medium"

```

- `restore` and `auto_follow` check for missing nearest-host registrations
  during startup and on the late timer. A held follower lease is retried
  with backoff for 60 seconds, then every 30 seconds while the server
  lives. Startup logs each skip and its outcome. When the host has several
  active registrations, startup logs the candidates and waits for a tool
  call from the session, which Codex names in the call.
- `reviewer` accepts `auto`, `other`, `claude` or `codex`. `auto` is the
  session's own provider and `other` the one it does not use. `follow` fails
  if that provider's CLI is not on PATH. An existing follower keeps its
  provider until you set `reviewer`, or adopt it for a session on the other
  provider while `reviewer` is `auto` or `other`. The follower
  and review record show the selection and its reason.
- Model, effort and timeout use tool arguments first, then the resolved
  provider's table, then `[defaults]`. A model in `[defaults]` applies to
  both providers as a fallback. Effort accepts `low`, `medium` or `high`.
  The default timeout is 120 seconds. `settings` in `followers` with
  `detail:true` shows the values in force. The follower reports the resolved
  model and effort with `model_source` and `effort_source`. Old
  `profile`, `[profiles]` and `native_args` entries are ignored, with one
  warning per key in `followers`. Other unknown keys in the file are errors.
  `follow` and `configure` reject unknown arguments and name them.
- `max_concurrent_reviews` limits processes across all followers in one
  server. Waiting reviews start their timeout and spend a budget slot when
  admitted. Each follower runs one review at a time.
- `retention_days` takes effect when a server starts. Items that were closed
  for that long are removed. Items that were open for that long become
  `expired`, which closes them. A follower that was not used for that long is
  removed, unless a server runs it.
- When the last model call exceeds `rotate_after_input_tokens` or a review
  times out, the next review starts a fresh conversation, which gets the
  whole list of what was already raised. The token threshold defaults to 200,000. Set it to 0 to disable
  token-based rotation. Timeouts still rotate the conversation. Detailed
  `followers` results show `reviewer_reviews` for the current conversation,
  `input_tokens` for the last call's context including cached tokens, and
  `output_tokens` for the review. Token counts appear when available.
- `turn_end` reacts to transcript completion or interruption. `tool_calls`
  counts calls including edits, without seguimi's own tools. A turn that only
  calls those does not start a review. The interval runs only within `idle_seconds`
  of activity. Zero disables the interval or tool-count trigger. A zero
  `reviews_per_hour` budget disables all reviews.
- `max_items` (1 to 32) limits the items kept from one review. The reviewer is
  told the limit and to put the most important first. The review counts the rest
  in `dropped`.
- `push` adds one `[seguimi]` line per undelivered item at or above
  `min_severity`. Each line tells the host to verify before acting and includes
  the kind, the follower's label and the severity if there are any, a title of up to 200 characters, and the item URI.
  The most severe items of all followers are chosen first. `lines_per_delivery` caps push lines per
  follower per prompt or post-tool hook. A follower adds none to a hook that
  already has `lines_per_hook` of them, over all followers, so a higher
  `lines_per_delivery` needs a higher `lines_per_hook` too. `lines_per_hour`
  caps a follower's lines in an hour, with those of a Stop block. One line then
  says how many items are waiting and how severe they are. Items that the session
  read with `updates` are not pushed. Inactive and foreign-owned followers can still push items.
- `label` is a short name for one follower, on one line of up to 40 characters,
  without double quotes or square brackets. Set it with `follow` or `configure`. An empty one removes
  it. It is not a setting for the configuration file.
- `stop_block` lets Stop block on up to `lines_per_hook` new or delivered items
  at or above `block_severity` when a server holds the lease for an unpaused
  follower owned by the target session. Each item blocks once, and once more
  after each reopen. The block names the `item` tool and the
  `ack`, `dismiss` and `resolve` actions.
  Continuations marked `stop_hook_active` and subagent hooks do not block.
- `offer` announces new items once and points to `updates`. `quiet`
  leaves delivery to `updates`. In every mode, a user prompt or a tool call can bring one
  status line about a follower that keeps failing, has ended or was not
  restored. With `push` and `offer` a user prompt can also bring one after the first review of a
  new follower, when back-off starts, and when the reviews or lines of the hour
  are used up. A session gets at most four status lines an hour. Severities are `low`, `medium`, `high`, and
  `critical`.
- `tell_user` sets how much the agent tells the user. Items come with one
  line about it: `never` (only when the user must decide), `mention` (in
  passing), `detailed` (a short list now and then) or `verbose`. With
  `verbose`, seguimi itself shows the user each new item in full and one line per
  review, also for reviews that found nothing, failed or were skipped. That
  text goes through the hook's `systemMessage` and is not added to the
  agent's context. It arrives with the next prompt, tool call or turn end,
  with every `delivery`. One hook shows up to 8 KiB, and the rest comes with
  the next one. Items too long for that are cut. It starts with the first
  review after `verbose` is set.
- Environment overrides use `SEGUIMI_AUTO_FOLLOW`, `SEGUIMI_RESTORE`,
  `SEGUIMI_MAX_DEPTH`, `SEGUIMI_MAX_CONCURRENT_REVIEWS`, `SEGUIMI_HOOKS_ENABLED`,
  `SEGUIMI_REVIEWER_PROVIDER` for `reviewer`, or the other uppercase settings
  names with `SEGUIMI_` prepended. Use raw strings
  for string settings and JSON for booleans and numbers. Settings
  passed to `follow` or `configure` take precedence.

## Pace

A trigger is the end of a turn, `tool_calls` tool calls or an interval. It does
not always start a review. `held` in `followers` then has the trigger, the
reason, when it happened (`since`) and, if it is known, when the wait ends
(`until`).

| `reason` | Meaning | What happens next |
| --- | --- | --- |
| `floor` | Fewer than `min_tool_calls` tool calls since the last review, and no changed files. | A later trigger reviews the work too. |
| `gap` | The last review ended less than `min_gap_seconds` ago. | One review starts when the gap ends. |
| `budget` | `reviews_per_hour` reviews ran in the last hour. | One review starts when the next is possible. |
| `failures` | The last review failed. | One review starts after the delay, or after `configure` or `resume` if the follower stopped. |
| `back_off` | Earlier reviews were rejected. | A later trigger reviews the work too. |

seguimi's own tool calls do not count. `review_now` waits only for the budget.
A restart does not reset the gap or the budget.

A review is rejected when all its items were dismissed, were repeats of closed
items, or were findings that nobody touched through two later user prompts. After
three rejected reviews in a row, the follower skips one trigger before each
review, then 2, 4, 8 and 16. An item that is acknowledged or resolved, a new
focus and `resume` end this. A review without items takes one step back. It
applies only to a follower of its own session.

## Reviewer policy

Every launch sends the prompt on stdin in the target's working directory
with a JSON Schema for the final answer. Reviewers can read and run
sandboxed commands. The fixed policy disables writes, MCP, agents and
hooks.

- Codex uses `exec` and `exec resume` with a per-launch permissions profile and
  approvals set to `never`. It ignores user config and rules, disables plugins,
  apps, hooks and `multi_agent`, and sets `agents.enabled=false`. Web search,
  image generation, browser and computer use, and goal tools are disabled.
  The profile denies writes, command network access, and the same fixed
  private paths and `.env` patterns as Claude Code.
- Claude Code uses print mode with an empty strict MCP configuration, empty
  setting sources and `dontAsk` permissions. It requires the sandbox and
  exposes Read, Glob, Grep, sandboxed Bash and StructuredOutput. The
  launcher imports up to 500 valid deny rules from user and project
  settings, and up to 500 more from a directory the session moved to. Single-slash file patterns keep their source directory. The
  launcher drops path negations and appends the fixed rules after imports.
  A file with skipped rules, invalid JSON, or more than 1 MiB produces a
  review warning. Fixed Read and sandbox rules
  deny access to credential and history files, `.env`, `.env.*`,
  `.envrc`, native transcript directories, and seguimi state and
  configuration. The launcher denies both literal and canonical forms of
  protected paths and covers both forms of the working directory in its
  write rules. Balanced parentheses work in these paths. If a path cannot
  be quoted, the follower reports the path and why the review cannot run.
  Bash permissions also deny commands starting with
  `security`, `gh auth`, and `git credential` (a prefix match, so not a
  complete barrier).
  Claude returns compact JSON and reports the model when `modelUsage` has
  one entry. The launcher caches the CLI version probe for each provider.
- The child environment uses an allowlist for operating system settings and
  certificates, plus the selected provider's sign-in and endpoint variables.
  For Claude, enabled Bedrock and Vertex routing switches admit the
  corresponding cloud credentials. The launcher supplies its own depth
  marker.

## Recursion depth

`max_depth` defaults to 0. A nested MCP server finds its launcher via
an owner-checked breadcrumb in
`<password-home>/.local/state/seguimi-runtime/` (directory 0700, files
0600). If validation fails, seguimi logs the reason and still checks the
legacy default state registry. The installed reader sees the numeric depth
in the `.json` record. Current readers also read the launcher's depth limit
from a sibling `.limit` file. The home comes from the password database. A provider running with the user's
home as its writable working directory can still write these files.

The nested server shares the launcher's state, config and depth limit.
Seguimi uses the largest of ancestry depth, `SEGUIMI_REVIEWER_DEPTH` and the
legacy `DUE_WORKER_DEPTH` marker. Servers over the limit initialize
with empty tools and resources and write no registration or breadcrumb.
Hooks skip work under reviewer ancestry or positive worker depth.

Recorded reviewer sessions skip hook delivery, automatic selection, restore and
adoption hints. A first user message that starts with the fixed head of a
reviewer prompt, or with the prompt prefix of build 0.1.0, raises follower depth to at least 1. Hooks
continue to run when only the prompt matches. With both a matching prompt and a
reviewer record, `SessionStart` skips registration. If the prompt does not match, an
interactive `SessionStart` registers the session and clears any reviewer record.
A live host registration prevents writing a reviewer record unless its
transcript starts with a reviewer prompt. To follow a recorded reviewer
deliberately, set `max_depth >= 1` as needed and pass the session ID explicitly.
These followers deliver through tools and resources only.

## Review input and local state

Each review sends the latest user ask, bounded assistant text, tool calls
and available results, the focus, and a bounded working-tree snapshot
when it changes. Known harness records and Claude Code's built-in session
commands (such as `/compact` and `/model`) leave the user ask intact.
Other slash commands count as the ask with their arguments, and pasted
HTML and XML remain user text. Calls without a result in the activity are marked still
running. A new follower starts at the latest turn boundary available in
its `initial_context_bytes` tail, which defaults to 65,536 bytes. Restart
catch-up uses a separate 512 KiB limit.
Seguimi strips `[seguimi]` hook lines and Stop reasons from the activity and
redacts common secret patterns before sending it. Shortened text is marked in
the prompt and noted in the review's `warnings`. The snapshot includes
the tracked diff against HEAD, untracked paths, and the contents of small
untracked UTF-8 text files. Files with credential names, including `.env`,
`.envrc`, private key extensions and password databases, are listed by path
only, whether they are tracked, staged or untracked. For a Claude reviewer, so are
files that its imported deny rules block. The [specification](../SPEC.md#prompt) lists every
pattern. Changes
since the last successful review that were committed in the session's worktree
are included from the HEAD reflog. Committed changes to these files are
listed the same way, and commits that touch only those files are left out. If HEAD exists without a
reflog, the review notes that committed changes are unavailable.
An unavailable diff leaves transcript review
available. Seguimi redacts the tracked diff before clipping it to the
prompt budget and omits tracked diffs that exceed the 4 MiB capture limit.

Structured replies include `findings` and `rechecks` arrays. If the provider
returns plain text, seguimi reads bare JSON and fenced
blocks with an empty info string or `json` as its first word. The last
fenced answer with a readable finding or recheck verdict wins, including
recheck-only replies. The last bare answer is the fallback. An explicit
fenced empty answer takes precedence over arrays of findings supported
only by descriptions. The `description` and `details` fields can supply
missing or null `detail`. A missing severity defaults to low, irregular
evidence is retained, and missing fingerprints come from titles.

The strict scan looks first for complete JSON and limits failures per line
and text section. It can scan past malformed fragments in prose. If there
is no strict candidate, repair tries the last JSON fence or the earliest
unclosed top-level opener of the bare answer. It can close the outer
delimiters, but drops the last array item if it would have to close a
delimiter or string inside it. The warning identifies the dropped item.
A repair must retain a readable finding or recheck verdict.

If the reply is still unreadable, seguimi can resume the reviewer once
to request valid JSON in the same budget slot. The retry uses the time remaining
in the review timeout, with a 20-second minimum, and records `retried: true`.
A pause during the first turn suppresses the retry, even after resume.
A second failure reports whether the reply lacked JSON or had a syntax
or content error.

Host registrations and follower state live under `SEGUIMI_STATE_DIR` or
`$XDG_STATE_HOME/seguimi` (default `$HOME/.local/state/seguimi`). Followers,
items and reviews are in `journal.db`, a SQLite database that needs a local disk.
Hooks skip a busy database and unreadable followers. A server start removes
closed items and unused followers after `retention_days` (default 30). Open
items then become `expired`, and are removed after the same time again. The working-tree and committed
diffs share a 32 KiB snapshot budget. Redaction covers common
secret shapes, including URL passwords, Basic authentication, password and
token command flags, and PGP private key blocks. Review prompts can still contain private project content.

### Report

The journal records each review, hook output and tool result for the report. It
holds their times, counts, sizes, IDs and the reviewed directory. When the
journal is busy, they go to `review-log.jsonl` in the state directory. When that
file is over 8 MiB, the next server that starts renames it to
`review-log.old.jsonl` and replaces the previous one.

`seguimi report [--days N] [--json]` counts all of them, for 7 days by default.
It lists the ten busiest followers and sessions, with totals for the rest.
Averages are per successful review. Tool calls before a failed one are included. An hour counts when the session has an entry
in it. Items come from the followers that still exist, so `unfollow` leaves
out theirs.

## Restart and adoption

A new server restores every follower owned by the same registered session.
The original follower id, settings, items, read cursor and pause state
carry over. Tool and resource requests attempt the startup pass while it
is pending, and a timer continues after the first 30 seconds. A missing
registration or busy lease consumes no restore attempts. `followers`
shows `leased_elsewhere` during the lease wait, including the slower
30-second polls after the first minute. After detecting a hard failure,
seguimi schedules three attempts at 1, 5 and 15 seconds. It writes a new
`restore_error` after those attempts fail. An error saved by an earlier
server can appear immediately.
An explicit `resume` or `adopt` tries again. A follower created before
SessionStart becomes session-owned when the server learns that its
target registered, provided no caller had been identified or the caller was
the target session.

With restore enabled, `resume`, `review_now`, `configure` and `pause`
can reactivate an owned inactive follower. Each live follower holds an exclusive lease.
If another server holds it, `adopt` fails immediately and reports that the
lease is held. The server releases the lease after any running review
process has stopped. On macOS and Linux, if the old server is killed during
a review, the next lease holder checks the recorded process group and
stops it if the leader still matches its recorded start time. Activation
waits up to one second for that leader to stop.

Followers owned by another session remain inactive in this server. If the
lease is free, use `followers` with `detail:true` to find the owner and `follow` with `adopt` to
take over a follower. Pass the new `session` when continuing in another
transcript. The `auto` reviewer is resolved against the new target provider.
A change of reviewer provider or working directory starts a fresh reviewer.
Earlier items retain their original session and stay out of the new
session's hook notifications and Stop decisions, until a later review reports
one again.

Set `restore = false` or `SEGUIMI_RESTORE=false` to leave activation of
existing inactive followers to explicit `resume` or `follow` with `adopt`.
With `auto_follow = true`, seguimi can still create a follower when no
matching definition exists.

Seguimi saves the transcript byte position after a successful review. If the
first review fails, it saves the position where that review started. The checkpoint
records the transcript identity, a hash of up to 4 KiB before the position,
and a hash of up to 64 KiB of the first record.
It catches up within the 512 KiB tail limit. When that skips activity, each
review's prompt and `transcript_note` until one succeeds include the skipped byte range
and count, with the saved transcript modification time when available.
Restore starts from the bounded tail after replacement, a detected rewrite,
truncation, rotation, or retargeting. An older definition without a checkpoint
starts at the current end. The next review records transcript recovery in
`transcript_note`. If the transcript disappears before checkpointing, the
review uses activity already in memory.
After a failure, the next review covers the same activity and working-tree
diff, and the failed one uses no budget slot. Timeouts, rate limits, network
errors and errors seguimi does not recognize delay automatic reviews by 5, 15
and then 60 minutes. After two errors in a row caused by sign-in, the reviewer
CLI, a missing sandbox or an unsafe path, the follower stops until `configure`,
`resume` or a successful `review_now`.
Compressed archives must be streamed to find their tail.

The next review resumes the saved native conversation when available. A
fresh reviewer after restart receives up to 50 of the newest open items
within 16 KiB, including acknowledged items, and the number omitted.
Older saved reviewer records supply the native ID, provider and working
directory. A stored native ID must be a hyphenated UUID. An invalid ID or
a provider refusal records `resume_error` and starts a fresh seeded
conversation with the rest of the review timeout, or half of it if less is left. A failed review preserves
a saved ID for the next attempt unless the conversation was rotated.
Look in `last_review` for `reviewer_start` (`resumed`, `fresh_after_restart`,
`fresh` when first opened, or `rotated`). It is null when a review timed out before
the CLI confirmed the conversation it was asked to resume. A failed native resume records
`resume_error`. Rotation records `rotation_reason` (`input_tokens` or
`timeout`).
