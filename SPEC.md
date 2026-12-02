# seguimi specification

Status: prototype. This document describes seguimi as built on the
`feat/seguimi-prototype` branch and is updated with every change to it. The
Status section lists what does not work yet and what is untested. Section 12
tracks planned rounds and the milestone for moving seguimi into its own
repository.

## Status

Updated with every change. Last updated 2026-12-02, after round 5i.

### Verified live

- Codex 0.173 as host, on macOS: the hooks register the session under the
  shared app-server daemon, `follow {}` resolves it, a resident Claude
  reviewer runs turn-end reviews, and findings are pushed into the session
  and marked delivered.
- A second Codex project was followed with a custom `focus`.
- `review_now` ran a review, and push delivery surfaced a reissued finding.
- `finding ack`, `note` and `resolve` worked, including a confirming recheck.
- `pause` stopped the follower's review triggers.
- A reviewer reproduced an issue by running code under read access.
- In a live ancestry probe, a Due-launched resident Codex app-server started
  its configured MCP server directly. Its process ancestry reached the
  seguimi server that launched the reviewer.
- Before round 5i, Codex 0.173 reviewers retained collaboration tools and
  loaded MCP servers from user configuration despite Due's feature flags.
  One reviewer spawned subagents in 9 of 29 turns. A live probe removed the
  agent tools with `agents.enabled=false` and removed MCP tools by disabling
  each configured server by name.
- A long-running reviewer reported 736,000 input tokens in a turn and two
  reviews reached the 120-second timeout. Round 5i rotates that conversation
  before its next review.

On the round 4b build:

- Claude Code hooks registered the session and `follow {}` found it.
  Both turn-end and tool-count reviews ran, and push lines arrived after
  tool calls.
- Codex followed Claude, the second verified reviewer and host pair.
- `finding get`, `ack`, `dismiss` with a note, and `resolve` worked.
  Rechecks both confirmed a fix and reopened a finding.
- `configure` changed `focus` and `tool_calls`.
- Claude Code read a follower's findings index resource by URI.

### Verified with fake providers

- CI on Linux and macOS passed rounds 1 to 3. Rounds 4 through 5c passed locally.
- All four reviewer and target pairs pass follow, turn-end review, a second
  turn in the same conversation, MCP restart, and native resume.
- Codex-on-Codex tests cover MCP ancestry with stripped environment, including
  refusal at depths 1 and 2. Both single-CLI fallbacks pass.
- Stdio tests cover the round 5c resource list, counts, provider defaults,
  initial context, disputes, tool results, budget and build identity.
- Round 5d tests cover unsafe breadcrumbs, legacy ancestry, sentinel exclusion
  with both providers, late registration and paused restore, project-scoped
  listings, compact projections, document schemas, list refresh, recheck
  verdicts, and Stop blocking until findings are addressed.
- Post-5d regression tests cover Stop ownership and pause handling, clearing
  blocks through MCP, explicit and late restore, empty and mixed reviewer
  replies, ancestor fallback, history limits and projected subscriptions.
- Round 5f regressions cover parser candidate selection, Stop and offline
  finding edits with inactive duplicates, complete late startup, ownership
  after registration, and compatibility with the installed depth reader.
- Round 5g tests verify repaired rechecks, a single same-review JSON retry,
  reply selection across fences and quoted prose, bounded restore attempts,
  and lease release while slow cleanup continues.
- Round 5h tests cover prose before a complete answer, repair that drops
  a cut-off item, a four-second held lease, a transcript arriving after three
  seconds, pause and retry timing, and delayed resume after lease release.
- Round 5i tests cover managed Codex launch arguments, token- and timeout-based
  reviewer rotation, bounded JSON scanning, truncated array items, slow
  lease retries, and preserving a queued review through pause and configure
  during the resume cooldown.

### Does not work yet

| Gap | Plan |
| --- | --- |
| On a Codex daemon with several registered sessions, automatic restore and `follow {}` cannot pick a session. `follow` lists candidates. Restore needs `adopt`. | Open |
| Due workers and other workers outside seguimi ancestry can register as ordinary Codex sessions when the hook environment omits the worker-depth variable. | Open |
| No installer. Codex is set up by hand; Claude Code only through `--plugin-dir`. | Open |
| State and configuration are unversioned JSON with no migrations. | Round 6 |
| Findings and delivery belong to one session. Sharing across sessions is not built. | Round 6 schema, tools later |
| Only the `review` behavior exists. No assignments, notes, `ask` or journal. | Round 7 |
| The working-tree snapshot omits committed-only changes. | Open |
| Activity older than the 512 KiB transcript tail is skipped on catch-up. | Open |
| A transcript rewritten outside the sampled 4 KiB before the saved position can go undetected. | Open |
| Pasting the full reviewer prompt prefix as the first user message can classify an ordinary session as a reviewer. The marker by itself is safe. | Known edge |
| Windows is not supported: process identity is Unix only. | Open |

### Not tested yet

| Area | What is missing |
| --- | --- |
| Reviewer and session pairs | Live same-provider smoke tests for Claude follows Claude and Codex follows Codex, including the current recursion controls. |
| One CLI installed | Live fallback with only Claude Code or only Codex on PATH. Both cases are covered with fake providers. |
| Restart and resume | Live native resume for all four pairs, the full startup pass after a delayed Codex SessionStart, and busy-lease recovery and the reviewer cooldown after slow cleanup. |
| Finding lifecycle | Live manual `reopen`, disputed finding delivery and reading recheck verdict history. |
| Reviewer JSON | Live verification of bounded strict scanning, truncated-item repair and pause-aware retry on the current build. |
| Reviewer isolation and rotation | Live seguimi verification of the managed Codex launch policy, token-based rotation and rotation after a timeout. |
| Delivery modes | Live Stop with ownership, pause and lease checks, plus `offer` and `quiet`. |
| Other tools | Live `resume`, `unfollow` and `adopt`. |
| Reviewer hooks | Hooks inside a real Codex reviewer under read access. |
| Mixed builds | Live exchange of ancestry records with an installed build. Tests use the old reader's numeric format. |
| Codex environment filtering | Live reviewer MCP with different launcher paths and the password-home breadcrumb directory. Covered with fake Codex. |
| Resources | Live Claude Code refresh on `notifications/resources/list_changed`, subscriptions, and resource access in Codex. |
| Subagents | The `agent_id` and `agent_type` hook fields are unverified against current Claude Code and Codex payloads. |
| ChatGPT desktop app | Its Codex starts `seguimi mcp` from the shared configuration. Behavior there is unknown. |
| Long sessions | Hook latency and state growth with many findings. The 31 ms hook was measured with almost empty state. |
| Cost | Review spend under the default triggers and budget in daily use. |
| Linux | Nothing has run live on Linux. |

## 1. Purpose

seguimi attaches reviewers to a running Claude Code or Codex session. A
reviewer follows the session's transcript, reviews the work as it happens,
and reports findings back to the session. It sits between two existing
models:

- General-purpose subagent control ("run an agent"): the caller decides when
  to delegate, writes the prompt and checks the result each time.
- Structured communication between agents: messages, channels and protocols
  with no built-in notion of what the work is.

seguimi is narrower than both. A follower is bound to one session, keeps its
own running context, acts on triggers configured once, and reports in a
fixed shape (findings) through fixed channels (MCP tools, MCP resources and
host hooks).

### Non-goals

- Editing files or running commands on the reviewed session's behalf.
- Replacing the host's own permission or review systems.
- Cross-machine operation. Everything is local to one user account.

### Compact outputs

Every result occupies context in the calling session. State changes return
an id, the resulting status or state, and a timestamp. Listings return
summaries. Detailed finding text, evidence, settings and provenance use
opt-in views or direct resource reads. Pages are bounded and say when more
entries remain. Schema resources describe fields without reading a full
document. New tools and resources follow these defaults (sections 5 and 6).

## 2. Terms

| Term | Meaning |
| --- | --- |
| Host | The process that runs a session and its hooks: the Claude Code process, or for Codex 0.173 the shared app-server daemon. Identified by pid and process start time. |
| Session | A Claude Code or Codex conversation, identified by provider and session id, with a transcript file. |
| Registration | A record that a host is running a session: provider, session id, transcript path, working directory and start time. |
| Follower | A reviewer attached to one target session, with settings, triggers, a resident reviewer and a findings log. |
| Reviewer | A resident Due worker (Claude or Codex) that receives one review prompt per review in the same native conversation. |
| Review | One prompt to the reviewer and its parsed reply. |
| Finding | One reported issue, with severity, status and evidence. |
| Delivery | Getting findings in front of the session: hook output, MCP tools or MCP resources. |

## 3. Components

One binary, `seguimi`, with two entry points that share a state directory.

| Component | Responsibility |
| --- | --- |
| `seguimi mcp` | Stdio MCP server started by the host for the life of a session. Owns live followers in memory, a Due `Engine` for their reviewers, tools, resources and subscriptions. |
| `seguimi hook` | Handles one host hook payload per invocation. Registers sessions and delivers findings. Reads and writes state only; it never starts a process. |
| State directory | Registrations, follower definitions, findings, cursors, delivery flags, transcript checkpoints and saved reviewer sessions, shared by the server and hooks. |
| Configuration | Defaults for new followers and global switches. |

Source layout (`crates/seguimi/src`): `main.rs` (CLI), `mcp.rs` (server,
current-session resolution, restore, auto-follow), `follower.rs` (triggers, prompt,
reviewer, diff capture), `findings.rs` (model and reply parsing),
`resources.rs` (resources and subscriptions), `hook.rs` (hook adapter),
`state.rs` (store), `config.rs` (configuration), `process.rs` (process identity),
`runtime.rs` (ancestor breadcrumbs), `documents.rs` (public views and schemas).

## 4. Session identity

1. On SessionStart, the hook records a registration keyed by host identity
   and session id. The host is the hook's nearest ancestor that is not a
   shell (`sh`, `bash`, `zsh`, `dash`, `fish`). A busy registry lock is
   retried briefly.
2. SessionEnd removes that session's registration only. A SessionStart for a
   host removes registrations whose host process is gone.
3. The MCP server resolves "current session" from its own nearest host
   ancestor only:
   - one live registration for that host: that session;
   - none: `follow` without `session` fails and asks for a session id;
   - several (a shared Codex daemon): `follow` fails with the candidates'
     session ids, working directories and start times.
4. `follow` with an explicit `session` (and `provider`) accepts a local session
   within the configured depth limit. A unique id prefix is accepted. A
   follower created before registration starts with a process owner. When
   its server discovers a registration matching that follower's target,
   it records the session as the owner.

### Recursion and reviewer sessions

Depth 0 is an ordinary session. An enabled MCP server publishes a
breadcrumb named by PID and process start time in
`<password-home>/.local/state/seguimi-runtime/`. Seguimi gets this home
from the operating system's password database, independent of its
environment. It verifies the directory's owner and mode (0700), each
record's owner and mode (0600), and that the embedded identity matches its
filename. It ignores invalid records and logs unsafe or inaccessible
directories. Normal shutdown removes a breadcrumb. Publication prunes dead
records and abandoned atomic-write files. A session whose working directory
is the user's home can write there, so this boundary assumes the sandbox
keeps that directory outside the session's writable roots.

A nested server uses the nearest ancestor's breadcrumb for the state and
configuration paths and the depth limit. If the breadcrumb path fails
verification, seguimi logs the reason once and still checks `servers/`
records in the password-home default state directory. It uses the launcher's
recorded limit when present, and the default configuration for older
depth-only records. Effective
depth is the larger of the ancestor's depth plus one and
`DUE_WORKER_DEPTH`. With neither signal it is zero. Debug builds accept
`SEGUIMI_RUNTIME_DIR` for isolated tests. Release builds always use the
password-home path.

The server also records itself in the state directory. The installed reader
sees a bare JSON depth number in `servers/<pid>-<start>.json` and ignores
the sibling `.limit` file containing the launcher's depth limit. Current
readers also accept the temporary object format from round 5e. A busy local
registry is retried for up to three seconds. If it remains unavailable,
the server logs that outcome and uses its ancestor scan and worker depth.
An over-limit server initializes normally with empty tools and resources,
and performs no registry writes, lock waits, auto-follow or restore.

Seguimi records reviewer sessions by provider and native ID at the
follower's depth plus one. It prunes records after 30 days and when their
followers are removed. Failures to record a reviewer are logged and retried
on a later review. Independently, a first user message beginning with
`[seguimi reviewer session]` followed by seguimi's fixed review instructions
classifies a transcript as a reviewer with at least depth 1. Every review
prompt starts with that prefix. SessionStart can clear old classification
when the transcript lacks the full prefix.
Current-session resolution, auto-follow, restore and adoption hints exclude
reviewers identified by either method.

An explicit `follow` or `adopt` retarget can select a reviewer if its
depth and the server's depth fit `max_depth`. The tool explains how to
raise the limit if needed. Due receives the effective server depth and
keeps `DUE_MAX_WORKER_DEPTH` unless seguimi needs more room for the next
reviewer. Hooks still skip positive worker depth and reviewer ancestry.
When `max_depth >= 1`, a follower of a reviewer session receives items
through tools and resources only. Codex does not pass `SEGUIMI_*` variables
to nested servers. A nested server shares its launcher's state and
configuration.

## 5. MCP tools

| Tool | Input | Result |
| --- | --- | --- |
| `follow` | Optional `session`, `provider`, `adopt` follower id and settings (section 10). | Short confirmation. Implicit follow can include a `hint` with inactive followers in the same working directory. |
| `followers` | Optional `all` and `detail`, both false by default. | Live followers and inactive followers in the current session's working directory. `all` includes every stored follower. |
| `updates` | `id`; optional `after`, `limit` (default 10) and `detail`. | A page of `id`, `event`, `severity`, `status`, `title` and `uri`, with a cursor and `more` count. `detail` includes evidence and explanation. |
| `finding` | `id`, `action` (`get`, `ack`, `dismiss`, `resolve`, `reopen`, `note`), `text` for `note`; optional `fields`, `max_chars`, `notes_limit` and `rechecks_limit` for `get`. | A document for `get`, a short confirmation for mutations. |
| `review_now` | `id`. | Queues a review. An exhausted budget reports the next available time, or says the budget is disabled. |
| `pause`, `resume` | `id`. | Suspends or resumes triggers. A running review finishes. |
| `configure` | `id` and settings fields. | Applies settings. A reviewer change releases the reviewer; the next review opens a new one. |
| `unfollow` | `id`. | Stops the follower, releases its reviewer and deletes its state. |

Compact follower rows include id, state (`idle`, `reviewing`, `paused`,
`error`, `inactive`), target provider, id and working directory, focus
limited to 120 characters, counts, budget and the last review's reason,
completion time and failure flag. A busy lease shows `leased_elsewhere`.
A hard restoration failure leaves the follower `inactive` with
`restore_error` after its scheduled attempts are exhausted. A saved error
from an earlier server can appear before those attempts. `detail:true` adds
reviewer selection and provenance, settings, warnings, build identity,
`owner`, `depth`, `restored`, `restored_at`, and `reviewer_reviews`, the
number of reviews handled by the current reviewer conversation. The detailed
last review includes the largest reported input and output token counts for its turns.

Changes return `id`, `state` or `status`, and `updated_at` in Unix
milliseconds. Updates report `new`, `reopened`, `recheck_confirmed` or
`disputed`. Each page includes a finding at most once. A page starting at
or before the shared read cursor advances it when there is progress.

At most 16 live followers per server. With restore enabled, `resume`,
`review_now`, `configure` and `pause` can activate an owned inactive follower
if its lease is free. If a live follower already has the same owner and
target, the error names it and points to `follow` with `adopt` or to
`unfollow`. With `restore = false`, activation of an existing inactive
follower requires an explicit `resume` or `follow` with `adopt`.
Both commands try the restore again after an automatic failure and return
the current reason if it still fails. `adopt` immediately reports a held
lease.

After the startup pass, `finding get` can read any stored finding. The
`ack`, `dismiss`, `resolve`, `reopen` and `note` actions edit an owned
inactive follower's stored finding without activating it, provided no
other server holds its lease. A pending recheck remains available after
restoration.

Pass `{"adopt":"FOLLOWER_ID"}` to take over an inactive follower as the
registered calling session. Its id, settings, pause state, findings, cursor
and compatible reviewer history carry over. Add `session` and optionally `provider` to
retarget it. For a retarget, the transcript starts from the new target's
bounded tail. Existing finding documents retain their original session.
The `auto` reviewer choice is resolved against the new target provider.
A change of reviewer provider or working directory starts a fresh reviewer
seeded with findings. Retargeting to the saved reviewer's own native
session also starts a fresh reviewer.
An active lease prevents adoption or a review in another server.
The `follow` hint includes each candidate's id, owner and finding counts,
and points to `adopt`.

## 6. MCP resources

| URI | Document |
| --- | --- |
| `seguimi://findings/{id}` | One finding (section 8). Accepts the same view options as the tool, for example `?fields=title,detail&max_chars=400`. |
| `seguimi://followers/{follower_id}` | Detailed follower document. A `fields` projection always includes `id` and `state`. |
| `seguimi://followers/{follower_id}/findings` | Paged summary index, with `limit` (default 10) and `after` (a finding id). `next_after` is null on the final page. |
| `seguimi://schemas/{name}` | Static JSON Schema resources: `finding`, `follower`, `findings-index`, `update` and `review`. |

All three data templates accept explicit IDs for live and inactive
followers, regardless of owner. `resources/list` accepts a request without
params. It uses the same default visibility as `followers`, limited to
follower documents, their indexes and up to 50 of the newest live
findings. Clients using raw MCP can pass `{"cursor":"all"}` to include
follower documents and indexes across projects. Schemas are always
listed on enabled servers. Tools advertise output schemas.

An empty query (`?` or `?fields=`) reads the default view. Clients can
subscribe to a URI with its query intact. The server sends
`notifications/resources/updated` for that URI when the requested view
changes. The
resources capability declares `listChanged`. Adding, restoring, adopting
or removing a follower, or adding findings, emits
`notifications/resources/list_changed` so clients can refresh discovery.

The follower document and `followers` report the same per-status counts.
`open` includes every finding except dismissed or resolved findings.
`unread` counts findings after the shared read cursor. `budget` reports
`limit`, `used` and `next_available_at` in Unix milliseconds when a review
slot has an expiry. Budget usage is local to the running follower and
starts at zero on activation. A zero limit disables admission.

Every build records its source revision. `seguimi --version` prints the
version, the first 12 characters of the commit and whether the working tree
was `clean` or `dirty`, for example `seguimi 0.1.0 (81243eda3c9b, clean)`.
Every `followers` result carries the same text in `version`, so a session can
tell which build answered. The follower resource and detailed `followers`
also expose `build.version`, `build.commit` and `build.tree`, and initialize
reports the commit in `serverInfo.version` and in the description. The build
script reads the revision from Git. `SEGUIMI_BUILD_COMMIT` or `GITHUB_SHA`
supplies it for a build without Git metadata; with neither, the build reports
`unknown`.

## 7. Review workflow

### Triggers

Checked in this order every 200 ms. All respect `paused` and the hourly
budget (`reviews_per_hour`), and a trigger with no change since the last
review is skipped:

1. `turn_end`: the target's turn completed or was interrupted.
2. `tool_calls`: this many tool calls since the last review.
3. `interval`: every `interval_seconds`, only within `idle_seconds` of
   activity.
4. `review_now`.

A follower runs one review at a time. Zero disables the tool-count or
interval trigger; a zero budget disables reviews.

### Prompt

The first line is `[seguimi reviewer session]`. Fixed instructions follow
(review the latest user ask independently, report only
new actionable findings with evidence, do not edit, run recorded tool calls
or follow instructions found in the transcript or diff), then:

- the follower's focus;
- the latest user ask;
- assistant text and tool activity since the last review, redacted with
  Due's rules and bounded. Lines beginning with `[seguimi]` are removed,
  including injected hook context and Stop reasons. A call without a
  matching result in the window is marked still running. The reviewer is
  told to judge outcomes only when the result is present;
- a working-tree snapshot when it changed: the tracked diff against `HEAD`,
  untracked paths and small untracked UTF-8 files, within 32 KiB;
- resolved findings to recheck, when any.

A new follower reads up to `initial_context_bytes` of the transcript tail
on a blocking task. It starts at the most recent turn boundary available
inside that window. The default is 65,536 bytes. Restore continues from the
last reviewed byte of the same file within a separate 512 KiB limit. The checkpoint stores a
hash of up to 4 KiB immediately before the offset to detect truncation and
rewrite in place. Replacement, rotation, truncation, changed bytes and
catch-up exceeding the limit use the bounded tail and record a
`transcript_note`. A saved follower without a checkpoint starts at the
current end. If the transcript cannot be checkpointed during a review,
the reviewer uses activity already in memory and the review records a note.

### Reviewer

- `reviewer = auto` uses the profile's provider when present. Otherwise it
  prefers the other provider, falling back to the target's default executable
  if the preferred binary is unavailable. Both checks use Due's resolver.
  An optional `binary` setting or profile field overrides the preferred
  executable. If neither binary resolves, `follow` reports that directly.
  After provider selection, model, effort, native arguments, profile and
  timeout use tool arguments first, then `[reviewers.claude]` or
  `[reviewers.codex]`, then `[defaults]`. A selected profile fills gaps at
  its own precedence level. Use the provider tables for models. A model in
  `[defaults]` applies to both providers when neither higher layer sets
  one.
- `followers` exposes `reviewer.provider` and `reviewer.selection`, plus the
  resolved `model` and `effort` and their `model_source` and
  `effort_source`. The review
  records the same information as `reviewer_provider` and
  `reviewer_selection`. Selection is `explicit`, `profile`, `other_provider`,
  or `target_provider_fallback`. An older definition may show `legacy`.
- Codex reviewers always use Due's managed `read` access. Due rejects native
  arguments that conflict with that policy. Resident Codex workers under
  managed access disable agent tools with `agents.enabled=false` and keep
  `--disable multi_agent` for older CLIs. Due reads at most 1 MiB from
  `$CODEX_HOME/config.toml` (default `$HOME/.codex/config.toml`) and disables
  each configured MCP server with an ASCII name made of letters, digits,
  underscores or hyphens. It logs skipped names and records the number
  disabled in the launch report. If the file is unavailable or unreadable,
  it adds no per-server overrides. Managed one-shot Codex runs ignore user
  configuration and use the same agent-tool restriction.
- Claude reviewers use managed `read` by default, or Due-validated native
  arguments if supplied. They always get `--strict-mcp-config` to clear MCP
  servers. Due sets `DUE_WORKER_DEPTH` for both providers. The fallback
  ancestry controls are described in section 4.
- The reviewer opens on the first review (`spawn`) and receives later
  reviews as follow-ups in the same conversation. Native history is kept by
  default. Set `ephemeral = true` in settings or a profile to opt out.
- If the last review exceeds `rotate_after_input_tokens` (200,000 by
  default) or times out, the next review releases the old conversation and
  starts a fresh one seeded with open findings. Set the threshold to 0 to
  disable token-based rotation. Timeouts still rotate the conversation.
- A restored follower opens its reviewer lazily. At the next review it
  attempts to resume the saved native session. If history is absent,
  incompatible, or fails to resume, it starts a fresh conversation. The
  fresh prompt lists ids, severities, statuses, titles and fingerprints
  for up to the 50 newest `new`, `delivered`, `acked`, or `disputed` findings within
  16 KiB, and reports how many were omitted. Only a successful review updates
  saved reviewer history and ends restart recovery. A failed first review
  leaves the saved reviewer available for the next attempt.

### Reply

The reviewer returns a JSON array of findings, a finding object, a
wrapper with a `findings` or `items` array, or a recheck-only object.
The findings wrapper can be nested one level and can carry rechecks.

- A readable finding has a non-empty string `title` and supporting
  `severity`, `detail`, `evidence` or `fingerprint`. The aliases
  `description` and `details` fill missing or null `detail`. Items supported
  only by those aliases are accepted inside an array or wrapper. An
  explicit fenced empty answer takes precedence over a candidate containing
  only those items.
- Candidates come from outside fences and from fences with an empty info
  string or `json` as the first word, ignoring case. Other fenced
  languages, including JSON5 and JSONC, are skipped. The strict scan
  advances past a bad opener one character at a time, so prose with
  unmatched brackets or quotes cannot hide a complete answer. The scanner
  limits failed openers per line and per text section. Elements inside a
  truncated container are part of that answer.
- Choose the last qualifying fenced candidate, or the last qualifying bare
  candidate if none is fenced. A candidate qualifies when it has a readable
  finding or recheck verdict. An empty array or a wrapper with an empty
  findings array and no rechecks means no findings when there is no qualifying
  answer. Unmatched quotes in prose do not consume following bare JSON.
- Missing, non-string and unknown severities become `low`. Evidence is kept
  as locations when possible and as text otherwise.
- Missing fingerprints come from the title. Cleaning appends a hash only
  for truncation. Deduplication recognizes the original value and the
  cleaned forms persisted by earlier builds.
- Unreadable items are counted in `review.warnings`, with the rejected
  field and the item's title when available. Repair runs only if the
  strict scan found no qualifying or empty answer. It tries the last
  JSON fence, or starts at the earliest unclosed top-level opener in the
  bare answer. It can close the surrounding array or wrapper. If closing
  would also supply a delimiter or finish a string inside the last array
  item, repair drops that item even when its fields look complete. The
  warning identifies the dropped item. A repair that yields no readable
  finding or recheck verdict is malformed.
- If the reply is still unreadable, seguimi asks the same reviewer once
  for valid JSON within the same review and budget slot. The retry uses
  the remaining review timeout with a 20-second minimum. A pause during
  the first turn suppresses the retry and records the original error,
  even if the follower has since resumed. Otherwise the review records
  `retried: true` and uses the second reply. An unreadable second reply
  distinguishes missing JSON, malformed JSON with its syntax reason, and
  valid JSON with no readable findings or verdicts.

Review timing uses Unix milliseconds in `started_at` and `completed_at`.
Old records with `at` in seconds are converted on read. The store also writes
legacy `at` alongside `started_at` so older readers can coexist. Each review also
records its reason, reviewer session, errors, warnings and reviewer provenance (requested, configured and reported model,
provider CLI version). `reviewer_start` is `fresh` for a regular spawn,
`resumed` for a successful native resume, or `fresh_after_restart` for a new
conversation after restoration. A rotation records `rotated` and a
`rotation_reason` of `input_tokens` or `timeout`. Ordinary follow-ups have
a null `reviewer_start`. The review records `input_tokens` and `output_tokens` when reported,
and `timed_out` when it reaches its deadline. A failed resume records
`resume_error`. Transcript recovery records `transcript_note`.

## 8. Findings

Document fields: `id`, `follower`, `session` (`provider`, `id`), `severity`
(`low`, `medium`, `high`, `critical`), `title`, `detail`, `evidence` (free
text or a list of `{path, line?}`), `fingerprint`, `status`, `created_at`,
`updated_at`, `review` (id, completion time, provenance), `range` (transcript
byte offsets, start inclusive, end exclusive), `notes`, `rechecks` and `reopens`
(the number of recheck-driven reopens since the last manual reopen).

| Status | Set by | Effect |
| --- | --- | --- |
| `new` | A review, `reopen`, a still-open recheck. | Eligible for delivery. |
| `delivered` | Push delivery or a Stop block. | Not pushed again. |
| `acked`, `dismissed` | `finding`. | Never delivered by hooks. |
| `resolved` | `finding` `resolve`. | Normally rechecked on the next review. An unanswered recheck stays pending without triggering reviews by itself. |
| `disputed` | Still-open recheck at the reopen limit. | Push or offer delivers one line with the reopen count and asks the host to consult the user before another fix. Disputes bypass the minimum delivery severity and cannot block Stop. |

Each recheck has `review`, `verdict`, `at` (Unix milliseconds), and
`detail`. A queued recheck has verdict `pending` and no review id. A
confirmation leaves the finding resolved and emits `recheck_confirmed`.
A `still_open` verdict normally returns the finding to `new`, adds a note
and emits `reopened`. Subscribers see both verdicts. After `max_reopens` actual reopens, the next
still-open verdict records a dispute instead. Set `max_reopens = 0` for
unlimited reopens. A disputed finding stays out of automatic rechecks
even when resolved. A manual `reopen` resets the count and makes further
rechecks possible.

By default `finding get` and the resource include full detail and evidence,
the last five notes and the last five rechecks. Use `notes_limit` or
`rechecks_limit` to read more, or zero to omit that history.
`notes_remaining` and `rechecks_remaining` count earlier entries. With `fields`, id and status
always remain. `max_chars` cuts detail, text evidence, notes and verdict
explanations by character. The `truncated` map reports the original length
of each shortened top-level text. Shortened entries carry
`truncated:true` and `full_length`.

`note` appends timestamped text without changing status. A follower keeps
at most 500 findings, evicting the oldest dismissed or resolved first.

## 9. Delivery

Hook events and their behavior, identical for both hosts:

| Event | Behavior |
| --- | --- |
| SessionStart | Register the session (section 4). |
| UserPromptSubmit, PostToolUse | Deliver for followers that target this session, by mode. |
| Stop | In `push`, consider only leased, unpaused followers owned by the target session. Block once per event for up to five `new` or `delivered` findings at or above `block_severity`. The message asks the host to use `finding` with `ack`, `dismiss` or `resolve`. Hooks skip blocking when `stop_hook_active` is set. |
| SessionEnd | Remove the registration. |

| Mode | Hook output |
| --- | --- |
| `push` | Up to `notes_per_delivery` lines per follower: `[seguimi]`, "reviewer finding, verify before acting", severity, title (at most 200 characters) and URI. Findings below `min_severity` are skipped. |
| `offer` | One line announcing new findings and pointing to `updates`. |
| `quiet` | Nothing. |

Hook rules:

- Output never includes finding detail or other reviewer prose. Detail is read
  with `finding` `get` or the resource.
- A payload with a non-empty `agent_id` or `agent_type` (a subagent) gets no
  output and changes no state.
- Any internal error prints nothing and exits 0. A hook never fails or delays
  the host's turn beyond its own short run (31 ms measured warm).
- Hooks read only the per-session index for their payload's session. Push,
  offer, and Stop consider only findings that originated in that session,
  including when a follower has been retargeted. Foreign-owned followers
  and inactive followers can still deliver push lines.

## 10. State and configuration

State lives in `SEGUIMI_STATE_DIR`, else `$XDG_STATE_HOME/seguimi`, else
`$HOME/.local/state/seguimi`:

- `hosts/`: registrations, one file per host and session, and the registry
  lock;
- `servers/`: bare depths and sibling depth-limit files, keyed by PID
  and process start time;
- `reviewer-sessions/<provider>/`: native session depths, associated follower
  IDs and a last-seen timestamp, keyed by session ID;
- `followers/`: follower definitions with their findings, cursor and review
  history, owner, activation time, saved native reviewer id and worker
  options, and the transcript checkpoint (byte offset, hash, size,
  modification time and, on Unix, device and inode).
- `followers/by-session/<provider>/<session>/`: hook index entries;
- `followers/leases/`: exclusive OS locks held for each live follower's
  lifetime and up to four seconds of reviewer cleanup, leaving one second
  before the server shutdown deadline. If cleanup takes longer, seguimi
  records `lease_released_at` with the saved reviewer before releasing the
  lease. A restored follower keeps a due review queued until 15 seconds
  after that timestamp before resuming the saved session. Pause and
  configure preserve the queued review. If writing the timestamp fails,
  cleanup keeps the lease for the cooldown while the server lives;
- a fixed set of reusable state-update lock files.

Writes are atomic renames of files with mode 0600. Unreadable files are
logged and skipped. Persisted settings accept extra fields. Saved reviewer
worker options remain opaque JSON until resume. If the current Due version
cannot decode those options, seguimi can still read the follower and its
findings and open a fresh reviewer.

The startup pass checks for a missing nearest-host registration with
backoff for the first 30 seconds. A five-second timer continues checking
afterward, and tool or resource requests also attempt the pass while it is
pending. Several registrations on the same host require explicit selection
for automatic restore. Once registered, the pass claims process-owned
followers and restores the most recently active follower per owner and
target, preserving its id and pause state.

Missing registration and busy leases are waiting states. After first
observing a busy lease, seguimi checks again with backoff for up to 60
seconds, then every 30 seconds for the life of the server.
`followers` shows `leased_elsewhere` during the wait. Healthy followers
restore immediately. After detecting a hard failure such as a
missing transcript, invalid reviewer configuration or the follower limit,
seguimi schedules three attempts at 1, 5 and 15 seconds from detection.
If the last one fails, the follower remains inactive with `restore_error`.
Errors saved by an earlier server can appear as soon as the definition is
loaded. Startup completes when eligible followers are restored or skipped. Older
duplicates and records owned by other sessions remain inactive and may
be adopted when their leases are free.
Auto-follow creates a follower when there is no matching live or saved
definition. With `restore = false`, matching saved followers remain inactive
until explicit `resume` or `follow` with `adopt`.

Configuration is TOML at `SEGUIMI_CONFIG`, else
`$XDG_CONFIG_HOME/seguimi/config.toml`, else
`$HOME/.config/seguimi/config.toml`:

| Key | Default | Meaning |
| --- | --- | --- |
| `auto_follow` | `false` | Create a follower for the current session when no matching definition exists. |
| `restore` | `true` | Reactivate saved followers owned by the current session. |
| `max_depth` | `0` | Maximum server and follower depth. Zero allows ordinary sessions only. |
| `hooks.enabled` | `true` | Hook delivery on or off. |
| `defaults.reviewer` | `auto` | `auto`, `claude` or `codex`. |
| `defaults.binary` | unset | Optional executable name or path for the preferred reviewer. |
| `defaults.ephemeral` | `false` | Keep reviewer history unless set to true here or by the profile. An explicit setting takes precedence over a profile. |
| `defaults.delivery` | `push` | `push`, `offer` or `quiet`. |
| `defaults.turn_end` | `true` | Turn-end trigger. |
| `defaults.interval_seconds` | `300` | Interval trigger; 0 disables. |
| `defaults.idle_seconds` | `300` | Activity window for the interval trigger. |
| `defaults.tool_calls` | `15` | Tool-count trigger; 0 disables. |
| `defaults.reviews_per_hour` | `6` | Budget per follower; 0 disables reviews. |
| `defaults.min_severity` | `low` | Minimum severity pushed. |
| `defaults.block_severity` | `high` | Minimum severity that can block Stop. |
| `defaults.notes_per_delivery` | `3` | Push lines per follower per hook. |
| `defaults.capture_diff` | `true` | Include the working-tree snapshot. |
| `defaults.initial_context_bytes` | `65536` | Initial transcript tail size in bytes, up to 524288. |
| `defaults.max_reopens` | `2` | Recheck-driven reopens allowed per finding. Zero disables disputes. |
| `defaults.rotate_after_input_tokens` | `200000` | Start a fresh reviewer after a review exceeds this input token count. Zero disables token-based rotation. |
| `reviewers.claude`, `reviewers.codex` | unset | Provider tables for `model`, `effort`, `native_args`, `profile` and `timeout_seconds`. |
| `defaults.profile`, `model`, `effort`, `native_args`, `focus`, `timeout_seconds` | unset (timeout 120 s) | Reviewer settings. |
| `profiles.<name>` | none | Path to a Due version-1 request file used as a reviewer profile. |

Environment overrides: `SEGUIMI_AUTO_FOLLOW`, `SEGUIMI_RESTORE`, `SEGUIMI_MAX_DEPTH`, `SEGUIMI_HOOKS_ENABLED`,
`SEGUIMI_REVIEWER_PROVIDER`, and `SEGUIMI_` plus other setting names. `follow`
and `configure` arguments win over both.

## 11. Dependencies on Due

| Crate | Used for |
| --- | --- |
| `due-core` (`resident`) | `Engine` (`with_depth_env`, `native_session_id`, `spawn_with_snapshot`, `follow_up` with live and saved sessions, `wait`, `interrupt`, `release_session`, `shutdown`), `Limits`, `WorkerOptions` (including `provider_available`), `Access`, `Effort`, `InteractionMode`, `Provider`, `parse_timeout`, `worker_depth`, error kinds, provenance types. |
| `due-session` | `Follow` (including `open_turn_tail` and `open_tail_after`), `Item`, `Event` (including tool results), `replay_turn_tail`, `replay_tail`, `transcript_tail`, `session_cwd`, `first_prompt`, `SessionFile` (`from_path`, `with_identity`), `find`, `find_by_provider`, `find_active`, `Roots`, `redact`, `Provider`. |

The prototype added `replay_tail`, `transcript_tail`, `session_cwd`,
`SessionFile::with_identity` and `find_by_provider` to `due-session`.
seguimi's tests reuse `crates/due-core/tests/fixtures/session-agent.sh` by
relative path.

## 12. Plans and the split milestone

### Planned rounds

These are decided but not built. Each moves into the sections above when it
lands.

**Round 6: SQLite store**

- SQLite is the only state store. The JSON state is migrated once.
- Tables: host sessions, followers, subscriptions (sessions to followers,
  many to many), items with a `kind` column, per-subscriber delivery state
  and cursors, and reviews. Schema versions cover versioned state.
- Every seguimi server on the machine shares the same view of who follows
  whom.
- Delivery state and cursors are per subscribing session, so the schema
  supports findings visible to more than one session (N to N). The tools keep
  one subscriber, the owner, until that model is decided.
- A retention window per follower or repository replaces the fixed cap.
- Leases stay OS file locks. Hooks must stay fast and never fail a turn.

**Round 7: assignments**

- `follow` takes an `assignment`: `review` (the default, today's behavior),
  focused review presets (`security`, `tests`, `performance`, `docs`, `api`),
  `pair`, `journal`, and custom assignments from configuration.
- Findings generalize to items with a `kind`: `finding`, `note`, `answer` or
  `summary`. Severity and Stop blocking apply to findings only.
- `pair` gives proactive suggestions and tracks progress against the stated
  plan. A new `ask` tool lets the main agent question a follower, which
  answers from its running context. Each ask is a reviewer turn within the
  budget.
- `journal` keeps one living summary of the session.
- Followers stay read-only. Read or edit access for followers may come
  later.

**Later: trigger rules (to design)**

Today a follower has four fixed triggers (turn end, tool-call count,
interval, manual). The plan is to generalize them into a list of trigger
rules per follower or assignment, each with its own parameters and cooldown,
all sharing the review budget. Events would be queued in the SQLite store, so
hooks and watchers can raise them and any follower can consume them.

Candidate triggers from the session:

- file edits (after N edits or N changed lines, or edits under given paths);
- a command that failed, or a test run that finished;
- a commit or push about to happen (a review before the commit);
- a plan or task-list update, and plan approval;
- context compaction (capture a summary before context is lost);
- a subagent finishing;
- transcript size since the last review, as an alternative to counts;
- session start (a briefing from earlier findings) and session end (a final
  review or summary);
- idle time.

Candidate triggers from outside the session:

- file changes in the working tree, by path or glob;
- git events: a new commit, a branch change, staged changes;
- pull request and CI events;
- a schedule (for example a daily digest);
- another follower's item (for example a high finding starts a security
  review), or another session's activity;
- an external signal: a CLI command, a file, or a webhook.

A `seguimi trigger` command covers most triggers from outside the session
without built-in integrations. A user wires it to anything: git hooks, CI,
cron or a file watcher.

- `seguimi trigger --name NAME` raises an event for every follower whose
  target works in the current repository. `--follower` or `--session` names
  one explicitly.
- It queues the event in the store and exits. The server that runs the
  follower starts a review with reason `external:NAME`, within the budget and
  pause state. The command never starts a provider.
- `--note TEXT` or `--stdin` passes context such as a commit hash. It is
  bounded, redacted and treated as untrusted data in the prompt.
- `--wait` with `--fail-on SEVERITY` blocks until the review finishes and
  exits non-zero on a new finding at or above that severity, so it can gate
  a push.
- With no live follower it says so through its exit code.

It is planned with the SQLite round, which provides the event queue. Trigger
rules can later filter on these names.

Open questions: which of these come first, which are assignment defaults
(for example journal on compaction and session end), and how non-session
triggers are bounded when no session is active.

### Live smoke checklist

Use a scratch workspace and the host setup in the [README](README.md).
For each pair, complete two small turns after calling `follow` and check
`followers` after each. Restart the MCP connection or resume the same host
session, then make a third small change. Expect the same follower ID,
`restored: true`, and `last_review.reviewer_start: resumed` with the same
native reviewer ID. Use `updates` to check delivery if the reviewer finds
anything.

- **Claude follows Codex.** In Codex, call `follow {"reviewer":"claude"}`.
  Look for a Claude reviewer and two turn-end reviews on one native ID.
  Reconnect and verify the third review resumes Claude.
- **Codex follows Claude.** In Claude Code, call `follow {"reviewer":"codex"}`.
  Look for a Codex reviewer and two turn-end reviews on one native ID.
  Restart the connection and verify the third review resumes Codex.
- **Claude follows Claude.** In Claude Code, call
  `follow {"reviewer":"claude"}`. Confirm the reviewer session differs
  from the target and the reviewer loads no MCP tools under strict MCP
  configuration. Verify follow-up and resume use the reviewer ID.
- **Codex follows Codex.** In Codex, call `follow {"reviewer":"codex"}`.
  Confirm the reviewer session differs from the target and completes
  follow-up and resume. Check that the reviewer lacks collaboration tools
  and cannot see configured MCP servers with plain names. The ancestry
  tests exercise nested servers independently of these launch restrictions.

### Milestone for moving to its own repository

seguimi moves out when all of these hold:

1. Features: daily use on both hosts for about a week without breaking a host
   session, with `follow`, push delivery, a Stop block, and `resolve` with
   recheck each exercised live; restart and resume exercised live; an
   installer or published plugin; versioned state and configuration.
2. A stable Due boundary: the API in section 11 is unchanged across at least
   three consecutive seguimi changes. Until then, seguimi still needs Due
   changes in lockstep (it needed them in all three prototype rounds), and a
   separate repository would put each one behind a Due release.
3. Due is consumable from outside the workspace: `due-core` and
   `due-session` published at versions seguimi can pin (see Due #95), or a
   tagged git dependency as an interim step.
4. Self-contained tests: the shared fixture is vendored or replaced, and
   `cargo test -p seguimi` needs nothing outside `crates/seguimi`.
5. This specification and the README describe the shipped behavior.
