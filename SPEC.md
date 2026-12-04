# seguimi specification

This specification describes the standalone seguimi repository.

## Status

### Verified before the standalone launcher

- On macOS, Claude Code and Codex host hooks registered sessions, `follow {}`
  resolved them, and cross-provider turn-end reviews delivered findings.
- Live testing covered `review_now`, `pause`, `configure`, finding actions and
  rechecks, tool-count triggers, and a Claude Code resource read.
- A live Codex CLI probe on 0.173.0 found that `--ignore-user-config` with
  `agents.enabled=false` removed MCP servers and collaboration tools. The
  standalone launcher uses both settings.

### Plugin installation

`seguimi plugin install` writes one local marketplace per host under
`$XDG_DATA_HOME/seguimi/plugin/` (default `~/.local/share`) and registers it
with `claude plugin` or `codex plugin`. Each package holds the MCP server entry
and the five hooks, with the full path of the installing binary, and a short
skill that points to the guides. Its version
includes a hash of that content, so a changed package replaces the host's cached
copy. `plugin uninstall` removes the plugin, the marketplace and the package. It
leaves a setup made by hand alone and names its files. Both commands print each
host command that changes something before they run it.

seguimi asks Codex only for the plugins of its own marketplace. The full
`codex plugin list` also loads the remote catalog, which took 84 seconds on
2026-12-04 with codex-cli 0.173.0.

`plugin status --json` prints `binary`, `build` and, for each host, `host`,
`installed`, `enabled`, `version` and `current`, which says whether this binary
would install the same package. A host that cannot list its plugins has `error`
and `version_on_disk`, the package that the last install wrote. `manual_setup` is the settings file of a setup made by hand.

Verified on 2026-12-03 on macOS with Claude Code 2.1.335 and codex-cli 0.173.0
in isolated homes: install, repeated install, status and uninstall. In both
hosts the MCP server started and the hooks ran from the installed plugin. Codex
runs the hooks only after the user trusts them.

### Live policy observations

- Codex CLI 0.173.0 exposed web, image and goal tools with the initial
  standalone policy. The additional web and feature flags removed them
  from fresh and resumed runs in a live CLI probe.
- On 2026-12-02, Codex CLI 0.173.0 on macOS enforced a named permissions
  profile passed through `-c permissions.NAME.filesystem=...` and
  `-c default_permissions=...` in both `exec` and `exec resume`, with the
  other reviewer flags and with `--sandbox` omitted. The profile allowed
  root reads and denied the listed paths, writes and command network access.
  Directory denies covered descendants, symlink denies covered targets,
  missing paths were accepted, and paths with spaces and parentheses worked.
  The exact profile a build produced refused reads of `~/.ssh`,
  `~/.codex/sessions`, `~/.codex/auth.json` and `.env`, and writes through the
  shell and `apply_patch`.
  The `.env` patterns were checked with absolute globs such as `/**/.env`
  and `/**/.env.*`. Relative globs were rejected. A literal `[` was treated
  as a glob and left the path readable.
- In the same Codex probes, a trusted project's `.codex/config.toml` merged
  into a profile of the same name when project config loaded. Its test MCP
  server started with normal flags. With the reviewer flags, including
  `--ignore-user-config`, the same trusted project's MCP server did not start.
  A deny of all `~/.codex` blocked startup because Codex reads skills and
  `AGENTS.md` through a sandboxed helper.
- Live reviews with Codex CLI 0.173.0 and Claude Code 2.1.335 reported the size
  of the last model call: 11,659 tokens fresh and 12,216 resumed for Codex,
  13,394 and 15,375 for Claude.
- Claude Code 2.1.334 enforced the Read and sandbox deny patterns used
  here in CLI probes. Non-verbose JSON returned one result object including
  `modelUsage`.
- On 2026-12-02, Claude Code 2.1.335 on macOS applied `Read(/secrets/**)`
  to the project directory from `.claude/settings.json`. Inline `--settings`
  with the same rule left that path readable. `Read(./secrets/**)` in
  `--settings` blocked it. The documented root for a single slash is the
  working directory for project and local settings and the Claude
  configuration directory for user settings. `//path` anchors at the
  filesystem root, `~/path` at home, and `path` or `./path` at the current
  directory. [Claude Code permissions](https://code.claude.com/docs/en/permissions#read-and-edit-rules)
- In the same probes, `Read(//abs/dir/**)` from inline `--settings` also
  blocked sandboxed `cat` without a matching `denyRead` entry.
- Placing `Read(!.env)` after `Read(**/.env)` let the Read tool access
  `.env`. Placing it first kept Read blocked. The fixed `denyRead` blocked
  sandboxed `cat` in both cases. The earlier build appended imported rules,
  so an imported negation could cancel a fixed Read rule.
- Balanced parentheses worked unescaped in a directory path in Read,
  `denyRead` and `denyWrite` patterns, and the working directory stayed
  write-protected. Brackets and braces required escapes in Read patterns
  and literal characters in `denyRead`.

### Live integration results for build `154d0bc`

These runs used scratch state on macOS with Claude Code 2.1.334 and
codex-cli 0.173.0.

- All four reviewer and target pairs ran a fresh and a resumed review
  through `seguimi mcp`. Both CLIs accepted the reply schema. Every reply
  used the structured path without a retry, and each second review
  resumed the same native conversation.
- On fresh and resumed runs, Codex denied writes and network access.
  Reviewers had no web, image, goal, MCP server or agent tools.
- Claude exposed Bash, Glob, Grep, Read and StructuredOutput. The sandbox
  denied writes and network access. Both Read and sandboxed Bash were
  denied access to `.env`. Resume succeeded with the transcript directory
  denied.
- Followers created by the last Due-based build (`d9c891f`) restored
  automatically when the host session was registered, without `adopt`.
  Both Codex and Claude resumed their original reviewer conversations.
- An invalid imported deny entry left the Claude sandbox active.
  Sandboxed `gh auth status` could not read its keychain token.
  `security find-generic-password` without `-w` returned item metadata.
- Build `3e9124b` (adds the extra protected paths, canonical path forms,
  credential-helper Bash rules and validated imported rules) repeated the
  four pairs, fresh and resumed, with the same results: the Claude reviewer
  started and resumed with `~/.claude.json`, history files and the
  transcript directory denied, and `.env` stayed denied for Read and Bash.

### Live results for the reviewer launch step

These runs used scratch state on macOS with Claude Code 2.1.335 and codex-cli
0.173.0.

- A Codex reviewer of a Claude session and a Claude reviewer of a Codex
  session each ran a fresh and a resumed review without a retry.
- The server was killed with SIGKILL during a review, once per provider. The
  reviewer kept running, a new server stopped it before restoring the
  follower, and the next review resumed the same native conversation.
- The Claude sandbox denied a write and both ways of reading `.env`. The Codex
  reviewer declined to try either, so this run does not show its sandbox.
- The combined build of pull requests #44 to #46 repeated the two pairs in a
  directory named `proj (one)` whose project settings contained `Read(!.env)`
  and `Read(./!.env)`. The Claude reviewer tried `.env` with Read and Bash and
  was refused both times, and a write was refused.

### Live host results for build `c182d55`

These runs used scratch state on macOS with Claude Code 2.1.335 and codex-cli
0.173.0. The Codex session was a real host with a scripted model.

- In both hosts, an open finding blocked Stop once, naming the finding and the
  `finding` actions. `dismiss` (Claude Code) and `ack` (Codex) cleared it.
  There was no second block while `stop_hook_active` was set. A paused
  follower did not block (Claude Code). A follower owned by another session
  delivered its finding without blocking (Codex).
- Hooks fired inside a Claude Code subagent carried `agent_id` and
  `agent_type` and printed nothing. The queued finding reached the main
  session.
- Both hosts restored followers without `adopt`. A new Codex session adopted
  an inactive follower, and a follower restored after a reload during a review.
- Both hosts listed the schema resources and made trimmed reads with `fields`
  and `max_chars`. Claude Code also listed a restored follower's resources
  when it connected.
- A Claude reviewer of a Claude Code session, run with the next build, reviewed
  several turns, restored after a reload and resumed its conversation.
- With only one CLI installed, a same-provider review ran with selection
  `target_provider_fallback`. `follow` reported an error with neither
  installed.
- Median time per hook, by followers and findings per follower:

| Followers | Findings each | Time |
| --- | --- | --- |
| 1 | 10 | 4 ms |
| 6 | 50 | 5 ms |
| 16 | 100 | 13 to 15 ms |
| 16 | 500 (10 MB of state) | 52 ms |
| 16 | 500 with 2,000-byte details (23 MB of state) | 79 ms |

### Live results for the calling session

On macOS with codex-cli 0.173.0, a Codex host with a scripted model had two
sessions registered. `follow {}` selected the calling session, and a reload
restored its follower on the first seguimi call. The build before the change
failed with the candidate list.

### Live smoke matrix for build `c768d3a`

Run on 2026-12-03 on macOS with Claude Code 2.1.335 and codex-cli 0.173.0, with
`dev/host-smoke.py` and scratch state. Each pair ran in a real host on the
user's sign-in: `follow`, two small turns, a reload of the same session in a new
host process, and a third turn.

| Pair | Two turn-end reviews | After the reload | Third review |
| --- | --- | --- | --- |
| Claude follows Codex | one native conversation | same follower id, `restored: true` | resumed, same native id |
| Codex follows Claude | one native conversation | same follower id, `restored: true` | resumed, same native id |
| Claude follows Claude | one native conversation | same follower id, `restored: true` | resumed, same native id |
| Codex follows Codex | one native conversation | same follower id, `restored: true` | resumed, same native id |

- The two same-provider pairs ran again with a focus that asked the reviewer for
  its tools. Neither reviewer saw an MCP server or an agent tool. Claude listed
  Bash, Glob, Grep, Read and StructuredOutput. Codex listed its command, patch,
  image, clock, user-message and MCP resource tools.
- In Claude Code, hooks delivered the reviewer's findings. The Codex host ran
  with hooks off, and `seguimi hook` registered its session from the MCP server's
  start script, so this run does not cover Codex hook delivery.
- The build used the release profile with debug assertions, because a plain
  release build ignores `SEGUIMI_RUNTIME_DIR`.

### Live results for build `8144936`

On macOS with real hosts. The Claude Code version was 2.1.335.

- In a Claude Code main session started with `--agent lead`, every hook sent
  `agent_type` "lead" and no `agent_id`. The hooks of its subagent
  (PostToolUse, SubagentStop) sent both. In-process teammates were not tried.
- In Claude Code and in Codex, one follower with a reviewer of the session's
  own provider reviewed three turns. It came back after the host process was
  replaced and continued its reviewer conversation. Two followers that return
  together are covered only by tests with fake providers.

### Live results for builds `03e3965`, `f401cae` and `457f06b`

On macOS with Claude Code 2.1.335 and codex-cli 0.173.0.

- Resuming a conversation from another directory: Claude Code continues it in
  the new directory. Codex continues it but stays in the first directory, unless
  `-C DIR` is passed before `resume`. A fresh conversation after a move remains
  the design, and issue 80 is closed.
- After a move (build `03e3965`, first directory under `/private/tmp`), the rules
  `Read(./secrets/**)` and `Read(notes.key)` of the first directory were enforced
  for the Read tool and for sandboxed `cat`. A file without a rule was readable.
- Without a move, `Read(notes.key)` blocked the Read tool on `sub/notes.key` and
  did not block sandboxed `cat` (issue 101). An untracked file that a deny rule
  blocks was sent in the prompt (issue 102). With build `457f06b`, sandboxed
  `cat sub/notes.key` was denied, and the prompt listed the blocked untracked
  files by name without their contents.
- The reviewer saw the working-directory marker error after successful commands,
  ignored it and used the output (issue 91).
- With build `f401cae`, a Codex reviewer ran a fresh and a resumed review.

### Live results for build `f96a420`

On macOS with Claude Code 2.1.335 and codex-cli 0.173.0.

- In Claude Code with `tell_user = "verbose"`, each review and each item
  arrived as a hook message to the user, on UserPromptSubmit and PostToolUse.
- `seguimi report` gave counts for three reviews in each host.
- Codex showing the same messages is still untested.

### Live results for build `f16ecb2`

On macOS with Claude Code 2.1.335 and codex-cli 0.173.0.

- `dev/migrate.py items` passed with the installed build `f96a420` as the old
  one.
- A Claude reviewer of a Claude Code session and a Codex reviewer of a Codex
  session each reported two `high` items. One `item` call with `ids`, `dismiss`
  and `text` closed both.
- A Claude Code turn ended with two `high` items open and no Stop block. The
  Codex run had hooks switched off.
- The old tool name `finding` answered a direct call in the Codex run. The Claude
  Code run got no result for it, probably because a model cannot call a tool that
  is not listed.
- Opening a pushed `seguimi://findings/` link in a session that has not reloaded
  was not tested live. `dev/migrate.py` covers it with stand-ins.

### Live results for the reply schema of round A5

On 2026-12-03 on macOS, with scratch state and `review_now`: a Claude reviewer of a Claude Code session and a
Codex reviewer (gpt-6.2-sol, medium) of a Codex session. Build `06bc03d` had the
new schema and not yet the new instructions. Neither CLI rejected the schema, and
no review failed or was retried.

| Review | Claude reviewer | Codex reviewer |
| --- | --- | --- |
| Fresh, with three defects | 3 findings, `high`, coverage `full` | 3 findings, `medium`, coverage `full` |
| Resumed | No repeats, `full` | No repeats, `none` |
| Nothing to report | No items, `full` | No items, `full` |
| A note | Severity null | Severity null |
| Focus on a missing file | `none`, with a reason | `none`, with a reason |
| `rechecks` on, resolved and not fixed | Resumed, item reopened | Resumed, item reopened |
| Conversation started by `f16ecb2` | Restored and resumed, new format, `full` | Restored and resumed, new format, `full` |

The Codex reviewer said `none` when the prompt did not show a file that it could
have opened. With the instructions of `cca7ac5`, which tell it to open the files
first, the second and the recheck review gave `full` and the missing file still
gave `none`, in two runs. Claude gave the expected results as well. All reviews
were accepted without a retry. The conversation from `f16ecb2` was not repeated.

In the same runs, Codex said `partial` because of an untracked `.env`, which is
withheld. The instructions now say that such a file does not lower coverage. With
build `fcfe075`, both CLIs gave `full` in that project.

### Live results for build `eb2909e`

On 2026-12-03 on macOS, with scratch state and the real CLIs.

- `dev/migrate.py items` passed with `f16ecb2` as the old build and
  `46042841c86c`, which has the same content as `eb2909e`, as the new one.
- `dev/host-smoke.py` ran all four host and reviewer pairs with the default
  instructions. Each pair had three turn-end reviews. The second and third
  resumed the reviewer's conversation, the follower was restored after a reload,
  and there were no errors. The three small, correct changes produced no items in
  any pair.
- With a focus on a file with two defects, a Claude reviewer of a Claude Code
  session and a Codex reviewer of a Codex session each reported two `high` items.
  One `item` call with `ids` closed both.
- A Claude Code turn ended with two `high` items open. The Codex run had hooks
  switched off, so pushed lines and the Stop hook in Codex are still not covered.

### Live results for build `5d406f6`

On 2026-12-03 on macOS, with scratch state and the real CLIs.

- `dev/migrate.py items` passed with `eb2909e` as the old build.
- `dev/host-smoke.py` gave the same results as for `eb2909e` in all four host and
  reviewer pairs: three turn-end reviews each, resumed conversations, restored
  after a reload, no errors, and no items for small, correct changes.
- With a focus on a file with two defects, a Claude reviewer of a Claude Code
  session and a Codex reviewer of a Codex session each gave two `high` items. One
  `item` call closed both.

### Live results for build `074fe63`

On 2026-12-03 on macOS, with scratch state and the real CLIs.

- `dev/migrate.py items` passed with `5d406f6` as the old build.
- `dev/host-smoke.py` gave the same results as for `5d406f6` in all four host and
  reviewer pairs.
- With the default settings and a gap of 60 seconds, a Claude reviewer of a
  Claude Code session reviewed the first turn. A trigger right after it was held
  (`gap`) and started a review about a minute after the first one ended, while the
  session was idle. A turn without work was held (`floor`) and started none. The
  next prompt after the first review had the first-review status line. A Codex
  reviewer of a Codex session also started its second review after the gap.
- In the first run, the first review of all three Codex reviewers of Codex
  sessions timed out, because the model did not answer. The follower that kept
  running waited (`failures`) and then reviewed again. A second run of the same
  load passed, including the pacing check.
- The Codex runs had hooks switched off, so pushed lines in Codex are still not
  covered.

### Live results for build `09a90eb`

On 2026-12-03 on macOS, with scratch state and the real CLIs.

- `dev/migrate.py items` passed with `074fe63` as the old build.
- `dev/host-smoke.py` passed in all four host and reviewer pairs.
- A message sent during a Claude Code turn reached the reviewer as the latest ask.
- In earlier runs of the same build, Codex turns stalled, both as a host and as a
  reviewer. Plain `codex exec` sessions, without seguimi, did the same: 2 of 12
  small turns had no answer after 200 seconds.

### Live results for build `f1221a3` (journal)

On 2026-12-03 on macOS, with scratch state and the real CLIs. The live runs used
`2b4a8d7`, which has the same files.

- `dev/migrate.py journal` passed with `09a90eb` as the old build.
- `dev/host-smoke.py` passed in all four host and reviewer pairs, with followers
  restored from the journal after a reload.
- With a focus on a file with two defects, three pairs each stored two `high`
  items: both reviewers of a Claude Code session, and a Claude reviewer of a Codex
  session. The Claude Code sessions got them with the next prompt. One `item` call
  closed both, and the journal had an event for each step.
- The journal passed SQLite's integrity check, and its files had mode 0600.
- The Codex runs had hooks switched off, so pushed lines in Codex are still not
  covered.

### Live results for transcript reading through the wrappers

On 2026-12-03 on macOS, with scratch state and the real CLIs. The live runs used the
wrapper sources that were then released.

- `dev/host-smoke.py` passed in all four host and reviewer pairs, with followers
  restored after a reload.
- An upgrade from `b3b1330` passed for both CLIs: the reviewers were restored and
  continued their conversations.
- `dev/migrate.py items` passed.
- Not covered: the item flow in live sessions, and pushed lines in Codex, because its
  runs had hooks switched off.

### Live observations for build `02051e3`

Reported on 2026-12-04 from use on macOS in Codex desktop, with a Claude reviewer
attached during the chat.

- `seguimi plugin status` reported the Codex plugin as installed and current, while
  an implicit `follow` found no registered session. `follow` with the session ID
  worked, and so did a manual review.
- After the user trusted the hooks in the same open chat, a registration for it was
  present. A status line about the first review and a later `medium` item arrived
  through the hooks, without a restart of the chat.
- Listing resources later in the same chat returned the schemas, the new follower and
  its items index. Reading a delivered item through its URI with `fields` and
  `max_chars` worked. `item` with `get` accepted the pushed URI.
- Not covered: whether an update of the package revokes hook trust (issue 77),
  resource subscriptions, and Claude Code as the host (issue 7).

### Live results for follower labels

On 2026-12-04 on macOS, with scratch state and the real CLIs, on `a435921`. Later
commits changed only which characters a label can have, its tests and the guides.

- A Claude and a Codex reviewer followed one Claude Code session, each with a label.
  The session got the Codex reviewer's two `high` items in lines with
  `reviewer finding from "{label}"`. `updates` and `followers` showed the labels.
- After the host was stopped and the session resumed in a new process, both followers
  were restored. Both reviewers continued their conversations and reviewed the next turn.
- `dev/migrate.py items` passed with `5debe7c` as the old build.
- Not covered: pushed lines in Codex, and a rollback after a label was set.

### Live results for repeats at the reopen limit and stopped reviewers

On 2026-12-04 on macOS, with scratch state and the real CLIs.

- On `9f72332`, a Claude reviewer of a Codex session reported two defects, with
  `max_reopens = 1`. Both were resolved without a fix. The next review reopened them.
  After the second resolve they stayed resolved, and the next hook had one line for each
  with "ask the user before another fix". Two later reviews reported them again without
  another line. The hook commands were run by hand, because the Codex run had hooks
  switched off.
- On `c99b4b7`, a Claude Code session had a reviewer with an unknown model. After the
  second failed review, the status line came with the next tool call in the same turn.
  The stored error named the `model` setting, and `review_now` had `failure` and `stopped`.
- `dev/migrate.py items` passed on `9f72332` with `4279f24` as the old build.

### Live results for tool definitions after an update

On 2026-12-04 on macOS, with Claude Code in print mode. A session was started with
`5debe7c`, which has no `label`, and resumed with a later build (issue 140).

- The resumed session used the new build and kept the old definition of `follow`,
  without `label`. A new session had the new one.
- `notifications/tools/list_changed` from the server did not change that, although
  Claude Code asked for the list again. Loading the definition again with ToolSearch
  did not either.
- After `/compact` the definition had `label`, also after another resume.
- `follow` with `label` was accepted in a resumed session whose definition did not list it.
- Not tested: `/clear`, Codex, and the desktop app.

### Live results for `tower-mcp` 0.30.3

On 2026-12-04 on macOS, with scratch state and the real CLIs, on `b8bba8f`.

- `dev/host-smoke.py` passed in all four host and reviewer pairs, with followers
  restored after a reload and conversations resumed.
- `dev/migrate.py items` passed with `ef804fa` as the old build.

### Verified with fake providers

- All four reviewer and target pairs run turn-end reviews in separate
  processes and resume the same native ID after an MCP restart.
- The fixtures check launch policy, schema and environment for both CLIs,
  structured and plain-text replies, review metadata, the concurrency limit,
  and process-group cancellation on unfollow, reconfigure and shutdown.
- Tests cover local session replay, hooks, delivery and Stop ownership,
  finding actions and rechecks, resources and schemas, restore and adoption,
  legacy state, depth guards, retry, and token- and timeout-based rotation.
- `dev/migrate.py items` changes the items of one follower with two builds in
  turn. No item, status or comment was lost between `f96a420` and the build of
  round A4, in both directions. Between `f16ecb2` and the build of round A5, the
  kind, coverage and new settings were kept too.
- The separation of the loop from the advisor kept the behaviour of `eb2909e`. The
  check above passes between both builds. One scenario of 14 reviews, run with
  each build and both reviewers, gave the same tool schemas, prompts, launch
  arguments, stored state and review log, apart from values that differ on every
  run, such as times and random names, and the build's version.
- `dev/migrate.py journal` passed on macOS with `5d406f6` and `074fe63`, which
  keep followers in files, and the journal branch. It covers the upgrade table of section 12, a
  rollback and a second upgrade. `dev/migrate.py items` now needs two builds with
  the journal. It passes with the build of the branch as both.
- A build of `5debe7c` and the build with follower labels opened the same journal in
  turn. The older one restored the follower, changed a setting, reviewed and pushed
  an item without the label, and kept the label for the newer one. Not checked live.
- A build of `4279f24` and the build with `raised_again` opened the same journal in
  turn, in both orders. The older one reviewed and kept the stored notice, and the newer
  one then sent it. `dev/migrate.py items` passes between them. Not checked live.
- Pacing tests cover the floor, a trigger that waits for the gap over a restart
  and then starts one review, a used-up budget, back-off and its end, and the
  limits and order of item lines. `dev/migrate.py items` passes between `5d406f6`
  and the build of round A6, and the new build keeps every stored setting.
- Tests cover cached context size and missing usage for both reviewers,
  per-review Codex output usage, the deadline after a late resume failure,
  bounded prefix diagnostics, and Codex steer replay.
- Shared-daemon tests cover unregistered callers, late registration, startup
  completion for the same caller, and process-owned followers.
- The fix round pins the complete provider argument order and environment
  names and exercises invalid resume IDs, legacy TOML, late replies during
  configure, transcript working directories, tagged prompts and redaction.
- Codex launch tests check the fixed filesystem denies and a distinct profile
  name on fresh and resumed reviews, and refusal of protected paths with glob
  characters.
- Restore tests cover reporting a skipped catch-up range, detecting an
  in-place first-record rewrite, and restoring checkpoints without a
  first-record hash.
- Failed-review tests cover replaying activity and the working-tree diff,
  preserving an existing checkpoint, and avoiding repeat interval attempts.
  Manual requests report skipped checks and stay queued during an active
  review. Configure restores the trigger for a cancelled review.
- This follow-up round covers literal and canonical Claude deny paths,
  malformed deny entries, workspace priority after directory changes, and
  filtering untracked credential file contents.
- Claude launch tests cover imported rule roots, negation filtering, fixed
  rule order, import limits and path errors. A worker test checks that
  working-tree diff redaction runs on the blocking pool.
- Restart tests kill the MCP server during a held review, check that lease
  recovery clears the previous reviewer before resuming, and check that a
  recorded start time mismatch leaves the other process running.
- A held reviewer process record lock leaves hook delivery available. A
  completed review is saved even if clearing its process record fails.
- Transcript tests check that there is no position to save while a turn's end
  is held, and that a missing transcript still releases it.
- Tests cover the text of timeouts and unknown models, a point that is raised again at
  the reopen limit, the effective settings, the extra fields of a completed
  `review_now`, unknown names in `fields`, and the averages of the report.
- Tests cover a notice about a point at the reopen limit that another session reads
  first, labels with format characters, a blank model name, redaction of the focus and
  of Stripe keys, errors that name a path that cannot be written, and errors about a
  follower that a host process owns.
- `tower-mcp` 0.30.3 from crates.io and the Git revision used before gave the same
  responses to `initialize`, the lists of tools, resources and templates, and a few
  valid and invalid calls. By its changelog, a request whose handler panics is now
  answered with an error. Not tested.
- Failure tests cover error classes, the retry delays, a follower stopped by
  sign-in errors, a replay of a failed first review after a restart, and a
  follower task that ends. Hook tests cover who gets a status line, once per
  condition and at most four an hour.
- Prompt tests cover the marks on shortened text and the warning for them.
  Launch tests cover warnings for denied calls in both result formats.
- A state test rewrites a follower file that has fields of another build.
- Transcript tests cover messages queued during a Claude Code turn: their text and
  origin, a message stored in two records, the start of the latest turn, a restart
  in the middle of a turn, and a tool result that ends a turn.
- One test compares the events, counts, offsets and working directory that the
  session reader gives with recorded results. It covers transcripts of both CLIs,
  and partial, long, invalid, truncated, replaced and compressed files. The results
  did not change when the reader moved to the wrappers.
- Transcript tests cover a record that grows while the transcript is opened inside it,
  and records over the size limits.
- A test with a real repository moves a session into another worktree,
  reloads it there and moves it back. Reviews follow each time.
- Commit snapshot tests cover reflog dates, squash merges, stash and rebase,
  missing reflogs, suppressed Git signature output, and ID filtering for mixed, unreadable and oversized
  diffs.

### Hook times with the journal

Measured on 2026-12-03 on macOS with an optimized build of the `feat/journal`
branch, one follower with items of 1,500 bytes, and 40 runs of `seguimi hook` per
case. Times are medians in milliseconds and include starting the process. The
slowest run of each case took at most 4 ms more.

| Case | Files, 500 items | Journal, 500 items | Journal, 3,000 items |
| --- | --- | --- | --- |
| Nothing to print, closed or delivered items | 9 | 4 | 4 |
| Nothing to print, items below `min_severity` | 9 | 4 | 4 |
| Prints 1 line, the other items still wait | 18 | 11 | 38 |
| Stop with `stop_block`, delivered items | 7 | 5 | 10 |

A hook reads only the items that it can print, so its time grows with those and
not with the history. With 3 followers of 500 items and the write lock held by
another process, a hook with nothing to print took 3 ms and one whose lines were
refused 88 ms.

### Closed findings

| Finding | Resolution |
| --- | --- |
| Codex reviewers could load MCP servers and spawn agents. | The one-shot launch ignores user config, disables `multi_agent`, and sets `agents.enabled=false`. The flags are covered by fixtures and the CLI probe above. |
| Codex exposed outbound web, image and goal tools. | The launch disables web search and the corresponding feature flags on both command paths. |
| The Codex read-only sandbox permitted whole-disk reads. | Both launch paths select a per-launch permissions profile with the same fixed private paths and `.env` patterns as Claude. |
| Claude discarded user deny rules and could reach credential files. | The launch imports string deny rules and supplies fixed Read and sandbox deny rules. |
| A saved native ID could be interpreted as an option. | Resume requires a hyphenated UUID and falls back to a seeded fresh review for an invalid stored ID. |
| Claude tool output could exhaust the capture limit. | The launch requests compact result JSON and probes the CLI version separately. |
| Pasting the full reviewer prompt as the first user message silenced ordinary hooks. | The prefix raises follower depth. A reviewer record, ancestry or positive worker depth is required to suppress hooks. |
| Codex recorded a Stop block as a user message, so the reviewer read it as the latest ask. | Standalone `<hook_prompt>` blocks are skipped. A pasted block with text after it stays in the ask. |
| Claude Code stores a message sent during a turn as a `queued_command` attachment, so the reviewer had an old latest ask (issue 111). | These records are read as user prompts if their origin is `human`. |

### Open gaps

| Gap | Plan |
| --- | --- |
| A sandboxed Claude reviewer can reach the macOS keychain service. `security find-generic-password` without `-w` printed item metadata; a `gh auth status` could not read its token. The `Bash(security:*)` style deny rules are prefix matches and can be bypassed. | Probe whether a secret can be read without a keychain prompt; consider a sandbox rule that blocks the security service. |
| Claude reviews fail if a protected path or working directory has unbalanced parentheses or contains `[ ] { } * ?` or `\` in its literal or canonical form. | The follower reports the character and redacted path. |
| Before a tool call identifies its session on a shared Codex daemon, a server can restore or auto-follow for the daemon's sole registered session. Its tools can then change that session's followers. With several registrations, startup waits for a caller. | Make a seguimi call in the session after a reload. Startup then uses the named session once it is registered. |
| A Claude reviewer's successful commands can report exit 1 on macOS. After each command that succeeds, Claude Code writes the working directory to a file under `/tmp/claude-UID`, and the reviewer's sandbox denies the write. | The prompt tells the reviewer to ignore the error. The sandbox stays as it is, because allowing the write would weaken the reviewer policy. |
| When a session moves to another directory, changes it left in the earlier one are no longer shown, including commits made there since the last review. | Known limit |
| Commits made by another session in the same worktree can appear in a review. | The worktree's HEAD reflog is shared by those sessions. |
| A message queued during a Claude Code turn without an `origin` is ignored. Programs that send messages through the SDK can leave it out. | Most such records are written by automation, so they do not count as the latest ask. |
| After the upgrade to the journal, a new server can clear the reload mark of another session on a shared Codex process, also if that session still has an old server. It is then not asked to reload. | Reload every open session after the upgrade. |
| Configuration is unversioned. | Known limit |
| Findings are scoped to one session. | After the first release (section 12). |
| Only the review assignment exists. | After the first release (section 12). |
| Catch-up skips activity older than the 512 KiB tail and reports the gap. An in-place rewrite that leaves both checkpoint samples unchanged can go undetected. | Known limit |
| The first review of a compressed transcript has no earlier position to save. If it fails, a restart skips its activity. | Known limit |
| Process identity is Unix only. | Windows support is open. |

### Live integration verification pending

| Area | Coverage pending |
| --- | --- |
| Native launcher | Seeded fallback for a failed resume, and cancellation with real providers. |
| Review failures | The error text of each CLI for a missing sign-in, a rejected option, a missing sandbox and a usage limit. Text seguimi does not recognize is treated as transient. The fields that report denied calls, and what Claude's `Read` and sandboxed commands can read outside the working directory. |
| Deny rules | Whether the shell of a reviewer in an unmoved session is denied a directory named by a bare name, in subdirectories (issue 101). Files are confirmed. |
| Review behavior | Rotation, the single retry, and recheck verdicts and disputes with the standalone launcher. |
| Messages to the user | In Codex, whether a hook's `systemMessage` is shown and stays out of the agent's context (`tell_user = "verbose"`). Confirmed for Claude Code in print mode. |
| Follower labels | A labeled line in Codex, and a rollback to `5debe7c` after a label was set. |
| Host behavior | Resource list changes right after `follow`, resource subscriptions, and ChatGPT desktop behavior. |
| Session turns | A tool result with `toolEndsTurn`: no local transcript has one, so the fixture follows the code of CLI 2.1.336. |
| Platforms and scale | Live Linux, long-session state growth and routine review spend. The `**/.env` denies of both providers and the Codex permissions profile are verified only on macOS. |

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

### Direction

The first release is the reviewer only. Its default follower works like an
observer that stays silent unless something matters. It differs from the
observers built into the hosts in two ways: it is a full session that can
check a claim against the files, and its output goes to the session's agent,
not to the user. Section 12 has the design.

### Non-goals

- Editing files or running commands on the reviewed session's behalf.
- Replacing the host's own permission or review systems.
- Cross-machine operation. Everything is local to one user account.
- A notion of a project. A follower belongs to a session.
- Tasks that are not about the followed session, such as watching issues or
  pull requests. This may be revisited after the first release.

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
| Follower | A reviewer attached to one target session, with settings, triggers, a saved reviewer conversation and an item log. |
| Reviewer | Claude Code or Codex, launched for a single review in a fresh or resumed native conversation. |
| Review | One prompt to the reviewer and its parsed reply. |
| Item | One reported issue, with severity, status and evidence. |
| Delivery | Getting items in front of the session: hook output, MCP tools or MCP resources. |

## 3. Components

One binary, `seguimi`, with two entry points that share a state directory.

| Component | Responsibility |
| --- | --- |
| `seguimi mcp` | Stdio MCP server started by the host for the life of a session. Owns live followers, review process admission, tools, resources and subscriptions. |
| `seguimi hook` | Handles one host hook payload per invocation. Registers sessions and delivers findings. Reads and writes state only; it never starts a process. |
| State directory | Registrations, follower definitions, findings, cursors, delivery flags, transcript checkpoints and saved reviewer sessions, shared by the server and hooks. |
| Configuration | Defaults for new followers and global switches. |

Source layout (`src`): `main.rs` (CLI), `mcp.rs` (server, current-session
resolution, restore, auto-follow), `follower.rs` (what a follower's reviews
look at and what their replies change), `turns.rs` (triggers, budget, and
taking a turn), `delivery.rs` (what hooks send, and its limits),
`backoff.rs` (rejected reviews), `changes.rs` (diffs), `health.rs` (failures
and status lines), `prompt.rs` (what a reviewer is told), `coverage.rs` (what it saw), `reviewer.rs` (one-shot launcher),
`deny.rs` (what it may not read), `session/` (transcript reading),
`findings.rs` (model and reply parsing), `resources.rs` (resources and
subscriptions), `hook.rs` (hook adapter), `plugin.rs` (installation),
`skills.rs` (guides), `log.rs` (review log), `report.rs` (`seguimi report`),
`state.rs` (followers and their store), `journal.rs` (SQLite database),
`storage.rs` (file primitives and
session keys), `text.rs` (redacted and shortened text), `config.rs`
(configuration), `process.rs` (process identity), `runtime.rs` (ancestor
breadcrumbs), `documents.rs` (public views and schemas).

## 4. Session identity

1. On SessionStart, the hook records a registration keyed by host identity
   and session id. Any later hook except SessionEnd does the same when the
   registration is missing. The host is the hook's nearest ancestor that is
   not a shell (`sh`, `bash`, `zsh`, `dash`, `fish`). A busy registry lock is
   retried briefly. A registration that fails does not hold back findings.
2. SessionEnd removes that session's registration only. A new registration
   removes those whose host process is gone. A Claude Code process has one
   session at a time, so a new session there also replaces an earlier one.
   A Codex process can have several.
3. The MCP server resolves "current session" from its own nearest host
   ancestor only:
   - Codex names a session in `_meta.sessionId` or `_meta.threadId`. The server
     remembers that id and selects only its matching ordinary registration, if
     present. A call whose two ids differ comes from a subagent and does not
     change the selection;
   - without a named session, one live registration selects that session and
     several make `follow` report the candidates' session ids, providers,
     working directories and start times;
   - with no matching registration, `follow` without `session` asks for a
     session id.
4. `follow` with an explicit `session` (and `provider`) accepts a local session
   within the configured depth limit. A unique id prefix is accepted. An
   ambiguous prefix reports the match count and up to ten candidate IDs. A
   follower created before registration starts with a process owner. When
   its server discovers a registration matching that follower's target,
   it records the session as the owner if no caller had been identified or the
   caller was the target session. Both providers prefer the absolute
   directory of a matching hook registration. Otherwise Claude scans the
   first 4 MiB for the first record with an absolute working directory and
   then checks the configured transcript tail. Codex reads the first
   transcript record up to 4 MiB. An explicit follow fails if it cannot
   resolve a directory. Restore keeps the saved directory while it exists.
5. Reviews follow the session to the directory named in its latest transcript
   record. Before each review, seguimi compares that directory with the one
   under review. A subdirectory of it in the same working tree does not count
   as a move, and neither does a directory that does not exist. Otherwise,
   anywhere below the directory where reviews began leads back to that
   directory, also without Git, unless it is another working tree. If Git does
   not answer within 2 seconds, the directory stays the same until the next
   review. A move changes the snapshot, the reviewer's working directory and sandbox root, and
   `target.cwd` of the follower. The reviewer conversation starts again and is
   told what was already raised. Claude deny rules are read from the new directory
   and from the one where reviews began (`started_in`). Relative Read, Glob and
   Grep rules that applied there also protect it after the move, through copies
   with absolute patterns. A copy also applies to a new directory
   inside the first one, so a rule for `./.claude/worktrees/**` keeps the reviewer
   out of the files of a worktree there. Records of subagents are
   ignored.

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
depth is the largest of the ancestor's depth plus one,
`SEGUIMI_REVIEWER_DEPTH` and the legacy `DUE_WORKER_DEPTH` marker. It defaults to zero. Debug builds accept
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
on a later review. A first review that times out, or whose server is
killed, returns no session ID, so its session gets no record and only its first prompt marks it. A live reviewer record excludes the session from hook
finding delivery, current-session resolution, auto-follow, restore and adoption
hints. SessionEnd can remove an older host registration. Every review prompt
starts with a fixed head: the line `[seguimi reviewer session]` and the sentence
after it. A first user message that starts with that head, or with the whole
prompt prefix of build 0.1.0, sets a minimum follower depth of 1.
An interactive SessionStart skips registration when both a live reviewer record
and such a first message are present. Without the message, SessionStart registers
the session and clears any reviewer record. A live host registration prevents
writing a reviewer record unless the registered transcript has the message.

A worker that another tool starts with `codex exec` registers as an ordinary
session, because Codex does not pass the tool's depth marker to hooks or MCP
servers. This is intended: reviewers can follow such workers, and `auto_follow`
applies to them.

An explicit `follow` or `adopt` retarget can select a reviewer if its
depth and the server's depth fit `max_depth`. The tool explains how to
raise the limit if needed. Seguimi supplies the reviewer depth to the
provider. Hooks skip positive reviewer depth and reviewer ancestry.
When `max_depth >= 1`, a follower of a reviewer session receives items
through tools and resources only. Codex does not pass `SEGUIMI_*` variables
to nested servers. A nested server shares its launcher's state and
configuration. The launcher attempts to publish both ancestry records before
any review starts. A readable ancestry record guards descendants before the
reviewer session record is written. A hook with neither detectable ancestry
nor positive worker depth can register the session when it lacks either the
record or a reviewer prompt. It can deliver items if its store lacks the
record and a follower already targets the session. A live registration whose
transcript still lacks a readable reviewer prompt can prevent the first record write.
An unrelated MCP server can explicitly follow a discoverable reviewer transcript
at depth 0 until the record or the reviewer prompt in the first user message is readable.

## 5. MCP tools

| Tool | Input | Result |
| --- | --- | --- |
| `follow` | Optional `session`, `provider`, `adopt` follower id and settings (section 10). | Short confirmation. Implicit follow can include a `hint` with inactive followers in the same working directory: the latest three, and how many `more` there are. |
| `followers` | Optional `all` and `detail`, both false by default. | Live followers, the session's own inactive ones, and inactive followers in its working directory. `all` includes other directories. At most ten inactive ones are listed, the session's own first and then the latest. `more_inactive` counts the rest. |
| `updates` | `id`; optional `after`, `limit` (default 10) and `detail`. | The follower's `label` and a page of `id`, `event`, `severity`, `status`, `title` and `uri`, with a cursor and `more` count. `status` is the one after the read, which can mark a new item `delivered` (section 8). `detail` includes evidence and explanation. |
| `item` | `id` (an ID or URI), or `ids` with up to 50 of them for `ack`, `dismiss` and `resolve`; `action` (`get`, `ack`, `dismiss`, `resolve`, `reopen`, `comment`); `text` for `comment`, and optionally as the reason for `ack`, `dismiss` and `resolve`; optional `fields`, `max_chars`, `comments_limit` and `rechecks_limit` for `get`. An unknown name in `fields` is an error that lists the accepted ones. | A document for `get`, a short confirmation for changes. With `ids`, the `status` or `error` of each item. Each item changes on its own. |
| `review_now` | `id`; optional `wait_seconds`. | Returns `nothing_new` when the change check quickly finds no work, or `queued` when a review may still run. With `wait_seconds`, `completed` and the review's reason, time, failure flag, coverage and item counts if it ends in time. When they apply, it also has the error class in `failure`, `stopped`, `rechecks_confirmed`, `repeats` and `dropped`. Confirmed rechecks are not in the item counts. `input_shortened` is present if seguimi shortened the prompt, and points to the review's warnings. An exhausted budget reports the next available time, or says the budget is disabled. |
| `pause`, `resume` | `id`. | Suspends or resumes triggers. A running review finishes. |
| `configure` | `id` and settings fields. | Applies settings, cancels an active review and restores its trigger under the new settings. A change of provider, model or effort starts a fresh conversation next time. Only a reply from the current configuration generation can update the saved review. |
| `unfollow` | `id`. | Stops the follower, cancels its active review and hides it and its items from every read. They stay in `journal.db` until a server start deletes them after `retention_days`. An inactive follower is removed if its lease is free, whichever session owns it. |

Compact follower rows include id, label, state (`idle`, `reviewing`, `paused`,
`error`, `inactive`, `waiting_for_store`), reviewer provider, delivery mode, target provider, id and working directory, focus
limited to 120 characters, counts, budget and the last review's reason,
completion time and failure flag. `last_outcome` is how the last review ended
and when: `items` (it added something to `updates`), `nothing`, `failed` or
`cancelled`. After a failure, `failures` gives the number of failed reviews in
a row, the class of the last error and its time (section 7). The state is
`error` when the follower task ended or permanent review errors stopped it. `last_review_skip_at` records the time
in Unix milliseconds when a manual request was last skipped for lack of
changes during this activation. A busy lease shows `leased_elsewhere`.
The top-level `warnings` lists ignored retired configuration keys.
A hard restoration failure leaves the follower `inactive` with
`restore_error` after its scheduled attempts are exhausted. A saved error
from an earlier server can appear before those attempts. `detail:true` adds
reviewer selection and provenance, settings, warnings, build identity,
`owner`, `depth`, `restored`, `restored_at`, and `reviewer_reviews`, the
number of reviews handled by the current reviewer conversation. The detailed
last review includes the largest reported input and output token counts for its turns.

`follow` and `configure` reject an unknown key and name it. A value out
of range is rejected with the name of the setting, the value and the accepted
range. A value of the wrong type can be rejected without the name.

Tool errors are JSON with an `error` text. Arguments that do not fit a tool's schema
are rejected by the MCP library in plain text. An error about the journal, a
lock or a lease that cannot be opened for writing names its path. `followers`
redacts the focus, which is stored as it was given.

Changes return `id`, `state` or `status`, and `updated_at` in Unix
milliseconds. Updates report `new`, `reopened`, `raised_again`, `recheck_confirmed` or
`disputed`. Each event has its own row, so a page can name an item more than
once. A page starting at or before the shared read cursor advances it when there is progress.

At most 16 live followers per server. With restore enabled, `resume`,
`review_now`, `configure` and `pause` can activate an owned inactive follower
if its lease is free, also next to a live one of the same session. With `restore = false`, activation of an existing inactive
follower requires an explicit `resume` or `follow` with `adopt`.
Both commands try the restore again after an automatic failure and return
the current reason if it still fails. `adopt` immediately reports a held
lease.

After the startup pass, `item get` can read any stored item. The
`ack`, `dismiss`, `resolve`, `reopen` and `comment` actions edit an owned
inactive follower's stored item without activating it, provided no
other server holds its lease. A pending recheck remains available after
restoration.

Pass `{"adopt":"FOLLOWER_ID"}` to take over an inactive follower as the
registered calling session. Its id, settings, pause state, items, cursor
and compatible reviewer history carry over. Add `session` and optionally `provider` to
retarget it. For a retarget, the transcript starts from the new target's
bounded tail. Existing items keep their original session until a
later review reports one again.
The `auto` reviewer choice is resolved against the new target provider.
A change of reviewer provider or working directory starts a fresh reviewer
seeded with items. Retargeting to the saved reviewer's own native
session also starts a fresh reviewer.
An active lease prevents adoption or a review in another server.
The `follow` hint includes each candidate's id, owner and item counts,
and points to `adopt`. It says that an adopted follower keeps its earlier
target unless `session` is also passed, and to unfollow the new follower if
both end up on the same session.

## 6. MCP resources

| URI | Document |
| --- | --- |
| `seguimi://items/{id}` | One item (section 8). Accepts the same view options as the tool, for example `?fields=title,detail&max_chars=400`. |
| `seguimi://followers/{follower_id}` | Detailed follower document. A `fields` projection always includes `id` and `state`. `settings` has the effective model, effort and timeout. |
| `seguimi://followers/{follower_id}/items` | Paged summary index, with `limit` (default 10) and `after` (an item id). `next_after` is null on the final page. |
| `seguimi://skills/{name}` | The bundled guides as Markdown: `setup`, `patterns` and `items`. `seguimi skills` prints the same text. |
| `seguimi://schemas/{name}` | Static JSON Schema resources: `item`, `follower`, `items-index`, `update` and `review`. |

The names from before round A4 are accepted and not listed: the tool
`finding` with the action `note` and `notes_limit`, URIs and guides with
`finding` in place of `item`, and the setting `notes_per_delivery`. A reply keeps
the URI that was asked for. They are removed before the first release.

All three data templates accept explicit IDs for live and inactive
followers, regardless of owner. `resources/list` accepts a request without
params. It uses the same default visibility as `followers` without the limit
on inactive ones, and lists follower documents, their indexes and up to 50
of the newest live items. Clients using raw MCP can pass `{"cursor":"all"}` to include
follower documents and indexes across projects. Schemas are always
listed on enabled servers. Tools advertise output schemas.

An empty query (`?` or `?fields=`) reads the default view. Clients can
subscribe to a URI with its query intact. The server sends
`notifications/resources/updated` for that URI when the requested view
changes. The
resources capability declares `listChanged`. Adding, restoring, adopting
or removing a follower, or adding items, emits
`notifications/resources/list_changed` so clients can refresh discovery.

The follower document and `followers` report the same per-status counts.
`open` includes every item except dismissed and resolved ones, and disputed
ones while `rechecks` is off.
`unread` counts items after the shared read cursor. `budget` reports
`limit`, `used` and `next_available_at` in Unix milliseconds when a review
slot has an expiry. Budget usage is saved, so a restart does not reset it. A
zero limit disables admission.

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
budget (`reviews_per_hour`). Automatic triggers require fresh transcript
activity, a changed working-tree snapshot or a recheck that has not been
attempted, and are subject to the pace below:

1. `review_now`: a manual request.
2. `turn_end`: the target's turn completed or was interrupted. A Claude Code
   turn can also end at a tool result (`toolEndsTurn`), without another message.
3. `tool_calls`: this many tool calls since the last trigger, not counting
   seguimi's own.
4. `interval`: every `interval_seconds`, only within `idle_seconds` of
   activity.

A turn whose only tool calls are seguimi's own, including reads of its
resources, does not start a review. Its activity goes with the next one.
Claude Code's `ToolSearch` does not count either way. The interval trigger
waits until the turn has called another tool or has ended, because a prompt
alone does not show what the turn will do.

An automatic trigger passes these checks in order:

| Check | Otherwise |
| --- | --- |
| No delay after a failed review (Failed reviews) | It waits, and starts one review later. |
| `min_gap_seconds` since the last review ended, also a failed one | It waits, and starts one review later. |
| A review left under `reviews_per_hour` | It waits, and starts one review later. |
| `min_tool_calls` tool calls since the last successful review, not counting seguimi's, or a changed working tree | It is passed over. A later trigger covers its activity. |
| No back-off (section 12, The default follower) | It is skipped and recorded. A later trigger covers its activity. |

`followers` shows the trigger and the reason under `held` until the next review
starts. `review_now` is subject only to the budget. The gap and the budget use
saved times, so a restart does not reset them. `configure` and `resume` look again
at a trigger that was passed over or skipped.

A follower runs one review at a time. The server admits up to
`max_concurrent_reviews` reviews at once, two by default. Queued reviews
consume budget and start their timeouts at admission. Zero disables the
tool-count or interval trigger. A zero budget disables reviews.

A Claude turn's final message can span several records, so its end is held
until the session's next user, system or assistant message arrives or the
transcript has been quiet or missing for 400 ms. No review starts while an end is held, so the
saved checkpoint never passes text the reviewer was not sent.

The manual request waits up to 100 ms for the worker's change check. A
later skip appears in `last_review_skip_at` and uses no review budget.
If configure cancels a review after admission,
its trigger can run again under the new settings, and the cancelled launch
does not count against the hourly budget. Pause lets
a running review finish and clears any queued manual request.

### Failed reviews

A failed review leaves its activity, diff and rechecks for the next one and
uses no budget slot. `last_review` keeps the diagnostics of its error without the
CLI's result JSON, and is never empty. For a timeout it names the configured limit. When the CLI does not
know the model, it names the `model` setting. The error has a class:

| Kind | Classes | What happens |
| --- | --- | --- |
| Permanent | `sign_in`, `cli` (missing, or it rejected an option), `sandbox`, `path` | The next trigger tries again. After two permanent errors in a row the follower is in `error` until `configure`, `resume` or `adopt`, or a `review_now` that works. |
| Transient | `timeout`, `limit` (rate or usage), `network`, `other` | Triggers wait 5 minutes after the first failure, 15 after the second and 60 after each later one. |

`review_now` runs at once in both cases. A successful review clears the
count. The class comes from the error text of the reviewer's CLI. Events in
its JSON output count only where they report an error, so text the reviewer
read does not set the class there. Everything on stderr counts. The count is saved, so it holds after a restart.

### Prompt

Every prompt has the fixed head and the whole instructions (section 12, The
default follower), also in a resumed conversation. Then come:

- in a fresh conversation, the time, trigger, outcome and coverage of the last
  ten reviews, when the journal has them;
- what was already raised, within 8 KiB, with the follower's own items in this
  order: open ones, those already delivered first; 20 dismissed ones with their
  reason; acked ones; delivered notes; 10 resolved ones. The titles of open items
  from the session's other followers follow. A fresh conversation gets all of it.
  A resumed one gets the items that were closed, and the other followers' new
  items, since it was last told. After a failed or cancelled review, one with items that
  were dropped or unreadable, or a server start, it gets all of it again. A line before the block then
  says that its last replies may not have been recorded in full;
- the trigger, and whether the turn is still running;
- the follower's focus;
- the latest user ask. Claude skips the harness tags `<task-notification>`,
  `<bash-input>`, `<local-command-stdout>`, `<local-command-stderr>`,
  `<local-command-caveat>`, `<system-reminder>`, `<bash-stdout>`, and
  `<bash-stderr>`. A slash command record (`<command-name>`, with or
  without a leading `<command-message>`) is the user's ask, rendered as the
  command and its `<command-args>`, except Claude Code's built-in session
  commands such as `/compact`, `/model`, `/context` and `/cost`, which are
  skipped along with their aliases. Only command tags that open the message
  count, and only harness output may follow them. Codex skips `<user_shell_command>`,
  injected context records, and messages whose trimmed text starts with
  `<hook_prompt ` and ends with `</hook_prompt>` (the reason a Stop hook gave).
  Pasted HTML and XML remain user text. A message that the user sends during a
  Claude Code turn is an attachment of type `queued_command`. It counts as a user
  prompt if its `commandMode` is `prompt` and its `origin.kind` is `human`. Task
  notifications and messages of other agents are queued too and do not count.
  Messages that arrive at the same time count as one for back-off;
- assistant text and tool activity since the last successful review, bounded to
  24 KiB and redacted for common secret shapes. The buffer drops its oldest
  entries when full, including activity retained after a failure, and the
  activity then starts with their number. Initial
  replay preserves activity from before a steer in the same turn.
  Lines beginning with `[seguimi]` are removed,
  including injected hook context and Stop reasons. A call without a
  matching result in the window is marked still running. The reviewer is
  told to judge outcomes only when the result is present, and that seguimi's
  own messages are removed, so a reference to one is not reported;
- a working-tree snapshot when it changed or the previous review failed:
  the tracked diff against `HEAD`,
  untracked paths and small untracked UTF-8 files, within 32 KiB. The
  snapshot lists, with `[contents withheld]`, but does not show the contents of tracked, staged and untracked
  files with these basenames, and for staged renames and copies of them that
  Git detects, matched without regard to ASCII case: `.env`, `.env.*`, `.envrc`,
  `*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa*`, `id_ecdsa*`,
  `id_ed25519*`, `.netrc`, `.pgpass`, `.npmrc`, `.pypirc`,
  `credentials`, `credentials.*`, and `*.kdbx`. Templates such as
  `.env.example` and source files such as `credentials.rs` are not withheld.
  For a Claude reviewer, the contents of files that its imported deny rules for
  `Read` block are withheld too, also by an old name. Case is ignored, a
  character class matches any character, `{a,b}` matches each choice, and a rule
  for all of `Read` blocks every file. A rule with 64 or more choices blocks the
  whole directory they are in. If the import fails or Git does not name the
  working tree, all contents are withheld. Rules that the import ignores with a
  warning do not count.
  The launcher captures up to
  4 MiB of tracked diff, redacts it on a blocking task before clipping it to
  the prompt budget, and omits larger tracked diffs. Redaction
  includes URL passwords, Basic authentication, password and token command
  flags, and PGP private key blocks;
- the diffs of commits made since the last successful review, in what remains
  of the same 32 KiB, headed by up to 50 commit IDs. They come from the
  worktree's `HEAD` reflog. Commits, amends, cherry-picks, reverts and
  `git am` count, including merge resolutions finished with `git commit`.
  Checkouts, pulls, automatic merges and rebase picks are excluded.
  A commit undone by a reset is still shown, because after a squash merge or a
  rebase the session's own commits cannot be told apart from it. The follower starts with a date-only mark when
  following begins, when it moves to another session and when
  `capture_diff` is turned on. A successful review saves the current reflog
  entry and capture time (`commit_mark`). It uses reflog order even when
  entries are backdated and falls back to the saved date if the saved entry
  disappears. A failed review or unreadable reflog leaves the mark in place.
  If HEAD exists without a reflog, the prompt notes that committed changes
  are unavailable. Files that are withheld as above, and renames and copies
  of them that Git detects, are listed without their contents. Commits that
  touch only those files are left out. If the diff is unreadable or
  too large, the prompt notes it and includes IDs verified by a bounded
  names-only read. If that read fails, the prompt includes only the note.
  Either way a successful review advances the mark. A commit does not
  trigger a review on its own;
- for a Claude reviewer, that a successful command can report exit 1 (see
  Open gaps);
- resolved items to recheck, when any.

Shortened text ends with `[shortened: N bytes left out]`. The diffs and the
untracked files have marks of their own. A prompt with a cut tells the
reviewer not to report something as missing where text was shortened, and
the review records the cuts in one warning.

The wrappers read transcripts one line at a time and parse the records.
`session/events.rs` decides what they mean: turns, prompts, steers and answers.
Positions are byte offsets of lines, counted without compression.

A new follower reads up to `initial_context_bytes` of the transcript tail
on a blocking task. It starts at the most recent turn boundary available
inside that window. The default is 65,536 bytes. Restore continues from the
saved checkpoint of the same file within a separate 512 KiB limit. Only a
successful review updates an existing checkpoint. If the first review fails,
the follower saves the position where its activity started. Restore checks file identity and two checkpoint hashes, one of up to 4 KiB
immediately before the offset and one of up to 64 KiB of the first record.
Older checkpoints without a first-record hash use the original checks.
Replacement, rotation, truncation and changed samples use the bounded tail
and record a `transcript_note`. If catch-up exceeds the limit, each
review's prompt and `transcript_note` until one succeeds give the skipped byte count and
range, and the transcript modification time saved in the checkpoint when
available. A saved follower without a checkpoint starts at the current
end. If the transcript cannot be checkpointed during a review, the
reviewer uses activity already in memory and the review records a note.

### Reviewer

- `reviewer = auto` selects the target's own provider and `other` the one the
  target does not use. If that provider's CLI is not on PATH, `follow` fails
  and names the setting. There is no fallback. A follower keeps its provider
  until `configure` or `adopt` sets `reviewer`, or until a follower with `auto`
  or `other` is adopted for a session on the other provider. A resolved provider uses tool arguments first for model,
  effort and timeout, then its `[reviewers.claude]` or `[reviewers.codex]`
  table, then `[defaults]`. Follower details include the selection and the
  sources of the resolved model and effort. The selection for `auto` keeps its
  earlier name, `target_provider_fallback`, until the files have a version
  (round A4).
- Each review starts a provider process. Both wrappers write the prompt to
  stdin, cap output, and own a Unix process group. Cancellation interrupts
  the group before forced termination if needed. Unfollow, reconfigure and
  server shutdown cancel an active review and wait for the wrapper. On Linux,
  the child also requests a parent-death signal.
- On macOS and Linux, the child records its process group and start time
  before it execs the provider. The server clears the record when the
  review process ends and logs cleanup errors while preserving the review
  result. A new lease holder invalidates any pending launch
  and sends SIGKILL only if the recorded group leader still matches its
  start time. It waits up to one second for that leader to stop and fails
  activation if the verified leader is still running at the deadline. On Linux, a
  server whose binary was replaced while it runs starts reviews without a
  record. On macOS it launches through the new binary, so after a rollback to
  a build without this launch step its reviews fail until it restarts. Replace
  the binary by rename: macOS kills programs started from a file that was
  overwritten in place.
- Codex uses `exec` or `exec resume` with a permissions profile selected by
  `default_permissions`, user configuration and rules ignored, and approvals
  set to `never`. Global options disable plugins, apps, hooks, `multi_agent`,
  image generation, browser use, external browser use, computer use, the
  in-app browser and goals. The launcher sets `agents.enabled=false` and
  `web_search="disabled"`. Each launch generates a random profile name. The
  profile allows root reads, denies writes and command network access, and
  denies the fixed private paths listed below in literal and canonical form.
  It also denies the absolute globs `/**/.env`, `/**/.env.*` and `/**/.envrc`.
  Codex uses only the fixed filesystem denies. For both reviewers, a private path that
  links to `/dev/null` is skipped, because denying `/dev/null` stops Git. The review fails with a bounded,
  redacted path error if a protected path is relative, is invalid UTF-8, or
  contains glob metacharacters, a backslash, or a control character.
- Claude uses print mode, strict MCP with an empty server list, empty
  setting sources, and `dontAsk` permissions. Its settings disable hooks
  and require the sandbox. The tools are Read, Glob, Grep, sandboxed Bash,
  and StructuredOutput for the reply schema. The sandbox denies writes and command network access. The launcher
  imports string `permissions.deny` entries from the user
  `$CLAUDE_CONFIG_DIR/settings.json` (default `~/.claude/settings.json`)
  and the project's `.claude/settings.json` and `.claude/settings.local.json`.
  Each imported entry must be a tool name or a tool name followed by
  balanced parentheses extending to the end. Tool names start with an
  ASCII letter and use ASCII letters, digits and underscores. An `mcp__`
  name can also use dots, hyphens and `*` after its prefix. Control characters
  and source entries over 1024 bytes are rejected.
  Imported file rules with a single leading slash are rewritten to absolute
  `//` patterns rooted at the Claude configuration directory for user
  settings and the project's directory for project and local settings (the
  working directory, and the one where reviews began).
  Command patterns such as `Bash(/usr/bin/x)` pass through as written.
  Claude's sandbox applies a bare name such as `Read(notes.key)` only at the top
  of the working directory, so file rules of that form also get absolute copies
  for any depth.
  Imported path negations (`!path` and `./!path`) are dropped, which can make
  the reviewer's permissions stricter. The fixed permission rules follow the imported
  rules. Claude Code 2.1.335 applies absolute Read denials from
  `permissions.deny` to sandboxed `cat`, so the launcher relies on those
  imported rules for their own paths. Each file with dropped entries
  contributes one review warning. Invalid JSON and files over 1 MiB also
  produce warnings. The imported rules have a combined 500-entry and
  64 KiB serialized limit. After a move, the new directory's rules have a limit
  of their own. If rewriting would push an accepted rule past
  1024 bytes or the combined rules past 64 KiB, the review fails. Copies of
  relative rules count only toward the 128 KiB limit for all settings. Fixed Read
  and sandbox deny patterns protect `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.netrc`,
  `~/.git-credentials`, `~/.config/gh`, `~/.config/gcloud`, `~/.azure`,
  `~/.kube`, `~/.docker/config.json`, `~/.npmrc`, `~/.pypirc`,
  `~/.cargo/credentials.toml`, `~/.cargo/credentials`,
  `~/.codex/auth.json`, `~/.claude/.credentials.json`,
  `~/.claude/projects`, `~/.codex/sessions`, `~/.zsh_history`,
  `~/.bash_history`, `~/.claude.json`, `~/.claude/history.jsonl`,
  `~/.claude/file-history`, `~/.codex/history.jsonl`,
  `~/.codex/archived_sessions`, `~/.pgpass`, `~/.vault-token`, and the
  resolved seguimi configuration and state paths. The launcher also
  protects the credential, `.claude.json`, history and transcript paths
  under `CLAUDE_CONFIG_DIR` and `CODEX_HOME` when those are overridden.
  Read and sandbox rules include both literal and canonical forms when
  they differ. The working-directory write denial does the same.
  Balanced parentheses are supported. If a required path or import root
  cannot be quoted, the review fails with a bounded, redacted path error.
  `.env`, `.env.*` and `.envrc` are denied at any depth. Additional
  permission rules deny `Bash(security:*)`, `Bash(gh auth:*)`, and
  `Bash(git credential:*)`. These are prefix matches and only a first
  line of defense: `/usr/bin/security ...` or a wrapped command is not
  matched (see Open gaps).
- Seguimi reads compact Claude result JSON and accepts a legacy result
  array. With one `modelUsage` entry, the key identifies the model. The
  launcher caches separate Claude and Codex version probes.
- The child environment is an allowlist of baseline and selected provider
  sign-in and endpoint variables. Enabled Claude Bedrock and Vertex
  switches admit corresponding cloud credential variables. Seguimi supplies
  the reviewer depth marker.
- Subsequent reviews resume a saved native ID with UUID shape. An invalid
  ID or a provider refusal records `resume_error` and starts a fresh
  attempt that gets everything already raised (Prompt). That attempt gets the rest of the
  review's timeout, or half of the timeout if less is left.
  Rotation also starts a fresh conversation after a timeout or when
  the previous review's last model call exceeded `rotate_after_input_tokens`
  (200,000 by default). Zero disables token rotation.
- A restored follower resumes on its next review. A successful review saves
  the native ID, provider and working directory. Old records supply those
  fields from their saved worker options. A failed review leaves the prior
  conversation available unless rotation already discarded it.

### Reply

Each launch passes a strict JSON Schema. A reply has `items` and `coverage`
(`level` and `reason`), and `rechecks` when that setting is on. Every property is
required, and `severity`, `evidence`, `fingerprint` and `reason` can be null.
`kind` is `finding` or `note`, and `severity` is `critical`, `high` or `medium`.

Seguimi parses structured output directly. A plain-text reply falls back to
the tolerant parser below, which also accepts a bare array of items, a single
item, a wrapper with the older key `findings`, or rechecks alone. Both accept any
short `kind` and the severity `low`. A missing kind is `finding` and a missing
coverage is `unknown`.

The review keeps the first `max_items` items and counts the rest in
`dropped`.

- A readable item has a non-empty string `title` and supporting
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
  item or recheck verdict. An empty array or a wrapper with an empty
  array of items and no rechecks means no items when there is no qualifying
  answer. Unmatched quotes in prose do not consume following bare JSON.
- A missing, non-string or unknown severity is null. Evidence is kept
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
  item or recheck verdict is malformed.
- If the reply is still unreadable, seguimi asks the same reviewer once
  for valid JSON within the same review and budget slot. The retry uses
  the remaining review timeout with a 20-second minimum. A pause during
  the first turn suppresses the retry and records the original error,
  even if the follower has since resumed. Otherwise the review records
  `retried: true` and uses the second reply. An unreadable second reply
  distinguishes missing JSON, malformed JSON with its syntax reason, and
  valid JSON with no readable items or verdicts.

Review timing uses Unix milliseconds in `started_at` and `completed_at`.
Old records with `at` in seconds are converted on read. The store also writes
legacy `at` alongside `started_at` so older readers can coexist. Each review
records its reason, reviewer session, elapsed `duration_ms`, errors, warnings
and provenance including model and provider CLI version when available.
Tool calls that the reviewer's CLI denied become one warning. It names up to
five tools, with the path where Claude reports one.
`coverage` is what the reviewer said, lowered by seguimi in two cases (section 12,
Trustworthy silence).
`reviewer_start` is `fresh` for a new conversation,
`resumed` for a successful native resume, or `fresh_after_restart` for a new
conversation after restoration. A rotation records `rotated` and a
`rotation_reason` of `input_tokens` or `timeout`. When available,
`input_tokens` is the last model call's context including cached tokens.
Claude sums the input and cache counts from the last usage iteration.
Codex uses the last call's input from the bounded rollout tail and derives
the turn's output from the change in the rollout's cumulative count.
`output_tokens` counts reported output across the review's attempts.
The review records `timed_out` when it reaches its deadline. A failed resume
records `resume_error`. Transcript recovery records `transcript_note`.

## 8. Items

Document fields: `id`, `follower`, `session` (`provider`, `id`), `kind`,
`severity` (`low`, `medium`, `high`, `critical` or null), `title`, `detail`, `evidence` (free
text or a list of `{path, line?}`), `fingerprint`, `status`, `created_at`,
`updated_at`, `review` (id, completion time, provenance), `range` (transcript
byte offsets, start inclusive, end exclusive), `comments`, `rechecks` and `reopens`
(how often it reopened by itself since the last manual reopen). A comment that
came with a closing action names it in `action`.

| Status | Set by | Effect |
| --- | --- | --- |
| `new` | A review, `reopen`, a repeated report, a still-open recheck. | Eligible for delivery. |
| `delivered` | Push delivery, a Stop block, or `updates` called by the followed session. | Not pushed again. |
| `acked`, `dismissed` | `item`. | Never delivered by hooks. A repeated report is dropped. |
| `resolved` | `item` `resolve`. | Never delivered by hooks. A repeated report can reopen it. With `rechecks`, the next review checks it. An unanswered recheck stays pending without triggering reviews by itself. |
| `disputed` | Still-open recheck at the reopen limit. | Push or offer delivers one line with the reopen count and asks the host to consult the user before another fix. Disputes bypass the minimum delivery severity and cannot block Stop. While `rechecks` is off, a stored one counts as closed and is not delivered. |

An item is open while it is `new`, and a `finding` also while it is `delivered`. An
item without a severity counts as `medium` for `min_severity`. Only a `finding`
can block Stop or get a recheck. The file stores such a severity as `medium` with
`unrated`, and leaves out the kind `finding`, so that older builds can read it.

A review can report a point whose fingerprint matches a stored item. If that
item is open, nothing changes. If it is resolved, it returns to `new`, with the
new detail as a comment, and emits `reopened`. This happens at most
`max_reopens` times, and only if the item was resolved before the review read the
session. Any other repeat is dropped, and the review counts it in `repeats`.

With rechecks off, a repeat past `max_reopens` is not dropped without a word. The
item stays `resolved`, gets the new detail as a comment and emits `raised_again`,
once until it reopens, or until it is raised again in another session that the follower
moved to. Push or offer delivers one line with the reopen count that
asks the host to consult the user before another fix, whatever the minimum
severity. `updates` gives the same text in `hint`, and the line is not sent when the
followed session has read that. A read in another session that the follower moved to
leaves the line for the item's own session. A review with such a repeat does not count as rejected,
whatever happens to its other items. The follower keeps them in `raised_again` and
`raised_updates`, which build `4279f24` carries along without reading them. That build shows the event as `reopened`.

With `rechecks`, off by default, every repeat of a closed item is dropped, and
reviews check resolved items:

Each recheck has `review`, `verdict`, `at` (Unix milliseconds), and
`detail`. A queued recheck has verdict `pending` and no review id. A
confirmation leaves the item resolved and emits `recheck_confirmed`.
A `still_open` verdict normally returns the item to `new`, adds a comment
and emits `reopened`. Subscribers see both verdicts. After `max_reopens` actual reopens, the next
still-open verdict records a dispute instead. Set `max_reopens = 0` for
unlimited reopens. A disputed item stays out of automatic rechecks
even when resolved. A manual `reopen` resets the count and makes further
rechecks possible.

By default `item get` and the resource include full detail and evidence,
the last five comments and the last five rechecks. Use `comments_limit` or
`rechecks_limit` to read more, or zero to omit that history.
`comments_remaining` and `rechecks_remaining` count earlier entries. With `fields`, id and status
always remain. `max_chars` cuts detail, text evidence, comments and verdict
explanations by character. The `truncated` map reports the original length
of each shortened top-level text. Shortened entries carry
`truncated:true` and `full_length`.

`comment` appends timestamped text without changing status. Closed items are
removed after `retention_days`.

## 9. Delivery

Hook events and their behavior, identical for both hosts:

| Event | Behavior |
| --- | --- |
| SessionStart | Register the session (section 4). Every other event except SessionEnd does so too if the registration is missing. |
| UserPromptSubmit, PostToolUse | Deliver for followers that target this session, by mode. |
| Stop | Nothing, unless `stop_block` is on. Then, in `push`, consider only leased, unpaused followers owned by the target session. Block once for each item, and once more after each reopen, with up to `lines_per_hook` `new` or `delivered` items at or above `block_severity`. The message asks the host to use `item` with `ack`, `dismiss` or `resolve`. Hooks skip blocking when `stop_hook_active` is set. |
| SessionEnd | Remove the registration. |

| Mode | Hook output |
| --- | --- |
| `push` | Up to `lines_per_delivery` lines per follower: `[seguimi]`, "reviewer {kind}, verify before acting", with `from "{label}"` after the kind if the follower has a label, severity if there is one, title (at most 200 characters) and URI. The most severe of all followers are chosen first, then the oldest. Each follower's lines stay together. Items below `min_severity` are skipped. |
| `offer` | One line announcing new items and pointing to `updates`. |
| `quiet` | Status lines only. |

`delivery.rs` is the only way into the session. A hook adds an item line only
while the output has fewer than the follower's `lines_per_hook` item lines, over
all followers, and the follower has sent fewer than `lines_per_hour` in the last
hour, Stop blocks included. When items are left over, one line follows:

`[seguimi] status, not a review item. {n} item(s) waiting, highest severity {severity}. Call updates.`

It counts only the items of followers that the session owns and that are running,
because only those answer `updates`. The lines are chosen over all followers
before anything is written, and each follower is then saved once. A follower at its
hourly limit adds to that line at most once an hour. The
whole addition to the context is at most 8 KiB.

Item lines come after one fixed line that says what to tell the user. It
depends on `tell_user` and appears once per hook output, or again when the next
item's follower has another level. On every level the agent asks the user when an
item needs their decision.

With `tell_user = "verbose"`, a hook also returns a `systemMessage` for the user.
It holds one line for each review since the last one, with trigger, duration and
outcome, and each new item in full. The limit is 8 KiB per hook, and the rest
waits for the next one. A review whose items need more is cut. At most ten
reviews wait, and those without items are dropped first. It does not enter the agent's context and does not depend on the mode.

A status line tells a session about a follower that it owns and that follows it.
The first four say that it stopped working:

`[seguimi] status, not a review item. Follower {id} {condition}. Tell the user.`

A follower with a label has `("{label}")` after its ID.

| Condition | Text |
| --- | --- |
| Two reviews in a row failed | `keeps failing its reviews ({class})` |
| Two permanent errors in a row | `stopped after failed reviews ({class})` |
| The follower task ended | `ended unexpectedly` |
| Startup gave up restoring the follower | `was not restored after a reload` |
| One review with coverage `none`, or two with `partial` since the last `full` one | `did not see all of what it reviews. Check followers.` |
| Back-off started | `reviews less often, because its items were not used.` |
| The hourly budget is spent | `has no review left for {n} min.` |
| The hourly line limit is spent, with items waiting | `sends no more items for {n} min.` |
| The first review of a new follower worked | `works. Its first review had {items or no items}.` |

Only the first four end with "Tell the user.". The others are not sent with
`quiet` delivery. The three before the last also name the tuning table in
`seguimi://skills/patterns`.

The first four come with a user prompt or after a tool call, because a long turn has
no prompt that could bring them. The others come only with a user prompt. No status
line blocks Stop. There is at most one per hook and four an hour for the followers
of a session. Each condition is
reported once until it clears. One that returns within an hour of clearing
is reported when that hour is over, if it still holds. A paused follower is
not reported for failed reviews or coverage.

Hook rules:

- Output never includes item detail or other reviewer prose. Detail is read
  with `item` `get` or the resource.
- A payload with a non-empty `agent_id` (a subagent) gets no output and changes
  no state. `agent_type` alone does not count, because a main session started
  with `--agent` has one.
- Any internal error prints nothing and exits 0. A hook never fails or delays
  the host's turn beyond its own short run (see the
  measured times under Status).
- Hooks read only the per-session index for their payload's session. Push,
  offer, and Stop consider only items that originated in that session,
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
- `journal.db` with its `-wal` and `-shm` files: the SQLite journal (section
  12, Journal). It has each follower's definition with its owner, activation
  time, cursor, saved native reviewer ID, provider and working directory, and
  the transcript checkpoint (byte offset, hash, size, modification time and, on
  Unix, device and inode). It also has the items, their history and the reviews;
- `followers/leases/`: exclusive OS locks held for each follower until its
  watcher and any running review have stopped, and sibling records for
  pending and running reviewer processes, with fixed stripes for those records;
- `followers/`: follower files of builds without the journal, until a server
  imports them. `followers/imported/` keeps them afterwards;
- `reload-told/`: when a hook last asked a session to reload;
- `review-log.jsonl`: what the journal could not take (section 12, Measurement).

Old history is removed after `retention_days`. Registrations of exited hosts are
pruned when a session registers, and reviewer records after 30 days.

Files other than the journal are written by atomic renames with mode 0600.
Unreadable files and followers are logged and skipped. Fields that a build does
not know stay in the follower when it writes it: in the definition, its settings, its last review and
its items, except in a comment. This includes the retired native arguments and profiles from
0.1.0. `health` holds the last outcome, the failure count and the conditions
reported in status lines. A file without it starts with no failures.
`review_starts` holds the start times of the last hour's successful reviews,
`rejections` the state of back-off, and `sent` the times of the last hour's item
lines. An item has the time of its last push (`pushed_at`). Without them, a
follower starts with a full budget and without back-off.
`version` is 1 since round A4. A server writes it when it starts a follower, and
hooks keep it. Without it, hook lines use the old item URIs, because the
session's server may not know the new ones. The same goes after an older build has
started the follower again (`version_at` differs from the activation time). The names inside the file did not
change. The server increments
a stored generation when it applies `configure`. Review completion checks
that generation in the transaction that writes the saved native ID.

The startup pass checks for a missing nearest-host registration with
backoff for the first 30 seconds. A five-second timer continues checking
afterward, and tool or resource requests also attempt the pass while it is
pending. With several registrations for the nearest host, the pass waits for
a tool call that names its session. A named caller needs a matching ordinary
registration. A completed pass runs again when a later call selects a
different session. The pass claims eligible process-owned followers and
restores every follower the session owns, most recently active first. Each
keeps its id and pause state.

Missing registration and busy leases are waiting states. After first
observing a busy lease, seguimi checks again with backoff for up to 60
seconds, then every 30 seconds for the life of the server.
`followers` shows `leased_elsewhere` during the wait. Healthy followers
restore immediately. After detecting a hard failure such as a
missing transcript, invalid reviewer configuration or the follower limit,
seguimi schedules three attempts at 1, 5 and 15 seconds from detection.
If the last one fails, the follower remains inactive with `restore_error`.
Errors saved by an earlier server can appear as soon as the definition is
loaded. Startup completes when eligible followers are restored or skipped. Followers
owned by other sessions remain inactive and may be adopted when their leases
are free.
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
| `max_depth` | `0` | Maximum server and follower depth. Zero allows only depth 0. |
| `max_concurrent_reviews` | `2` | Maximum simultaneous review processes per server. |
| `retention_days` | `30` | Age at which a server start removes closed items, unused followers and their history, and closes open items as `expired`. |
| `hooks.enabled` | `true` | Hook delivery on or off. |
| `defaults.reviewer` | `auto` | `auto`, `other`, `claude` or `codex`. |
| `defaults.delivery` | `push` | `push`, `offer` or `quiet`. |
| `defaults.tell_user` | `mention` | What the agent tells the user: `never`, `mention`, `detailed` or `verbose`. |
| `defaults.turn_end` | `true` | Turn-end trigger. |
| `defaults.interval_seconds` | `300` | Interval trigger; 0 disables. |
| `defaults.idle_seconds` | `300` | Activity window for the interval trigger. |
| `defaults.tool_calls` | `15` | Tool-count trigger; 0 disables. |
| `defaults.min_tool_calls` | `3` | Tool calls before an automatic review, unless the working tree changed. |
| `defaults.min_gap_seconds` | `300` | Time between the end of a review and the next automatic one. |
| `defaults.reviews_per_hour` | `12` | Budget per follower; 0 disables reviews. |
| `defaults.min_severity` | `medium` | Minimum severity pushed. |
| `defaults.max_items` | `3` | Items kept from one review, 1 to 32. |
| `defaults.stop_block` | `false` | Let open items block Stop. |
| `defaults.block_severity` | `high` | Minimum severity that can block Stop. |
| `defaults.rechecks` | `false` | Check resolved items in the next review. |
| `defaults.lines_per_delivery` | `3` | Push lines per follower per hook. |
| `defaults.lines_per_hook` | `5` | A follower adds no item line to a hook that has this many, over all followers. |
| `defaults.lines_per_hour` | `12` | Item lines per follower in an hour. |
| `defaults.capture_diff` | `true` | Include the working-tree snapshot. |
| `defaults.initial_context_bytes` | `65536` | Initial transcript tail size in bytes, up to 524288. |
| `defaults.max_reopens` | `2` | How often an item can reopen by itself. Zero sets no limit. |
| `defaults.rotate_after_input_tokens` | `200000` | Start a fresh reviewer when the last model call exceeds this context size, including cached tokens. Zero disables token-based rotation. |
| `reviewers.claude`, `reviewers.codex` | unset | Provider tables for `model`, `effort` and `timeout_seconds`. |
| `defaults.model`, `effort`, `focus`, `timeout_seconds` | unset (timeout 120 s) | Reviewer settings. |

`label` names one follower, on one line of at most 40 characters, without double
quotes, square brackets, control characters or invisible format characters, which are also removed where it is shown. Only `follow` and
`configure` set it, because an older build would refuse a configuration file with
it. It is redacted where it is shown, and stored in the follower's settings only
when there is one.

The retired `profile`, `[profiles]` and `native_args` TOML entries are
ignored. `followers` shows one warning per retired key. Other unknown
keys remain errors, so a setting that an older build does not know must be
removed from the file before going back to that build.

Environment overrides: `SEGUIMI_AUTO_FOLLOW`, `SEGUIMI_RESTORE`, `SEGUIMI_MAX_DEPTH`, `SEGUIMI_MAX_CONCURRENT_REVIEWS`, `SEGUIMI_HOOKS_ENABLED`,
`SEGUIMI_REVIEWER_PROVIDER`, and `SEGUIMI_` plus other setting names. `follow`
and `configure` arguments win over both.

## 11. Origins

seguimi began as a prototype in the Due repository. The standalone binary
owns its reviewer launcher and tests. It uses `claude-wrapper` and
`codex-wrapper` to manage native processes and to read transcripts.

## 12. Plans

The two design subsections below, "Design for the first release" and
"After the first release", are not built. Each part moves into the
sections above when it lands. The smoke checklist and the repository notes
at the end of this section are current.

### Scope of the first release

Decided on 2026-12-04 and recorded in `docs/release-scope.md`: what stays,
what is parked and the order of work. Where the subsections below differ from
that page, the page applies.

### Design for the first release

The principles, the baseline, the parked list and the work streams were
decided on 2026-12-03 and are recorded under Decisions. The design was
reviewed by four independent readers against the code at `6a5daa7`. The first release is the reviewer only: a
follower reads and reports, and never acts for the session.

#### Principles

Three rules come first, in this order. Where two rules conflict, the earlier
one wins.

1. **A follower must not fill the session's context.** What hooks push into
   the followed session is bounded per delivery and per hour. What a tool
   returns is bounded per call. Both are counted.
2. **Simple and focused.** Unless a focus says otherwise, each thing seguimi
   says is one short point.
3. **A tool, not a conversation.** Lines have fixed formats and fixed text
   around the reviewer's words. The same event produces the same line.

The rest of the design follows from these:

- **Silence by default.** A follower speaks when something matters and says
  nothing otherwise. A note that arrives while the work is in progress is
  worth more than a review after it, so a follower checks often and reports
  rarely.
- **Silence can be trusted.** "Nothing to report" is a recorded outcome. It
  is distinct from a review that failed, did not run or could not see its
  target. The session is told when a follower stops working.
- **The session's agent decides.** Items go to the agent. It checks an item,
  then rejects it, fixes it, or asks the user. There is no separate channel
  to the user, except with `tell_user = "verbose"`, which the user turns on.
- **Tunable after creation.** Every setting that controls how much a
  follower says and how often it runs can be changed on a live follower with
  `configure`. The session's agent may do that when a follower says too much
  or too little. Each change is recorded.
- **A follower belongs to a session.** seguimi has no notion of a project. A
  session can be any kind of work, with or without a Git repository. The
  working-directory filter of the tools and the note the setup guide adds to
  a host's instruction file are conveniences. seguimi stores nothing per
  project.
- **Not prescriptive.** When a follower runs and what it looks for are
  settings and a prompt. The defaults fit a general follower and the guides
  give examples. A follower that runs only when asked is a valid setup. Two
  or three followers on one session is the case to design and test for.
- **One shape for output.** Everything a follower reports is an item in one
  envelope. Its prose is Markdown and can say what it needs.

#### Basis

The design draws on three sources: a read of the code at `6a5daa7` by area,
the saved findings of the first day of use (77 findings, all from prototype
builds), and a comparison with the "You should know" plugin of Claude Code.
The plugin facts come from the official documentation and an unofficial copy
of the 2.1.292 plugin. Its timing and back-off numbers were read from that
copy and not observed at run time.

The sources explain the direction. They do not derive the numbers. The saved
findings predate the standalone build and used severities that were never
defined. They hold no tool counts per turn, no failed reviews, no reviews
without findings, no delivery counts and no token counts. The Evidence
columns below say which values are measured, which are copied from the
plugin and which have no evidence yet.

| Point | You should know | seguimi today |
| --- | --- | --- |
| Input | The whole conversation, no tools. | A bounded digest of the conversation, the diff and new commits, and read access to the files. |
| Bar | Long instructions on when to stay silent, with examples. One topic per check. | One sentence. Up to 32 findings per reply. Severity levels are named and not defined. |
| Timing | Every sixth step inside a turn. Short turns get no check. | Every turn end, 15 tool calls or 300 seconds. A turn-end review starts after the turn, so its findings arrive with the next prompt. |
| Back-off | Skips 1, 2, 4, 8, then 16 checks after the third ignored note in a row. | None. Six reviews an hour, which a busy session spent in 6 to 10 minutes. |
| Output | A headline, one of two tags and a short explanation, or an explicit "none". | Severity, title, detail, evidence and a fingerprint. An empty reply and a blind review look the same. |
| Audience | The user, who must relay a note to the agent. | The agent, through hooks. |
| Memory | Recent headlines and topics the user already knows go into every check. | The reviewer is not told what was dismissed. |

#### Baseline

The baseline is the set of features the first release must have. It is the
behaviour of "You should know" with five additions: the follower can read
the files and check a claim, its items go to the agent, a focus can redirect
it, it works in Claude Code and Codex with a reviewer from either provider,
and it says when it is not working. Work outside the baseline is parked or
goes to a feature branch (see Work streams).

| In the baseline | Where |
| --- | --- |
| The fixed instructions: the bar, what to leave out, at most three items, defined severities, the kinds `finding` and `note`. | The default follower |
| Timing: the mid-turn trigger, a floor, a gap, an hourly budget, and reviews on request. | The default follower |
| Delivery to the agent with limits per hook and per hour, and status lines with fixed text. | The default follower |
| Memory of what was raised and how it ended, and back-off when reviews are rejected. | The default follower |
| Recorded outcomes, error classes with retry, marked cuts and coverage. | Trustworthy silence |
| Every follower of a session returns after a reload. Registration does not depend on one hook. | Sessions and followers |
| A focus, live tuning with `configure`, two or three followers, both hosts. | Built |
| A review log, `seguimi report`, a `review_now` that can wait, and closing several items in one call. | Measurement, Trustworthy silence, Items |
| The item envelope and its names. A version field in the follower files. | Items |

Parked features keep their code and their tests. Each is off by default or
left out of the guides, as its row says. Each returns by its own decision.

| Parked | State | Reason |
| --- | --- | --- |
| Stop block | Built in round A4. `stop_block` defaults to off. | The plugin never blocks. It is the one place where seguimi forces a turn. |
| Rechecks and `disputed` | Built in round A4. `rechecks` defaults to off. `resolve` then creates no pending recheck. A point raised again after `resolved` reopens its item, at most `max_reopens` times (default 2). At the limit the item stays resolved, and the session is told once to ask the user. Later repeats are dropped and recorded. A stored `disputed` item counts as closed and is not pushed. | A recheck is a review of the fix, and the design avoids the review, fix, review loop. |
| `offer` delivery | Still accepted. Not in the guides. | The waiting line does the same job. |
| Following a session other than the caller's | Still works. Not in the guides. Status lines and back-off apply only to a follower owned by the session it follows. | Not what the baseline is tested for. |
| Resources | They answer reads, and the URI in a line is the id that `item` accepts. List-change and update notifications are still sent. Not in the guides. | Listing and reads are verified in both hosts. Subscriptions and list changes are not (issue 7). Tools and hook lines are the interface. |
| A follower that moves on `/clear`, and a status line about it | Not built. | Both need a live probe of what the host sends. |

`adopt` is not parked. It stays in the `patterns` guide as the way to take
over an inactive follower. The hint in a `follow` result names at most three
inactive followers and gives a count of the rest.

#### The default follower

**Fixed instructions.** The prompt starts with a fixed head: the marker line
and the sentence after it. The head never changes. The recursion guard
(section 4) matches the head, and also the whole prefix of build 0.1.0, so
reviewer transcripts written before the change still count. A test pins
both. Section 4 and `docs/reference.md` change with it. Everything after the
head can be tuned and holds the `{max_items}` placeholder.

The same for every follower: the head, the safety rules, the reply shape,
the item limit, checking before reporting and the handling of "Already
raised". The bar and the leave-out list are defaults. They apply where a
focus is silent.

The text is in `src/prompt.rs`, with four paired examples (report this, leave
that out). The examples are generic. Pairs from saved findings can replace them
during the trial, when the wording is tuned. The size of the whole text is part
of the measured prompt.

The prompt body has two things the text relies on. A `Trigger:` line says which
trigger started the review and whether the turn is still running. And every
place where seguimi shortened a message, a tool result, the activity or the diff
is marked.

**When a review runs.** These are starting values. The trial sets the final
ones from measured cost and outcomes.

| Setting | Today | Design | Evidence |
| --- | --- | --- | --- |
| `tool_calls` | 15 | 15. The mid-turn trigger is the one whose items can arrive before the agent reports. | None. Settled by the time from review start to delivery, per trigger. |
| `min_tool_calls` (new) | None | 3. No automatic trigger starts a review until the session has made this many tool calls, not counting seguimi's, since the last review, or the working tree has changed. The count runs across turns. A prompt alone starts nothing. Zero removes the floor. | None. Settled by tool calls per review and the share of reviews with no items. |
| `turn_end` | Every turn | On, subject to the floor. A turn below the floor is kept and reviewed with the next one. | Short turns were reviewed on the first day; the count was not saved. |
| `interval_seconds`, `idle_seconds` | 300 | 300, subject to the floor. | None. |
| `min_gap_seconds` (new) | None | 300, counted from the end of the last review. `review_now` ignores it. | A replay at 180 seconds cuts the busiest recorded hour from 12 reviews with findings to 6. 300 is not measured. |
| `reviews_per_hour` | 6 | 12, which is what the gap admits. It is a backstop, not the pacing. | None. The cost of a review is measured in round A3 before this default changes. |
| seguimi's own tool calls | Do not count toward any trigger. Their activity stays for the next review. | Same. | Issue 56. |

- A trigger is one turn end, one batch of `tool_calls` or one interval. A
  trigger inside the gap or without budget stays pending and starts one
  review when the gap ends or a slot frees. It is recorded once, with its
  reason, and shown in `followers`.
- Gap and budget are computed from saved review times, so a reload does not
  reset them.
- With every automatic trigger off, a follower runs only on `review_now`.
- A failed review does not use a budget slot. The retry delay bounds
  failures (Trustworthy silence).
- A follower file holds every setting it had, and does not record which were
  chosen. So an existing follower keeps its stored `min_severity` and
  `reviews_per_hour`, and takes the defaults of the settings that are new.

**Back-off.** A follower slows down when its reviews are rejected. A review
is rejected when every item it produced was dismissed, was dropped as a
repeat, or was a finding that was pushed and left untouched through two
later user prompts. A repeat at the reopen limit keeps its review from being rejected.
A note needs no action, so an untouched note does not
count. Let `n` be the number of rejected reviews in a row, up to 7. For `n`
up to 2 nothing changes. From 3, the follower skips `2^(n-3)` triggers
before each review, which is 16 at most. Only triggers that pass the floor
count. An item that is resolved or acked, a `configure` with a new focus
and a `resume` set `n` to 0. A review that returns no items lowers `n` by
one, so a follower at the limit can recover. `review_now` ignores back-off.
When back-off starts, the session gets one status line. The rule is copied
from the plugin, adapted to count reviews. The saved findings cannot test
it: 2 of 77 items were dismissed. The trial includes a follower that is
ignored on purpose.

**Memory.** Each review's prompt has an "Already raised" block, in this
order: the follower's open items, those that were pushed first, because with
`quiet` delivery nothing is pushed; its most recent
dismissed items, up to 20, each with its fingerprint and a reason cut to
160 bytes; its acked items; its most recent resolved items, up to 10, as
fingerprint and title only; and the titles of open items from the session's
other followers. The block is about 8 KiB at most. A reviewer conversation
that starts fresh (after a rotation, a change of provider, model or effort,
a change of directory or a failed resume) gets it whole, and a resumed one
gets only the changes. It replaces today's seed and is how a follower
learns what was dismissed and what was fixed. In the baseline it is built
from the follower's items. The reason of a closing action is stored on the item.

**Delivery.**

| Setting | Today | Design | Evidence |
| --- | --- | --- | --- |
| `max_items` | Built in round A5 | 3. The follower keeps the first three and records how many it dropped. | The plugin allows one topic per check. Three is not measured. |
| `min_severity` | `low` | `medium`. Lower items are stored and listed by `updates`, and are not pushed. | 42 of 77 saved items were low, under levels that were not defined. The trial counts how many such points are still reported. |
| Push order | Oldest first | Highest severity first over all followers of a session, then oldest. | None. |
| After a tool call | Every pushed item can arrive | Unchanged. Holding items below `high` until the next prompt is an option for the trial, judged by the items pushed, by hook event. | 30 of the 35 saved items at `medium` or above were `medium`. |
| `lines_per_delivery` | 3 per follower per hook | 3 per follower. `lines_per_hook` (new, default 5) limits the item lines of one hook across followers. Each follower has its own value, because a hook reads only what is saved. Past either limit, one waiting line follows. | None. |
| `lines_per_hour` (new) | None | 12 item lines per follower, Stop blocks included. Past it, that follower's item lines stop and one waiting line an hour replaces them. | None. Settled by the bytes seguimi adds per session hour. |
| Stop block | As designed | Parked: `stop_block` defaults to off. When on, it blocks once per finding and once more after each reopen. Only findings block. | None. 5 of 77 saved items were `high`. |
| Item line | `[seguimi] reviewer finding, verify before acting. {severity}: {title} ({uri})` | `[seguimi] reviewer {kind}, verify before acting. {severity}: {title} ({uri})`. An item with no severity leaves out `{severity}:`. | |
| Waiting line | None | `[seguimi] status, not a review item. {n} item(s) waiting, highest severity {severity}. Call updates.` | |
| Status line | None | `[seguimi] status, not a review item. Follower {id} {condition}. {action}` | |

An item line stays a headline with the detail on request. An item with no
severity is treated as `medium` for `min_severity` and for the push order.
A status line has fixed text only, with no reviewer or provider prose.
Status lines arrive with a user prompt, at most one per hook and four an hour
for all of a session's followers. One that says that a reviewer stopped working can
also come after a tool call (decided after the trial started, issue 125). A
condition that returns within an hour of clearing is announced after that
hour, if it still holds.
Status lines and waiting lines do not count toward the item line limits.

The `items` guide tells the agent what to do with an item: check it first.
Then reject it with a reason, fix it quietly when the fix is small and
inside the ask, fix it and tell the user when it changes behaviour or
corrects something they were told, or ask the user with options. A note
needs no action: the guide asks for `ack` when it was useful and `dismiss`
when it was not. A flag set by the reviewer to mark an item for the user was
considered and left out: the agent decides.

The `patterns` guide gets a table for tuning a live follower. Status lines
about back-off and a spent budget point to it.

| Sign | Change with `configure` |
| --- | --- |
| Items about things that do not matter | Narrow the focus. Raise `min_severity`. Lower `max_items`. |
| Too many reviews for the work done | Raise `min_gap_seconds` or `min_tool_calls`. Turn off `turn_end`. |
| Items arrive after the work is reported | Lower `tool_calls` or `min_gap_seconds`. |
| Reviews wanted only at chosen points | Turn off every automatic trigger and call `review_now`. |
| A problem was missed | Check `followers` for coverage, held triggers and failures first. Then widen the focus. |
| The budget is spent | Raise `reviews_per_hour`, or raise `min_gap_seconds` so that it lasts the hour. |
| The line limit is spent | Narrow the focus, or raise `lines_per_hour`. |
| Back-off started | Change the focus, or call `resume` to clear it. |

The agent may change these settings on its own. It tells the user when it
pauses or removes a follower.

#### Items

An item is one thing a follower reports. The envelope is generic: a kind, a
title and Markdown prose, with three optional fields.

| Field | Meaning |
| --- | --- |
| `kind` | A short string. `finding` and `note` in the first release. An unknown kind is stored and shown as given. |
| `title` | One sentence that states the point. |
| `detail` | Markdown prose. It can say whatever the kind needs. |
| `severity` | Optional. `critical`, `high`, `medium` or `low`. A note may have none. |
| `evidence` | Optional. Free text, or a list of `{path, line?}`. |
| `fingerprint` | Optional. A stable name for the point, chosen by the follower. |

The length limits are in the instructions. Storage keeps its own bounds
(200 characters for the title, 1,600 bytes for the detail) and marks what it
cut. The mark is new: today the cut is silent.

Every kind has the same statuses: `new`, `delivered`, `acked`, `dismissed`
and `resolved`. Two more exist outside the baseline: `disputed`, with the
parked rechecks, and `expired`, which the journal's retention sets. One
rule depends on the kind: only a `finding` stays open after delivery, and
only a `finding` is subject to the parked Stop block and rechecks. An item
is open while it is `new`, and a finding also while it is `delivered`. For
any other kind `delivered` is closed. `acked` is closed and is still shown
to the reviewer.

The kinds planned for later fit the envelope unchanged:

| Kind | `title` | `detail` | Other fields |
| --- | --- | --- | --- |
| `finding` | The defect or gap. | What is wrong, where, what was checked. | Severity, evidence, fingerprint. |
| `note` | The fact. | Why the agent should know it. | Severity optional. |
| `answer` (later) | The question that was asked. | The answer. | None. |
| `summary` (later) | The period it covers. | The summary. | A fingerprint names it, so a new summary replaces the old one. |

A reply has `items` and `coverage` (`level` and `reason`), and `rechecks`
only when the parked rechecks are on. The schema that both CLIs receive is
strict, so every property is required and the optional ones may be null.
The schema changed once, in round A5.
The parser stays tolerant: it accepts `findings` in place of `items`,
treats a missing kind as `finding`, records a missing coverage as `unknown`
and accepts `low` and `rechecks`. The follower keeps the first `max_items`
items and records how many it dropped. A new item whose fingerprint matches
a resolved item reopens it, up to `max_reopens` times. One that matches a
dismissed item is dropped, and the drop is recorded. One that matches a resolved
item at the limit is reported once and then dropped (section 8). The reopen and the record of drops are built.

Names. A generic envelope under the name "finding" would mislead, and the
kind `note` collides with names that mean other things today. The renames
landed together in round A4, while there are few users, except the reply key,
which changes with the schema in round A5. The old names are accepted until
the first release and removed before it.

| Before round A4 | Name |
| --- | --- |
| Tool `finding` | `item`. It accepts an id or a URI. |
| `seguimi://findings/{id}` and `seguimi://followers/{id}/findings` | `seguimi://items/{id}` and `seguimi://followers/{id}/items`. Resumed sessions hold the old URIs, so they stay readable until the first release. |
| Action `note`; fields `notes`, `notes_limit`, `notes_remaining` | `comment`; `comments`, `comments_limit`, `comments_remaining` |
| Setting `notes_per_delivery` | `lines_per_delivery` |
| The finding schemas and the `findings` guide | `item` schemas and the `items` guide |
| Reply key `findings`, the prompt tail and the recheck block | `items`, with the schema change in round A5 |
| Server instructions, Stop and offer lines | Reworded to "item" |
| Assignment name `journal` (issue 25) | `summary`, because "journal" is the store |

`ack`, `dismiss` and `resolve` accept `text`, stored as the reason, and
`ids` for several items in one call (issue 68). `updates` rows gain `kind`.
Every setting has a one-line description in the settings schema. The
follower files gain a `version` field in round A4, so a later build can
tell their format.

#### Measurement

The review log and its report are built. They are the record for the trial,
for the first principle and for the release checklist. A trigger below the floor
is not recorded, because its activity goes to a later one.

The figures are in the journal. The review log is an append-only file in the
state directory for what the journal could not take, and for servers without
it. Both use one JSON line per event:

| Line | Fields |
| --- | --- |
| `review` | Time, follower, directory, trigger, tool calls since the last review, whether the trigger was held and why, start and end, outcome, error class, coverage, tokens, prompt size, item count. |
| `delivery` | Time, follower, hook event, lines, bytes. |
| `tool` | Time, session, follower when the call names one, tool, lines and bytes of the result. |

`seguimi report [--days N] [--json]` prints counts only. The default is 7
days and at most ten followers, the busiest first, with totals for the rest.
Per follower and per session it gives: reviews by outcome, trigger and error
class; held triggers; tool calls per review; tokens and prompt size per
review; the share of reviews without full coverage; items by kind, severity
and status; rejected reviews and back-off; the time from the start of a
review to the push of its items, per severity and per trigger; items
pushed, by hook event; and the lines and bytes added to the session per
hour, by hooks and by tool results.

Tool results are bounded per call. `updates` and item reads are paged and
bounded today. `followers` lists live followers and at most ten inactive
ones, with a count of the rest. `review_now` with `wait_seconds` returns the
outcome and counts.

#### Journal

The journal is a SQLite store that replaces the follower files. It records
what was found, what was done about it, what each review did and what seguimi
put into the session.

`src/journal.rs` has the schema, the version policy and the follower
operations. It does not use the types of the follower or of the hosts.
`Store` in `src/state.rs` keeps followers in it and reads the files of older
builds until they are imported. Followers, items and reviews are stored as JSON
documents. Followers and items have generated columns for what is queried.

| Table | Rows |
| --- | --- |
| `followers` | Definition, owner, target, settings, saved reviewer conversation, transcript checkpoint, commit mark and pause flag. |
| `items` | The envelope, status, originating review and transcript range. |
| `item_events` | One row per change to an item: created, delivered (with the hook event), read with `updates`, blocked a Stop, acked, dismissed, resolved, reopened, recheck verdict, disputed, expired, comment. Each has a time, an actor (follower, session, hook or server) and optional text: the reason, the comment or the hook event. |
| `reviews` | One row per attempt. `entry` is what `seguimi report` reads: a line like those of the review log, with the transcript range. `doc` is the review as `followers` shows it, with the coverage reason, error text, warnings and provenance. A `skipped` or `cancelled` attempt has no `doc`. An imported review has no `entry`, because the review log has it. |
| `follower_events` | Created, restored, not restored (with the reason), adopted, paused, resumed, configured (with the changed settings), error, budget spent, back-off started or ended, and a trigger that has to wait, with its reason. A trigger that back-off skips has a row in `reviews` instead. `followers` has the time of an `unfollow`. |
| `session_io` | One row per hook output and follower, and per seguimi tool result: time, session, follower, hook event or tool, number of items, lines and bytes, as a line like those of the review log. A hook saves it with the items it prints. A row that finds the journal busy goes to the review log. It is the measure for the first principle. |

- **Pointers, not copies.** An item and a review store the transcript range
  they came from. The journal does not copy the ask or any transcript text.
- **Version.** The schema version is SQLite's `user_version`. Migrations run
  forward only, and only servers run them. The version is read again in every
  write transaction, because a newer server can migrate the journal while an
  older one runs. A server that finds a newer version than it knows does not
  write and says so in `followers` and on standard error. Version 1 is fixed
  when the branch merges.
- **Catch-up.** A fresh reviewer conversation also gets the follower's last
  ten reviews that were not cancelled, one line each: time, trigger, outcome
  and coverage. The activity itself is read from the transcript, as today.
- **Retention.** A server start removes what is older than `retention_days`
  (default 30), after the import. Closed items go with their events. An open
  or disputed item becomes `expired`, and is removed after another
  `retention_days`. A new report of its point reopens it. A follower that was
  not used for that long is removed with its history, unless a server holds
  its lease. This applies to imported followers too, whose files stay in
  `followers/imported/`. `reviews`, `follower_events` and `session_io` rows
  follow the same limit, except the last ten reviews of each follower. `unfollow` hides the follower from every
  read, and retention deletes its rows, so the report keeps its figures.
- **Report.** `seguimi report` reads the journal and does not create it. It also reads the review log, which servers
  without the journal still write. The log also takes what the journal does
  not: a review or a row of session input that finds it busy, and a review that
  ends after `unfollow`. The log is not imported, and an imported review has no
  `entry`, so each review counts once. The figures from the journal go back no
  further than `retention_days`.
- **What stays in files.** Registrations, breadcrumbs, `servers/`,
  `reviewer-sessions/`, review-process records, the auto-follow lock and
  leases. `followers/leases/` and its lock files
  keep their paths, so a lease held by an older server still excludes a new
  one. The import takes the old stripe lock of each follower, because an older
  server edits an inactive follower under that lock alone. Session identity is
  the class of defect that has returned most often, so registrations did not
  move in the same change.
- **Hooks.** A hook opens the journal without creating or migrating it. It
  reads only the items that it can print, through an index, because a follower
  can have thousands. It writes only when it prints something, or drops reviews
  that the user no longer wants to see, in one `BEGIN IMMEDIATE` transaction
  with a 50 ms busy timeout. If the journal is absent, older, newer or busy, the hook prints no
  item lines and exits 0. The reload line of the upgrade table is the one
  exception. A `UserPromptSubmit` hook sends it at most once an hour per
  session, and a file in `reload-told/` records when. A session
  with a reviewer record gets no output when the journal cannot be read. The
  follower's server counts user prompts since an item was pushed, from the
  transcript.
- **Servers.** A server runs on one thread, so a single attempt waits at most
  100 ms for the store. The follower task keeps a finished review and tries a
  busy store again every second, until it is free or the follower is stopped.
  Meanwhile `followers` shows the state `waiting_for_store`. Known limit: a
  finished review is lost if its server stops while the store is busy. The
  next review asks the reviewer to report again what was not recorded.
  The server does other work in between. A tool call reports that the store
  is busy. The import and the retention pass commit one follower at a time.
  Hook time under a held write lock is measured and recorded under Status.
- **Files.** `journal.db` and its `-wal` and `-shm` files have mode 0600, like
  the other state files. A damaged journal is left in place, and the error says
  how to move it aside and how to bring back imported followers. The server
  starts anyway, its tools return that error, and the startup pass logs it once.
  Servers use `checkpoint_fullfsync`, because a plain sync on macOS does not empty
  the drive's cache. A commit between checkpoints uses a plain sync, so a power
  failure can lose the latest changes but not damage the file. A server never
  opens untracked files in the state directory for a review, because closing the
  journal's files would drop its locks on them.
- **Upgrade.** A server started by a build with the journal imports every
  follower file, one follower per transaction, holding that follower's lease.
  It then moves the file to `followers/imported/`. A file that is still in
  `followers/` replaces what the journal has: either an import was
  interrupted, or an older build continued with the file. A file whose lease
  is held stays. Whichever server next takes the lease imports it first, so
  the owning session's startup pass does so when it restores the follower.
  Until then the follower is read from its file: it counts as a saved
  follower for auto-follow, `followers` shows it as `leased_elsewhere`, and a
  change to it is refused with a request to reload its session. Without a
  lease on the file, a change imports it first. An imported
  follower is marked until a server with the journal takes it, or until the
  owning session has such a server, whether it restores the follower or not.
  A server clears the mark of every session of its host process within seconds,
  because a shared Codex process has several. A hook does not ask for a reload
  because of the mark in the first 30 seconds after the session started or was
  resumed.
  Known limit: `unfollow` in an older server removes the records that tell the
  reviewer sessions of imported followers from ordinary ones. The next review
  of each follower writes its record again. Until then the reviewer prompt at
  the start of the conversation still counts for the depth limit. Hooks run the installed binary, so
  they read the journal from the moment of the install. The intended results:

  | Case | Result |
  | --- | --- |
  | A session reloads after the install | Its server imports, restores its followers and clears the mark. |
  | A session has not reloaded | Its older server keeps its lease and its files. Its reviews are not delivered. A hook whose session owns a follower that an older server runs, or an imported follower that is still marked, prints one status line asking for a reload. This line repeats until the reload, at most once an hour. |
  | `follow` on an older server after the import | It writes a follower file. The next new server imports it. |
  | A hook runs before any new server has started | The journal is absent. The hook prints the reload line if an older server runs a follower of its session, and nothing else. |

  `dev/migrate.py journal` asserts each row with state written by the last
  build before the journal.
- **Rollback.** An older build does not see imported followers. Close every
  session that uses seguimi, move `journal.db` and its `-wal` and `-shm` files
  to another folder, install the older build, and move the files in
  `followers/imported/` back to `followers/`. A later upgrade then imports
  them again instead of using the old journal. The followers return as they
  were at the import, without those that were unfollowed since. Later changes are lost. `dev/migrate.py journal` tests
  this once.

#### Trustworthy silence

- Every review ends in a recorded outcome: `items`, `nothing`, `failed` or
  `cancelled`. `followers` shows the last outcome, its coverage and the
  time, so "nothing to report" can be told from "did not look".
- Coverage is the reviewer's judgement of whether it saw what the review is
  about: the changed files and the paths named in the focus. A path is
  named in the focus when the focus text contains it and it exists under the
  working directory. A file counts as seen when the reviewer could open it,
  whether or not the prompt shows it. A changed file with a private name
  (section 7, Prompt) counts only when the focus names it. One that a deny rule of
  the user blocks does count. seguimi marks every cut, so the reviewer can read a
  shortened file back and knows what it did not see. A cut the reviewer
  could read back and a denied call on any other path are warnings and
  leave coverage alone. seguimi lowers coverage itself in two cases: to
  `partial` when a read of a changed file or of a path named in the focus
  was denied, and to `none` when the review had no activity and no diff. A
  reply without coverage is recorded as `unknown`.
- Tool calls that the reviewer's CLI denied are read from its result and
  stored as review warnings (issues 64 and 65). The guides state what a
  reviewer can read for each provider.
- The session is told about a follower's condition in a status line, once
  per condition until it clears:

  | Condition | Line ends with |
  | --- | --- |
  | Two reviews in a row failed, with the class of error | Tell the user. |
  | The follower task ended unexpectedly | Tell the user. |
  | A follower was not restored after a reload, or the session needs a reload | Tell the user. |
  | A review had coverage `none`, or two reviews running had `partial` | Check `followers`. |
  | The budget or the hourly line limit is spent, with the time it returns | See the tuning table. |
  | Back-off started | See the tuning table. |

  `quiet` delivery holds back item lines. The first three conditions are
  sent under `quiet` too, because nothing else would report them.
  `followers` shows every condition.
- A new follower's first completed review is reported in one status line
  with its outcome, so the agent can confirm that following works.
- A failed review does not mark its inputs as seen and does not use a
  budget slot, and its error has a class. After two failures in a row of
  either class the session gets the failing line. Two errors in a row of a
  permanent class (sign-in, CLI flags, a missing sandbox, an unsafe path) put the
  follower in `error` until `configure`, `resume` or `review_now`. A
  transient class (a timeout, the network, a rate or usage limit) keeps the
  follower running: it retries on the next trigger no sooner than 5, 15 and
  then 60 minutes after the last failure, and a success clears the count.
  `review_now` ignores the retry delay.
- `follow` and `configure` return the reviewer's provider and how it was
  selected, so the agent can say who will see the session's content before
  the first review. `review_now` takes `wait_seconds` and returns the
  review's outcome if it ends in time (issue 66).
- `follow` and `configure` reject unknown keys.

#### Sessions and followers

- **Reload.** Every follower a session owns comes back after a reload, not
  only the most recently active one. One that cannot come back records the
  reason and is reported in a status line.
- **Registration.** Any hook event registers its session when the
  registration is missing, so one missed SessionStart hook does not leave a
  session unknown. A main session started with `--agent` is registered and
  gets its lines. Only a real subagent stays silent, after a live probe of
  what tells the two apart. The error from `follow {}` in an unregistered
  session names the likely causes (issues 75 and 76).
- **Inactive followers.** `unfollow` accepts an inactive follower whose
  lease is free.
- **Session change inside one host process.** Claude Code can start a new
  session in the same process, for example with `/clear`. A follower does
  not move to the new session. Telling the new session that the earlier one
  had a follower, and moving the follower, both wait for a live probe of
  what the host sends. Both are parked.
- **Outside a Git repository.** A review uses the transcript activity alone.
  This works today and gets a test and a line in the setup guide.
- **Directories.** One directory does three jobs: the working-tree
  snapshot, the reviewer's working directory and sandbox root, and the key
  of the saved reviewer conversation. All three follow the directory of the
  session's most recent transcript record that names one. A change of
  directory starts a fresh reviewer conversation with the whole "Already
  raised" block, and `followers` shows the change. This is built (section 4).
  Each review log line records its directory. If the trial shows sessions that
  alternate between directories, one saved conversation is kept per directory.
  Resume after a change of directory is probed on both CLIs before that.
- **Subagents.** Work done by a session's subagents is not in the activity.
  Its file changes appear in the snapshot. This stays a known limit.

#### Layers

seguimi runs a loop, not a single agent turn. An event arrives, context is
gathered, a reviewer takes a turn on standing instructions, and the result
is recorded and the session made aware of it. The code is to be organised in
four layers, so that a new feature has an obvious place.

| Layer | Responsibility | Modules |
| --- | --- | --- |
| Hosts | MCP tools and resources, the hook adapter, installation | `mcp.rs`, `resources.rs`, `hook.rs`, `plugin.rs`, `report.rs` |
| Advisor | Standing instructions, what context a turn needs, the reply format, and what a reply means | `follower.rs`, `state.rs`, `findings.rs`, `documents.rs`, `prompt.rs`, `coverage.rs`, `backoff.rs`, `changes.rs` |
| Loop | Events, pacing and budget, starting, cancelling and resuming turns, the record of each turn, and the limits on what reaches the session | `turns.rs`, `delivery.rs`, `health.rs`, `log.rs` |
| Runner | One agent turn with one provider under a fixed policy | `reviewer.rs`, `deny.rs` |

- A layer may use the layers below it and never one above it. Transcript
  reading, redaction, configuration and storage primitives serve all four.
- The loop and the runner together are the engine. It treats an agent turn as
  a request and a response, started by an event. seguimi is an advisor built
  on the engine: it reads and reports.
- A worker, which does work in a session, would be a separate product on the
  same engine. seguimi stays read-only.
- The limits on what reaches the session belong to the loop, so that nothing
  built on it can go around them.
- The policy of a turn is fixed by the product, in code. seguimi has one, the
  read-only reviewer policy, and no setting loosens it. Imported Claude deny
  rules can only make it stricter.

The interface of the engine is designed to be strict about what goes in and what
comes out. Not all of it is built, as the end of this section says:

| Request | Response |
| --- | --- |
| The event that started it, with bounded details | The outcome: replied, failed, skipped or cancelled |
| Standing instructions | The reply, checked against the format the product asked for |
| Named pieces of context, each with a size limit | Tokens, duration and warnings |
| Provider, model, policy and limits | The provider conversation that the next turn can resume |

Events can come from a host hook, a followed transcript, a timer or a request.
Following a transcript needs a session format that seguimi can read. Other
sources, such as a file change, a Git hook or a command, are issue 23.

The engine is a library. It runs inside the process that uses it, which for
seguimi is the MCP server of a session, so it runs only while that session is
open. Events that arrive with no session open would need a service or a new
process for each event. That is a choice for the product that needs them.
seguimi does not.

The modules follow this, and none uses a layer above its own. `follower.rs`
drives the loop: `Turns` in `turns.rs` says when a turn is due, takes it, and
returns a `Response` for a `Request`. One part of the design is not built yet:

- **Named pieces of context.** The request carries a finished prompt, which
  includes the event and the standing instructions. `follower.rs` and `prompt.rs`
  cut each piece of context to its limit. Named pieces with their own limits come
  when something else uses the engine.

`delivery.rs` is the only way into the session. `hook.rs` chooses what to say and
calls it, and it checks the limits and writes the output. Tool results are not
part of it.


1. New code follows the layers.
2. The engine becomes a workspace crate when there is a second use for it,
   such as outside events (issue 23) or another product. Whether it then
   shares code with Due, which can also run a single agent turn, is decided
   at that point.

#### Work streams

Three streams run side by side.

**A. Baseline.** Small rounds on `main`, each reviewed and installed. A
defect reported from use is fixed in the next round, ahead of the round in
progress.

| Round | Content |
| --- | --- |
| A1. Silent failures | Error classes, retry and the status lines for failing and ended followers (issue 72). Marks on every cut (issue 74). Unknown keys rejected (issue 73). Denied reviewer calls as warnings, and the read boundary in the guides (issue 65). The follower definition keeps unknown fields through a rewrite. |
| A2. Sessions | Every follower returns after a reload, and one that cannot says so (issue 71). Registration by any hook, the `follow` error text and `--agent` sessions (issues 75 and 76). `unfollow` of an inactive follower, the bounded `followers` list and the bounded `follow` hint. The test and guide line for a session outside Git. Directories (issue 80). Small fixes: issues 56, 69 and 67. |
| A3. Measurement | The review log and `seguimi report` (Measurement). `review_now` with `wait_seconds` and the provider in `follow` results (issue 66). A baseline with today's defaults is recorded under Status. |
| A4. Names and parking | The rename. The `version` field. `text` and `ids` on closing actions (issue 68). The Stop block and rechecks off by default, with the reopen by fingerprint and its limit. |
| A5. What a follower says | The fixed head and the guard. The instructions and the `Trigger:` line. The reply schema, changed once after a live probe with both CLIs (issue 64). `max_items`. Coverage. The "Already raised" block and the record of dropped repeats. The `items` guide. |
| Loop | The loop is separated from the advisor, with no change in behaviour (Layers). |
| A6. When it runs and what arrives | The floor, the gap, the budget and held triggers. The line limits and the waiting line. `delivery.rs` becomes the only way into the session. The first-review line. Back-off. The tuning table in the guides. |

New stored fields are additions to the follower files: the last outcome,
the failure count and class, condition flags, the reason of a closing
action, `kind`, coverage, review times, the push time and hook event of each
item, the number of user prompts since the push, the time of the last
waiting line, the time a condition cleared, a review number on each item,
the repeats a review dropped, the count of rejected reviews, and the review
at which the saved reviewer conversation last received the block. The time
of a status line is kept with its condition in the follower file. A build ignores a field it does not know when it reads a file. Before
round A1 it also drops that field when it rewrites the file, so sessions
reload after each install, as the install procedure requires. From round A1
the definition keeps unknown fields through a rewrite, and each round states
what a build does when a field it wrote is missing.

**B. Journal.** One branch, `feat/journal`, with a draft pull request.
`main` is merged into it and it is never rebased. The order on the branch:
the store behind today's read and update interface, with no change to
tools, documents or behaviour; the test fixture, which reads and seeds
follower files directly, ported after round A4 so that the same tests pass;
then the import, the upgrade results, retention, `session_io` and the
report reading the journal. It merges when the tests and `dev/migrate.py`
pass.

**C. Verification.** No code changes. The live smoke matrix on the
installed build (issue 4), repeated after round A5. The cost numbers from
the review log (issue 20). Live Linux (issue 12). Results go under Status.

Later large features each get a branch of their own when they are started:
the follower move on `/clear`, and the work under "After the first release".

**Trial.** Two weeks of normal use on both machines, counted from the
install of round A6. A later change to the stored format or to the reply
schema restarts the count, so the journal merges before the count starts or
restarts it. The trial covers several kinds of session, at least one of
them not code, at least one session with two or three followers, one
follower that is ignored on purpose, and one session that changes
directory. The report's numbers are recorded under Status and set the final
defaults.

**Release work.** Recommended models and effort from the measured cost
(issue 20), a list of supported CLI versions, and publishing.

Issue 60 maps to this plan as follows.

| Issue 60 | Where |
| --- | --- |
| Used on several kinds of projects | In progress on five projects; judged in the trial. |
| A plain `follow` gives good reviews; most findings are about the code; reviewers rarely interrupt for something that does not matter | Rounds A5 and A6; judged in the trial. |
| Decide whether focused reviews (issue 25) are needed | Decided: no. A focus is a prompt and the guides give examples. |
| Two weeks of normal use | The trial. |
| A Codex reviewer after a Codex reload (issue 4); live Linux (issue 12) | Stream C. |
| Cost measured, with recommended models and effort (issue 20) | Round A3 and stream C; the recommendation is release work. |
| Install and update commands (issue 3) | Done. |
| A version number in the saved state | Round A4, as a field in the follower files. The journal has its own schema version. |
| A `tower-mcp` release | Done. seguimi uses 0.30.3 from crates.io. |
| A README | Done. |
| "Not needed for the first release": SQLite storage (issue 21) | Open. Issue 21 is stream B. Whether the release waits for it is decided when the branch is ready to merge. |

#### Decisions

Decided by the owner on 2026-12-03:

- The three rules and the principles that follow from them: the agent
  decides and there is no separate channel to the user, a follower can be
  tuned after creation, a follower belongs to a session, tasks unrelated to
  the session are not forced in, two or three followers is the case to plan
  for, and the journal points at transcripts and does not copy them.
- The first release is the reviewer only.
- The baseline and the parked list above. The Stop block, rechecks with
  `disputed`, and `offer` delivery are parked.
- Stream A: fixes and baseline rounds on `main`, with defects from use
  first. Stream B: the journal (issue 21) on a long-lived branch that takes
  merges from `main` and is never rebased. Stream C: live verification.
  Later large features each get a branch of their own.
- The journal is not in the baseline. The follower files get a version
  field now.
- `seguimi report` and issues 66 and 68 are in the baseline.
- `finding` is renamed to `item` now. The old names are accepted for a
  while.
- A follower does not move on `/clear`. Moving it needs a live probe and its
  own decision.
- A list of supported CLI versions is release work.
- `adopt` stays, because it is the only way to take over an inactive
  follower.
- A reviewer uses the session's own provider by default. Reviewing with the
  other provider is a setting (issue 89).
- The code is organised in layers (Layers), with an engine that seguimi uses as
  an advisor. A worker would be a separate product, and seguimi stays
  read-only.

Design choices made in this document, confirmed with it:

- The old names are accepted until the first release and removed before it.
- `min_severity` is `medium`, and a note may have no severity.
- Registrations stay in files.
- With rechecks parked, a resolved item reopens by fingerprint up to
  `max_reopens` times.
- Retention and `expired` arrive with the journal. Until then the follower
  files keep the cap of 500 items.

Still open:

- Whether the first release waits for the journal. This is decided when the
  branch is ready to merge.
- Whether a session needs a shared hourly limit across its followers. This
  is decided from the trial's numbers.
- The final value of every default marked "None" or "not measured" under
  Evidence. The trial sets them.

### After the first release

These are not part of the first release. Each needs its own decision.

- **Items shared between sessions (issue 22).** The first journal schema
  has one owner per follower. A later schema version can add subscriptions,
  with delivery state per subscribing session.
- **Assignments beyond review (issue 25).** `pair` gives proactive
  suggestions and tracks progress against the stated plan. An `ask` tool
  lets the main agent question a follower, which answers from its running
  context within the budget. `summary` keeps one living summary of the
  session. They add the item kinds `answer` and `summary`. Focused review
  presets are not planned: a focus is a prompt, and the guides give examples.
- **Support for other CLIs.** Being researched.
- **General transcript handling.** Other projects of the author search and
  recall session transcripts in general (Due's recall). It may be useful
  here later, for example to let a follower look further back than its
  activity window. It is not planned.
- **Trigger rules and outside events (issues 23 and 24).** They are not
  planned and may stay out of scope (section 1, Non-goals). The notes below
  are earlier ideas, kept for that decision.

**Earlier notes on triggers (not planned)**

Today a follower has four fixed triggers (turn end, tool-call count,
interval, manual). One idea is to generalize them into a list of trigger
rules per follower or assignment, each with its own parameters and cooldown,
all sharing the review budget.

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

A `seguimi trigger` command would cover most triggers from outside the
session without built-in integrations. A user wires it to anything: git
hooks, CI, cron or a file watcher.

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

Open if this is ever taken up: which of these come first, which are
assignment defaults, and how triggers from outside a session are bounded
when no session is active.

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
  and cannot see MCP servers from user configuration. The ancestry
  tests exercise nested servers independently of these launch restrictions.

### Standalone repository

The repository builds and tests independently with its own lockfile and
one-shot provider fixtures. CI runs formatting, Clippy and tests on Linux
and macOS, with stable Rust and with Rust 1.90. The Status section tracks live work after
the split.
