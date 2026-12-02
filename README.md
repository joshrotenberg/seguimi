# seguimi

seguimi attaches one or more independent resident reviewers to a Claude Code
or Codex session. The host owns a stdio MCP server for the life of the session.
Each follower reads its target's transcript and opens a Due worker on the first
review. Later reviews reuse the native conversation until it rotates. Closing
the MCP server releases its workers.

On macOS and Linux, SessionStart registers each session under the nearest
non-shell host's PID and process start time. SessionEnd removes that session's
registration. SessionStart also prunes registrations for hosts that are gone.

Codex 0.173 can run several TUI sessions through one app-server daemon.
ChatGPT desktop can also start the MCP server from the Codex configuration.
Seguimi checks the nearest host only. If exactly one session is registered
there, `follow {}` uses it. With several registrations, the error lists the
candidate session IDs, providers, working directories and registration start
times. Select one with `{"session":"SESSION_ID","provider":"codex"}`. With no
registration, find the ID in Due's SessionStart context or `due session list`.

## Build and try by hand

Build from the Due checkout. Sign in to the provider CLIs you plan to use.
The default reviewer selection falls back to the host's provider if only that
CLI is on PATH.

```sh
cargo build --offline -p seguimi
export SEGUIMI_REPO="$PWD"
export PATH="$SEGUIMI_REPO/target/debug:$PATH"
```

Run the following commands from the directory you want the host to work in.

### Claude Code

1. Start Claude Code with the bundled plugin.

   ```sh
   claude --plugin-dir "$SEGUIMI_REPO/plugin/seguimi"
   ```

2. Ask Claude to call seguimi's `follow` tool with `{}`, then give it a task
   that makes a small tracked edit. With both CLIs installed, the default
   reviewer is Codex.
3. On the next prompt, ask Claude to call `followers` and then `updates` with
   the returned follower ID. A completed review can return an empty findings
   page. Pass `detail:true` to `followers` to inspect the review reason, native reviewer session
   and any error.

### Codex

1. Add the MCP server.

   ```sh
   codex mcp add seguimi -- seguimi mcp
   ```

   The same registration can be written in the Codex configuration.

   ```toml
   [mcp_servers.seguimi]
   command = "seguimi"
   args = ["mcp"]
   ```

2. Copy the supplied hooks into your Codex home if it has no hooks file.
   If the file already exists, merge the five event groups from the example
   into its `hooks` object.

   ```sh
   mkdir -p "${CODEX_HOME:-$HOME/.codex}"
   cp -n "$SEGUIMI_REPO/plugin/seguimi/codex/hooks.json" "${CODEX_HOME:-$HOME/.codex}/hooks.json"
   codex
   ```

3. Review and trust the seguimi definitions in `/hooks`, then restart Codex so
   SessionStart runs with the trusted hook. Ask Codex to call seguimi's
   `follow` tool with `{}` and then make a small tracked edit. With both CLIs
   installed, the default reviewer is Claude Code.
4. On the next prompt, ask Codex to call `followers` and `updates` with the
   follower ID.

### Live smoke checklist

Run the following pairs in a scratch workspace. For each, complete two small
turns, reconnect the MCP server or resume the same host session, then complete
one more turn. In `followers`, look for the same follower ID and native
reviewer ID, with `reviewer_start: resumed` after reconnect.

- In Codex, use `follow {"reviewer":"claude"}` and check that Claude reviews and resumes.
- In Claude Code, use `follow {"reviewer":"codex"}` and check that Codex reviews and resumes.
- In Claude Code, use `follow {"reviewer":"claude"}` and check that the separate reviewer session loads no MCP tools.
- In Codex, use `follow {"reviewer":"codex"}` and check that a reviewer-started MCP initializes empty at `max_depth = 0`. At `max_depth = 1`, depth 1 can serve tools and depth 2 initializes empty.

All four paths pass with fake providers. The [specification](SPEC.md#status)
tracks live verification.

## MCP tools

| Tool | Arguments and behavior |
| --- | --- |
| `follow` | `{}` selects the current session. The result can suggest inactive followers in the same working directory. Pass `{"session":"SESSION_ID","provider":"codex"}` to select a session explicitly. A unique ID prefix also works. Pass `{"adopt":"FOLLOWER_ID"}` to reactivate an inactive follower under your registered session. Add `session` and optionally `provider` to retarget it. Pass per-follower settings as additional fields. |
| `followers` | Lists local live followers and inactive followers in the current session's working directory. Pass `all:true` for all stored followers. Default rows include id, state, target, focus (120 characters), finding counts, budget and last review summary. Pass `detail:true` for settings, reviewer provenance, warnings, ownership, restore and lease information, and build identity. |
| `updates` | Pass `id` and optionally `after` and `limit` (default 10). Each summary has id, event, severity, status, title and URI. Events include `new`, `reopened`, `recheck_confirmed` and `disputed`. The result includes the next cursor and a `more` count. Pass `detail:true` for detail and evidence. |
| `finding` | Pass `id` and `action`: `get`, `ack`, `dismiss`, `resolve`, `reopen` or `note`. Pass `text` for a note. For `get`, use `fields` to select fields and `max_chars` to cap long strings. Use `notes_limit` and `rechecks_limit` to include more history, or zero for none. Id and status are always included. |
| `review_now` | Pass `id` to queue a review outside the automatic schedule. A paused follower or an exhausted hourly budget rejects the request. A first manual review can use the latest existing turn. A resolution qualifies as a change until its first recheck. |
| `pause`, `resume` | Pass `id` to suspend or resume review triggers. A running review can finish while paused. |
| `configure` | Pass `id` and settings fields, for example `{"id":"FOLLOWER_ID","delivery":"quiet"}`. Reconfiguration settles an ongoing review and releases its worker. Changing the reviewer also releases an idle worker, so the next review opens a new one. |
| `unfollow` | Pass `id` to stop the follower, release its worker and remove its stored definition and findings. |

State-changing calls return the id, resulting status or state, and
`updated_at`. An implicit `follow` can also suggest adoption candidates.
Finding actions can edit an owned inactive follower's stored findings
without starting it, provided no other server holds its lease. Resolving a
finding this way leaves a pending recheck for the restored follower.

## MCP resources

`resources/list` uses the same project scope as `followers`. It lists
follower documents, their findings indexes, up to 50 of the newest live
findings, and the five schema resources. A raw MCP client can pass
`{"cursor":"all"}` to list follower documents and indexes across projects.
Specific URIs and `finding get` can read any stored finding or follower.
Tool and resource timestamps use Unix milliseconds. The store also writes
the legacy review start time in seconds for older readers.

Both `followers` and the follower resource show counts by status. `open`
excludes dismissed and resolved items. `unread` counts findings after the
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
| `seguimi://findings/{id}` | The finding ID, follower, target session, severity, title, detail, evidence, fingerprint, status, timestamps, originating review, transcript range, notes and rechecks. Evidence is free text or a list of paths with optional line numbers. |
| `seguimi://followers/{follower_id}` | Follower settings and target, reviewer and last review, state, finding counts, owner and restore information. |
| `seguimi://followers/{follower_id}/findings` | Summary index with id, severity, status, title and URI. Use `?limit=10&after=FINDING_ID` to page. |
| `seguimi://schemas/{name}` | Static schemas for `finding`, `follower`, `findings-index`, `update` and `review`. |

Read any of these with `resources/read`. Use the schema resources to
check field names before requesting detail. A finding view keeps full detail
and evidence, and the five latest notes and verdicts, with counts of earlier
entries. Use `notes_limit` and `rechecks_limit` in the tool or URI to change
these limits. Both the tool and a URI such as
`seguimi://findings/{id}?fields=title,detail&max_chars=400` support
projection and character limits. Follower projections always include
`id` and `state`. An empty query (`?` or `?fields=`) uses the default
view. Truncated text includes its original
character count. A finding's ID stays the same when it
is updated or reopened. The originating review includes reviewer provenance
and the CLI version when Due observed one. Finding timestamps and the review's
completion time are Unix milliseconds.
The transcript range uses byte offsets with an inclusive start and exclusive
end. Findings created before this format have null creation times, ranges
and review attribution when that information is unavailable.

Clients can subscribe to a URI with `resources/subscribe` and unsubscribe
with `resources/unsubscribe`, including a query string when used.
A `notifications/resources/updated` frame identifies the URI whose
requested view changed. Review completions and finding
actions update subscribers, and the server also observes delivery changes
made by hooks. When a follower is added, restored, adopted or removed, or
a review adds findings, `notifications/resources/list_changed` tells
the client to refresh discovery.

### Status and recheck

New findings start as `new`. Push delivery or a Stop block moves them to
`delivered`. An offer leaves the status unchanged. The `ack` and `dismiss`
actions set `acked` and `dismissed` and suppress hook delivery. `note`
appends timestamped text without changing the status. `reopen` returns a
finding to `new` and makes it eligible for delivery again.

`resolve` sets `resolved`. The next review asks the reviewer to confirm the
fix or report it still open. Each recheck records its review id, verdict,
time and detail. Confirmation leaves the finding resolved and emits
`recheck_confirmed`. A still-open result typically returns it to `new`,
appends a note and emits `reopened`. A missing verdict appears as
`pending` until the next review with fresh input.
Use `review_now` to request the check outside the automatic schedule.

After two recheck-driven reopens by default, another still-open verdict
sets `disputed`. Push or offer delivers it once with the reopen count and
asks the host to consult the user before another fix. A dispute bypasses
minimum delivery severity and never blocks Stop. Resolving it schedules
no recheck. Manually reopening it resets the count and allows rechecks
again. Set `max_reopens = 0` to disable disputes.

## Configuration

Put TOML in `$XDG_CONFIG_HOME/seguimi/config.toml` (defaulting to
`$HOME/.config/seguimi/config.toml`) or set `SEGUIMI_CONFIG` to a file.

```toml
auto_follow = false
restore = true
max_depth = 0

[hooks]
enabled = true

[defaults]
reviewer = "auto"
delivery = "push"
turn_end = true
interval_seconds = 300
idle_seconds = 300
tool_calls = 15
reviews_per_hour = 6
min_severity = "low"
block_severity = "high"
notes_per_delivery = 3
capture_diff = true
initial_context_bytes = 65536
max_reopens = 2
rotate_after_input_tokens = 200000

# Optional reviewer settings
# profile = "correctness"
# binary = "reviewer-cli"
# effort = "medium"
# native_args = ["-c", "approval_policy=\"never\""]
# focus = "Error handling and regressions"
# timeout_seconds = 120
# ephemeral = true  # Opt out of native reviewer history

# [reviewers.claude]
# model = "claude-model-name"
# effort = "low"

# [reviewers.codex]
# model = "codex-model-name"
# effort = "medium"

# [profiles]
# correctness = "reviewer.json"
```

- `restore` and `auto_follow` check for missing nearest-host registrations
  during startup and on the late timer. A held follower lease is retried
  with backoff for 60 seconds, then every 30 seconds while the server
  lives. Startup logs each skip and its outcome. When the host has several
  active registrations,
  startup logs the candidates. Use explicit session selection or adoption in
  that case.
- `reviewer` accepts `auto`, `claude` or `codex`. Auto uses the profile's
  provider if present. Otherwise it chooses the other provider when its
  executable is available, or falls back to the target's provider.
  `binary` in settings or a profile overrides the preferred executable.
  Due resolves the executable, and `followers` and the review record show
  the choice and its reason.
  `effort` accepts `low`, `medium` or `high`.
- Model, effort, native arguments, profile and timeout use tool arguments
  first, then the resolved provider's table, then `[defaults]`. A selected
  profile fills gaps at its own level. Use `[reviewers.claude]` and
  `[reviewers.codex]` for model names. A `[defaults]` model applies to both
  providers as a fallback. The follower reports the resolved model and
  effort with `model_source` and `effort_source`.
- `profile` selects a name in `[profiles]`. Paths are relative to the
  configuration file. Use a Due version-1 JSON request file with
  `schema_version` and optional `provider`, `binary`, `model`, `effort`, `native_args`,
  `ephemeral` and `timeout` fields. seguimi supplies the prompt and working
  directory. Set settings fields to override profile defaults. An empty
  `native_args` list clears profile arguments. The default deadline is 120
  seconds. Reviewers keep native history by default. Set `ephemeral = true`
  in reviewer settings or in the named profile to start fresh after every
  MCP restart.
- A review that exceeds `rotate_after_input_tokens` or times out causes the
  next review to release the old conversation and start a fresh one seeded
  with open findings. The token threshold defaults to 200,000. Set it to 0
  to disable token-based rotation. Timeouts still rotate the conversation.
  Detailed `followers` results show `reviewer_reviews` for the current
  conversation and the last review's reported `input_tokens` and `output_tokens`.
- Codex reviewers always use Due's managed read access. Due disables agent
  tools and each MCP server with a plain name from
  `$CODEX_HOME/config.toml` (default `$HOME/.codex/config.toml`). A plain
  name uses ASCII letters, digits, underscores or hyphens. Due logs other
  names and skips them. If the bounded configuration read fails, Due adds
  no server overrides. Managed one-shot Codex runs ignore user configuration.
  Claude uses managed read by default and strict MCP configuration even
  with native arguments. Due validates native arguments and sets
  `DUE_WORKER_DEPTH`. Seguimi hooks exit early inside workers.
- `turn_end` reacts to transcript completion or interruption. `tool_calls`
  counts calls including edits. The interval runs only within `idle_seconds`
  of activity. Zero disables the interval or tool-count trigger. A zero
  `reviews_per_hour` budget disables all reviews.
- `push` adds one `[seguimi]` line per undelivered finding at or above
  `min_severity`. Each line tells the host to verify before acting and includes
  severity, a title of up to 200 characters, and the finding URI.
  `notes_per_delivery` caps push lines per follower per prompt or post-tool
  hook. Stop can block once per event on up to five new or delivered findings
  at or above `block_severity` when a server holds the lease for an unpaused
  follower owned by the target session. The block names `finding` and the
  `ack`, `dismiss` and `resolve` actions that clear it. Inactive and
  foreign-owned followers can still push findings.
  Continuations marked `stop_hook_active` and subagent hooks do not block.
- `offer` announces new findings once and points to `updates`. `quiet`
  leaves delivery to `updates`. Severities are `low`, `medium`, `high`, and
  `critical`.
- Environment overrides use `SEGUIMI_AUTO_FOLLOW`, `SEGUIMI_RESTORE`,
  `SEGUIMI_MAX_DEPTH`, `SEGUIMI_HOOKS_ENABLED`,
  `SEGUIMI_REVIEWER_PROVIDER` for `reviewer`, or the other uppercase settings
  names with `SEGUIMI_` prepended. Use raw strings
  for string settings and JSON for booleans, numbers and arrays. Settings
  passed to `follow` or `configure` take precedence.

### Recursion depth

`max_depth` defaults to 0. A nested MCP server finds its launcher via
an owner-checked breadcrumb in
`<password-home>/.local/state/seguimi-runtime/` (directory 0700, files
0600). If validation fails, seguimi logs the reason and still checks the
legacy default state registry. The installed reader sees the numeric depth
in the `.json` record. Current readers also read the launcher's depth limit
from a sibling `.limit` file. The home comes from the password database. A provider running with the user's
home as its writable working directory can still write these files.

The nested server shares the launcher's state, config and depth limit.
Codex filters out `SEGUIMI_*` variables. Seguimi uses the larger of
ancestry depth and `DUE_WORKER_DEPTH`. Servers over the limit initialize
with empty tools and resources and write no registration or breadcrumb.
Hooks skip work under reviewer ancestry or positive worker depth.

Recorded reviewer sessions and transcripts whose first user message starts
with `[seguimi reviewer session]` and the fixed review instructions are
excluded from automatic selection, restore and adoption hints. The marker
alone is safe to paste. An interactive SessionStart can clear an old reviewer
record when the transcript lacks the full prompt prefix. To follow a reviewer
deliberately, set `max_depth >= 1` as needed and pass the session ID
explicitly. These followers deliver through tools and resources only.

## Review input and local state

Each review sends the latest user ask, bounded assistant text, tool calls
and available results, the focus, and a bounded working-tree snapshot
when it changes. Calls without a result in the activity are marked still
running. A new follower starts at the latest turn boundary available in
its `initial_context_bytes` tail, which defaults to 65,536 bytes. Restart
catch-up uses a separate 512 KiB limit.
Seguimi strips `[seguimi]` hook lines and Stop reasons from the activity and
applies Due's redaction rules before sending it. The snapshot includes
the tracked diff against HEAD, untracked paths, and the contents of small
untracked UTF-8 text files. A missing working directory or unavailable diff
leaves transcript review available. Seguimi reads bare JSON and fenced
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

If the reply is still unreadable, seguimi can ask the same reviewer once
for valid JSON in the same budget slot. The retry uses the time remaining
in the review timeout, with a 20-second minimum, and records `retried: true`.
A pause during the first turn suppresses the retry, even after resume.
A second failure reports whether the reply lacked JSON or had a syntax
or content error.

Host registrations and follower state live under `SEGUIMI_STATE_DIR` or
`$XDG_STATE_HOME/seguimi` (default `$HOME/.local/state/seguimi`). Atomic
replacement and a fixed set of reusable locks protect cursors and delivery
flags. Hooks read the follower index for the payload's session and skip busy
or unreadable records. A follower keeps up to 500 findings, evicting the
oldest dismissed or resolved findings first. The working-tree snapshot has a
32 KiB limit and omits committed-only changes. Redaction recognizes common
secret shapes. Review prompts can still contain private project content.

## Restart and adoption

A new server restores the most recently active follower for each target
owned by the same registered session. Older duplicates stay inactive.
The original follower id, settings, findings, read cursor and pause state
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
target registered.

With restore enabled, `resume`, `review_now`, `configure` and `pause`
can reactivate an owned inactive follower. If another follower is live for
the same owner and target, the error names it and points to `follow` with
`adopt` or to `unfollow`. Each live follower holds an exclusive lease.
If another server holds it, `adopt` fails immediately and reports that the
lease is held. If reviewer cleanup takes more than four seconds, seguimi
records the release time before freeing the lease, leaving one second
before the server shutdown deadline. A restored review stays queued until
15 seconds after that time before resuming the saved reviewer. Pause and
configure preserve the queued review. If the release time cannot be saved,
cleanup keeps the lease for the cooldown while the server lives.

Followers owned by another session remain inactive in this server. If the
lease is free, use `followers` to find the owner and `follow` with `adopt` to
take over a follower. Pass the new `session` when continuing in another
transcript. The `auto` reviewer is resolved against the new target provider.
A change of reviewer provider or working directory starts a fresh reviewer.
Earlier findings retain their original session and stay out of the new
session's hook notifications and Stop decisions.

Set `restore = false` or `SEGUIMI_RESTORE=false` to leave activation of
existing inactive followers to explicit `resume` or `follow` with `adopt`.
With `auto_follow = true`, seguimi can still create a follower when no
matching definition exists.

Seguimi saves the last reviewed byte, transcript identity, and a hash of
up to 4 KiB before the checkpoint. It catches up within the 512 KiB tail
limit. A replaced, rewritten, truncated, rotated, or retargeted transcript
starts from the bounded tail. An older definition without a checkpoint
starts at the current end. The next review records transcript recovery in
`transcript_note`. If the transcript disappears before checkpointing, the
review uses activity already in memory.
Compressed archives must be streamed to find their tail.

The next review resumes the saved native conversation when available. A
fresh reviewer after restart receives up to 50 of the newest open findings
within 16 KiB, including acknowledged findings, and the number omitted.
Incompatible saved worker options take the fresh path and leave the
follower and findings readable. A failed review preserves the saved
reviewer for the next attempt.
Look in `last_review` for `reviewer_start` (`resumed`, `fresh_after_restart`,
`fresh` when first opened, or `rotated`). A failed native resume records
`resume_error`. Rotation records `rotation_reason` (`input_tokens` or
`timeout`).
