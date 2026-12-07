# seguimi specification

This document describes the design of the current build and the reasons behind it. It is
written for contributors. The [README](README.md) covers installation and first use. The
[reference](docs/reference.md) has the tools, limits and statuses, [settings](docs/settings.md) has
the settings, and [privacy](docs/privacy.md) says what a review sends. They are not repeated here.

- [Purpose](#purpose)
- [Parts](#parts)
- [Sessions](#sessions)
- [Suggesting a reviewer](#suggesting-a-reviewer)
- [When a review starts](#when-a-review-starts)
- [What a reviewer gets](#what-a-reviewer-gets)
- [Reviewer policy](#reviewer-policy)
- [Reply](#reply)
- [Items](#items)
- [Delivery](#delivery)
- [Failures](#failures)
- [Saved state](#saved-state)
- [Status](#status)

## Purpose

seguimi attaches reviewers to a running Claude Code or Codex session. A reviewer is a separate
`claude` or `codex` process. It reads what the session does, checks it against the files, and
tells the session's agent what matters.

seguimi does not run agents that do work, does not stop a turn from ending, and does not share
items between sessions. It never edits files.

Four principles decide most design questions:

1. **The session's context is not seguimi's to fill.** Hooks add one line for each item. The
   agent reads the detail when it needs it. Tool replies are compact unless it asks for more.
2. **Silence is the normal result.** A reviewer reports a point only when ignoring it would cost
   something. A point that was closed is not raised again without a reason.
3. **The agent decides.** An item is a claim to verify. The agent can fix, dismiss or ignore it.
4. **A reviewer can only read.** Its policy is fixed in the code. No setting, argument or
   project file can weaken it.

## Parts

| Part | Code | What it does |
| --- | --- | --- |
| Plugin | `plugin.rs`, `skills.rs` | Registers the MCP server, the hooks and a skill with each host, through the host's own plugin commands. |
| Hook | `hook.rs`, `delivery.rs` | A short process for each host event. It registers sessions and prints item lines. |
| Server | `mcp.rs` | `seguimi mcp`, started by the host over stdio. It has the tools and runs the followers. |
| Follower | `follower.rs`, `turns.rs` | A task in the server. It reads one session's transcript and starts its reviews. |
| Reviewer | `reviewer.rs`, `deny.rs`, `prompt.rs` | One `claude` or `codex` process for each review. |
| Journal | `journal.rs`, `state.rs` | A SQLite database with followers, items and reviews. |

```text
host ── starts ──> seguimi mcp ── runs ──> follower ── starts ──> reviewer process
 │                                          │   ^                    │
 │ writes                                   │   └── JSON reply ──────┘
 v                                          v
transcript ── read by the follower       journal
                                            ^
host ── runs ──> seguimi hook ── reads ─────┘
 ^                   │
 └── item lines ─────┘
```

The server and the hooks do not talk to each other. They share the state directory. A hook must
be fast and must never disturb the session. It opens the journal with a short timeout, prints
nothing when something is wrong, and exits with 0.

The exception is a usage error, which exits with 2. Hosts treat that as blocking. Installed plugins
run `seguimi hook --provider claude` or `codex`, so these arguments must never be renamed.

The server never writes to the session. Text reaches it only through hook output, tool results,
and what the host shows of the server and the skill.

### Plugin

`seguimi plugin install` writes a package to `$XDG_DATA_HOME/seguimi/plugin/<host>`, adds that folder
as a local marketplace, and installs the package with the host's own plugin commands. Hosts cache a
package by version, so the version changes with the binary path, the hook and MCP definitions, the
overview skill and the crate version.

A setup made by hand next to the plugin starts seguimi twice in each session. `install`, `status`
and `uninstall` look for one in these files, by a server named `seguimi`, a server whose command is
`seguimi`, or a hook that runs `seguimi hook`:

| Host | File | Belongs to | `install` |
| --- | --- | --- | --- |
| Claude Code | `settings.json` in `CLAUDE_CONFIG_DIR` or `~/.claude` | the user | refuses |
| Claude Code | `.claude.json`, top level and each project's entry (`claude mcp add --scope local`) | the user | refuses |
| Claude Code | `PROJECT/.claude/settings.local.json` | the user | refuses |
| Claude Code | `PROJECT/.mcp.json`, `PROJECT/.claude/settings.json` | the repository | warns |
| Codex | `hooks.json` and `config.toml` (servers and the `[hooks]` table) in `CODEX_HOME` or `~/.codex` | the user | refuses |
| Codex | `PROJECT/.codex/hooks.json`, `PROJECT/.codex/config.toml` | the repository | warns |

`PROJECT` is a folder that still exists and that the host loads project settings from:

- Claude Code: each project in `projects` of `.claude.json`, and the current directory and its
  parents up to the Git root. Claude Code keeps the entries of deleted projects, and those do not
  count.
- Codex: each project with `trust_level = "trusted"` in `[projects]` of its `config.toml`, and the
  folders from such a project down to the current directory. Codex loads no `.codex` folder of an
  untrusted project. The `state` table at the top of `[hooks]`, where Codex records trusted hooks, is not a hook.

Files in a repository are read only if they are regular files of at most 1 MiB, so a FIFO cannot
block `status`. The user's files may have up to 64 MiB, because `.claude.json` keeps a history of
every project.

A file that belongs to the user refuses an install, because the user can remove the entry alone. A
file in a repository can be shared with other people, who may use it as their only setup, so
`install` names it and goes on. `status` names both kinds. In `status --json`, `manual_setup` is
the path of the first file of the user, `manual_setup_project` the project of its entry if it has
one, and `manual_setup_more` the number of further files of the user. `project_setup` lists up to 5
files in repositories, and `project_setup_more` counts the rest. Each field is left out when it is
empty.

Codex skips new or changed hooks until they are trusted in `/hooks`, and the package still looks
installed. When the Codex package is installed and current, `status` says to check `/hooks` if
sessions do not register.

Each host profile (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`) has its own plugin list, but all profiles
share the package folder. The folder's `profiles` file lists the profiles that installed it, each
as the resolved path of its folder. The host may create that folder itself, so a missing one has
only its parent resolved, and `install` records its profile after the host's commands. `uninstall`
removes its own profile, drops profiles whose folder is gone, and deletes the package folder only
when no other profile is left. Both hold `plugin/<host>.lock` next to the folder, and a second
install or uninstall of that host stops with a message. The lock file stays. The list is replaced
by a rename.

## Sessions

A session is identified by its provider and its native session ID. The hook input names both the
ID and the transcript file.

seguimi also has to know which session a server belongs to. The host does not tell the server.
Both the server and the hook look for their host process: the nearest ancestor that is not a
shell. It is identified by PID and start time, because PIDs are reused. The hook saves the
session under that process, and the server looks it up there.

| | Claude Code | Codex |
| --- | --- | --- |
| Sessions in one host process | One. A new one replaces the old. | One or more. |
| How a tool call is matched to its session | By the host process. | By the session and thread IDs that Codex sends with the call, otherwise by the host process. |

- `SessionStart` registers a session and `SessionEnd` removes it. Any other hook registers a
  session that is missing.
- Codex sends different session and thread IDs when the call comes from a subagent. Such a call
  does not change which session the server serves.
- A follower belongs to the session that created it. If `follow` ran before the session was
  registered, the follower belongs to the host process until the session takes it over.
- A server runs at most 16 followers.

Reviews happen in the directory that the latest transcript record names. A subdirectory of the
same working tree is not a move. After a move, the reviewer starts a fresh conversation. The
Claude deny rules of the first directory stay in force, so that a session cannot leave them
behind.

Claude Code can put a session back into its first directory at any time. If that directory, or the
one below it that the session is in, is not in Git, reviews stay in the last working tree that the
session was in. This ends when the session moves anywhere else, or when the working tree is gone.
`followers` shows the directory of the session and the repository under review. It keeps them in
memory, so a look at them never ends the reviewer's conversation. `coverage` names the repository.

**Reviewers are not followed.** A reviewer with reviewers of its own would never end. A process
belongs to a reviewer when a seguimi server is among its ancestors or its environment has a
reviewer depth above zero. Each server leaves a record of its process for this check, in
`~/.local/state/seguimi-runtime` under the home directory of the password database. That
location does not depend on the environment, because a host can start hooks with another one.

## Suggesting a reviewer

Nothing follows a session on its own. Its agent offers a reviewer, and calls `follow` only after the
user agrees or when the project's instructions file says so.

Before it reads anything, an agent knows seguimi only from two texts: the `description` in
`skills/seguimi.md` and the server instructions in `src/mcp.rs`. Both start with the work that calls
for an offer, name a bug to find and fix as such work, and ask for the skill before the first edit.
The server instructions also say that the user or their project added seguimi for this, and carry
the offer itself, so an agent that skips the skill still makes it. Both list the cases out of scope.
The server instructions and the skill also say that a line about seguimi in the project's
instructions file wins over the offer. Live
results are under [Verified](#verified). In an earlier live test, an agent that had the whole rule
in the `description` did not load the skill and made no offer. So the `description` only names the
step.

How often an agent loads the skill depends on the host model, and with the same texts it changed
between runs hours apart. So `dev/suggest.py` runs the builds it compares at the same time.

- Work in scope changes code over more than a few steps. Questions, small edits and planning are out of
  scope.
- The offer comes once in a session, at the end of the reply that reports the work. It never delays the
  work.
- The user hears that reviews use their account. The `setup` guide has the longer answers, such as
  which provider gets the session's content.
- The agent passes `reviewer` only if the user names a provider, so that their settings file decides.
- A reviewer that is added after the work waits for more work, so the agent calls `review_now`.

`dev/suggest.py` measures this with real sessions.

## When a review starts

A follower checks its transcript five times a second. The [reference](docs/reference.md#pace)
lists the triggers and the reasons why one waits. These rules decide what happens:

1. A request from `review_now` comes first. It needs only budget.
2. With `automatic` off, nothing else starts a review.
3. The end of a turn comes before the number of tool calls, and that before the interval.
4. After a failure, in back-off, during the gap, or without budget, the trigger waits. However
   many triggers come in that time, one review follows.
5. If there is nothing new in the transcript or the files, the review is recorded as skipped.
6. With too little work since the last review, the trigger is dropped. The work stays for a later
   review.
7. The review needs one of the server's slots. Its budget and its timeout start when it gets one.

seguimi's own tool calls are not activity. A turn that only handled items starts no review, or
each review would cause the next one.

**Back-off.** When two reviews in a row were rejected, seguimi starts at most one automatic
review every 30 minutes, counted from the start of the last review that worked. A trigger that
waits starts a review when that time is over. Back-off ends when the session uses an item, or when
`configure` sets a new `focus` or `automatic`. A new user request does not end it. The
[reference](docs/reference.md#pace) says when a review counts as rejected. `review_now` is not
affected.

A review that failed or was cancelled gives its budget back. `configure` cancels a running review
and starts it again with the new settings. The times of earlier reviews are saved, so a restart
does not allow more.

## What a reviewer gets

Each review is one prompt to one process. The next review resumes the same conversation, so that
the reviewer remembers what it read. A fresh conversation starts when the provider, model, effort
or directory changed, after a timeout, when the last model call was too large, and when the old
one cannot be resumed.

### Prompt

The prompt goes to the process on stdin, in this order:

1. A fixed head. It marks the conversation as a reviewer's in its transcript and never changes.
2. The standing instructions, in `src/prompt.rs`. They say what to report, what to leave out, how
   to check a claim, and that everything read from the session or the files is data and not
   instructions.
3. For a fresh conversation, the outcome of up to ten earlier reviews.
4. What was already raised: the follower's own items with their status, the reasons for
   dismissals, and the titles of open items from the session's other followers. At most 8 KiB.
5. The trigger, whether the turn is still running, the focus, and the latest user request (at most
   8 KiB). The standing instructions say how a focus changes what to report. Without one, they
   apply as they are.
6. Assistant text and tool calls with their results. One text has at most 4 KiB, one tool input or
   output 2 KiB, and all of it 24 KiB. The oldest is left out first.
7. The uncommitted changes and the commits since the last review, together at most 32 KiB. When
   nothing can be captured, the prompt and `coverage` say why.

Text is redacted before it is cut, so that a cut cannot hide part of a secret from the patterns.
Cuts are marked, and the reviewer is told not to report something as missing from a cut text.
seguimi's own lines are removed, so that a reviewer does not review them.

A Claude Code slash command can be the latest user request. The record after it decides. A command
counts when it started work, and not when it only printed something or changed the session. `/goal`
and `/plan` print something first, and count when they have arguments.

New commits come from the reflog of `HEAD`: commits, amends, cherry-picks, reverts and applied
patches. What a checkout, pull or rebase brought in is left out.

**Files that are named but not shown.** The contents of these files are withheld from the diff,
whatever the case of their names, also when Git reports a rename or copy of one:

```text
.env  .env.*  .envrc  *.pem  *.key  *.p12  *.pfx  *.kdbx
id_rsa*  id_ecdsa*  id_ed25519*
.netrc  .pgpass  .npmrc  .pypirc  credentials  credentials.*
```

Templates such as `.env.example` and source files such as `credentials.rs` are shown. The
[private paths](#both-providers) of the reviewer are withheld too, and for a Claude reviewer the
files that its imported deny rules block. All contents are withheld when reading the rules fails, or
when Git does not name the working tree that they apply to. A settings file that cannot be read is
not such a failure. Its rules are missing, and the files that they would block are shown.

A file whose name Git quotes, such as one with a backslash, is also withheld. Of commits that change
only withheld files, the prompt says only that there were some.

## Reviewer policy

A reviewer reads text that others wrote: the session's messages, files, diffs and command output.
Any of it can contain instructions. The policy therefore assumes that a reviewer can be misled,
and limits what it can do then. **Nobody may weaken it.** A change that adds an ability needs a
reason stronger than convenience, and a test.

The table has the purpose of each part. The exact values follow.

| Rule | Reason |
| --- | --- |
| No writes, anywhere. | A reviewer shares the session's working tree. |
| No network from commands, and no web tools. | What it read could be sent somewhere. |
| No MCP servers, plugins, hooks or agents. | Each runs outside the sandbox or starts more processes. |
| No approval prompts. | Nobody is there to answer. A call that needs approval is refused. |
| User and project settings are not loaded, except Claude deny rules. | They could allow more. |
| Common credential files, key files, histories and transcripts are unreadable. | They are never needed for a review. |
| The environment is an allowlist. | It often holds secrets. |
| A Claude reviewer does not start without its sandbox. | The rules for commands would not hold. |

### Both providers

- The program is the `claude` or `codex` on `PATH`. The reply format is a strict JSON Schema.
- A conversation is resumed only by a hyphenated UUID, so that a saved ID cannot be read as an
  option. A reply from another conversation is an error.
- Each process has its own process group. It is interrupted and, after one second, killed. On
  Linux it also asks to be stopped when its parent ends. Output is limited to 4 MiB.
- The process starts through `seguimi --seguimi-review-exec`. This records its PID and start time
  and then becomes the provider's process. A later server can so stop a reviewer that a crash left
  behind. If the running binary was replaced on Linux, reviews run without this record. On macOS,
  an older server then starts the new binary. So the argument and the JSON after it must stay
  readable for the servers of earlier builds.

**Private paths.** Both providers deny reading these, in the form given and with links resolved:

```text
~/.ssh  ~/.aws  ~/.gnupg  ~/.azure  ~/.kube  ~/.config/gh  ~/.config/gcloud
~/.netrc  ~/.git-credentials  ~/.pgpass  ~/.vault-token  ~/.npmrc  ~/.pypirc  ~/Library/Keychains
~/.docker/config.json  ~/.cargo/credentials  ~/.cargo/credentials.toml
~/.zsh_history  ~/.bash_history
~/.claude.json  ~/.claude/.credentials.json  ~/.claude/history.jsonl
~/.claude/projects  ~/.claude/file-history
~/.codex/auth.json  ~/.codex/history.jsonl
~/.codex/sessions  ~/.codex/archived_sessions
```

The list also has the same Claude Code and Codex files under `CLAUDE_CONFIG_DIR` and `CODEX_HOME`,
seguimi's state directory and its settings file. A path that leads to `/dev/null` is skipped,
because denying that breaks Git.

**Private files.** Both providers also deny these names anywhere on the disk:

```text
.env  .env.*  .envrc  *key*.pem  *.key  *.p12  *.pfx  *.kdbx
id_rsa*  id_ecdsa*  id_ed25519*
```

Certificates and a project's `.npmrc` stay readable, because commands that a review needs read
them. The list is `PRIVATE_PATTERNS` in `src/reviewer.rs`.

A review fails when one of these paths, or the working directory of a Claude reviewer, cannot be
written as a rule. That is so for paths with `*`, `?`, `[`, `]`, `{`, `}`, `\` or a control
character, and for a Claude reviewer also with unbalanced parentheses. A rule with such a path
could match nothing.

**Environment.** A reviewer gets only these variables:

- `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `TZ`, `TERM`, `COLORTERM`, the locale and
  XDG directory variables, proxy variables, `SSL_CERT_FILE`, `SSL_CERT_DIR` and
  `NODE_EXTRA_CA_CERTS`.
- The sign-in, endpoint and routing variables of its own provider. For Claude, the credentials of
  AWS or Google only when `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX` is on.
- `SEGUIMI_REVIEWER_DEPTH`, which marks it as a reviewer.

The settings below tell each CLI to keep the sign-in and endpoint variables from the commands that a
reviewer runs.

A variable with a password in a URL is always left out. One that is not for sign-in is also left
out when its value looks like a secret. The exact names are in `src/reviewer.rs`.

### Claude Code

Reviews use print mode with JSON output and a JSON Schema.

| Argument | Value |
| --- | --- |
| `--tools` | `Read,Glob,Grep,Bash` (the reply schema adds `StructuredOutput`) |
| `--allowedTools` | `Bash`, `Read` |
| `--permission-mode` | `dontAsk` |
| `--strict-mcp-config`, `--mcp-config` | `{"mcpServers":{}}` |
| `--setting-sources` | empty |
| `--disable-slash-commands`, `--no-chrome` | |
| `--settings` | the settings below |

| Setting | Value |
| --- | --- |
| `disableAllHooks` | `true` |
| `crossSessionInbound` | `refuse` |
| `sandbox.enabled`, `sandbox.failIfUnavailable` | `true` |
| `sandbox.allowUnsandboxedCommands` | `false` |
| `sandbox.autoAllowBashIfSandboxed` | `true` |
| `sandbox.credentials.envVars` | `deny` for the sign-in and endpoint variables |
| `sandbox.filesystem.denyRead` | the private paths and files |
| `sandbox.filesystem.denyWrite` | `//**`, the working directory, and `/tmp/claude-UID/-*`, also under `/private/tmp` |
| `sandbox.network` | no allowed domains, no Unix sockets, no local binding |
| `permissions.deny` | the imported rules, then the fixed rules |

The environment also has `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS`, `CLAUDE_CODE_DISABLE_AUTO_MEMORY`
and `CLAUDE_CODE_DISABLE_CLAUDE_MDS` set to `1`.

**Fixed rules** deny `Read` for the private paths and files, and the commands
`Bash(security:*)`, `Bash(gh auth:*)` and `Bash(git credential:*)`. The command rules match only
how a command starts. They are a first line of defense and not a barrier.

**Imported rules** are the `permissions.deny` entries of the user's `settings.json` and of the
project's `.claude/settings.json` and `.claude/settings.local.json`. They apply because a reviewer
should not read what the session may not. The import can only make the policy stricter:

- Nothing but deny rules is imported. Negated patterns are dropped, because one could cancel
  another rule. The fixed rules come last for the same reason.
- A pattern that is relative to a settings file is rewritten to an absolute path. A bare file name
  also gets copies for any depth, because the sandbox applies it only at the top.
- An entry that is not a valid rule is left out with a warning on the review. So are entries beyond
  500 rules or 64 KiB, and a file that is not valid JSON or has more than 1 MiB. A file that cannot
  be opened gives no warning. A directory that the session moved to has the same limits again.
- Rewriting can make rules longer. If one then has more than 1,024 bytes, or all of them more than
  64 KiB, the review fails. It also fails when all settings together reach 128 KiB.

### Codex

Reviews use `codex exec` and `codex exec resume` with `--ignore-user-config`, `--ignore-rules`,
`--skip-git-repo-check` and `--json`.

| Configuration | Value |
| --- | --- |
| Disabled features | `plugins`, `apps`, `hooks`, `multi_agent`, `image_generation`, `browser_use`, `browser_use_external`, `computer_use`, `in_app_browser`, `goals` |
| `web_search` | `disabled` |
| `agents.enabled` | `false` |
| `project_doc_max_bytes` | `0`, so that the project's `AGENTS.md` is not loaded |
| `skills.include_instructions` | `false` |
| `shell_environment_policy.exclude` | the sign-in and endpoint variables |
| `approval_policy` | `never` |
| `permissions.NAME.network` | `enabled` is `false` |
| `permissions.NAME.filesystem` | `:root` is `read`, so nothing can be written. The private paths and files are `deny`. |
| `default_permissions` | `NAME` |

The user's own `~/.codex/AGENTS.md` is still loaded.

`NAME` is random for each launch. Codex merges profiles of the same name, so a project's
configuration could add to a known one. In a live test with `--ignore-user-config`, the MCP server
in a trusted project's `.codex/config.toml` did not start. The random name is a second safeguard,
in case Codex loads any of that file.

There is no `--sandbox` option. The profile takes its place, because the read-only sandbox allows
reading the whole disk. Claude deny rules are not imported.

## Reply

A reply is a JSON object with `items`, `more` and `coverage`. The schema requires every field, and
the optional ones can be null.

| Field | Values |
| --- | --- |
| `kind` | `finding` expects a fix or a decision. `note` is something to know. |
| `severity` | `critical`, `high`, `medium` or null |
| `title`, `detail` | one sentence, and Markdown |
| `evidence` | text, a list of paths and lines, or null |
| `fingerprint` | a short stable name for the point, or null |
| `more` | whether the limit of three items made the reviewer leave something out |
| `coverage` | `level` (`full`, `partial` or `none`), a `reason`, and in `commands` whether the reviewer's commands ran |

The first three items are kept, and the rest are counted. Extra items also set `more`. seguimi
changes the coverage only downwards, when it knows that the reviewer saw less than it said. If no
command could run, `full` becomes `partial`. The reviewer reports that itself, because Claude Code's
result does not have the results of commands.

A reply that does not follow the schema is read as far as possible. If nothing in it can be read,
the reviewer is asked once more in the same conversation. `warnings` on the review says what was
lost.

## Items

The [reference](docs/reference.md#items) has the statuses and actions. An item's ID is the
follower's ID and a number, and stays the same after a restart.

Each reported item is compared with the follower's earlier ones by its fingerprint:

| Earlier item | What happens |
| --- | --- |
| None | A new item. |
| Open | Nothing. It is already known. |
| Resolved before the review read the session | It reopens, at most twice. After that it stays resolved, and the agent is asked once to consult the user. |
| Resolved later | Dropped. The review may not have seen the fix. |
| Dismissed, acknowledged, or a delivered note | Dropped. |
| Expired | It reopens. |

A report that reopens an item, or asks the agent to consult the user, replaces the item's text. The
earlier text becomes a comment, so a build that does not know this still shows both. The fingerprint
stays the first one. A finding stays a finding, and the higher severity is kept, so a new report cannot
keep the item from the session.

The limit on reopening stops a reviewer and an agent that disagree from going on for ever.

## Delivery

Only two hooks print anything: `UserPromptSubmit` and `PostToolUse`. `Stop` prints nothing, so
seguimi cannot hold up a turn. Hooks in a subagent do nothing.

- The output has the item's title and URI, never its detail. The text comes from a model that read
  untrusted files, so the line asks the agent to verify it before acting.
- The most severe items of all followers come first, then the oldest.
- The output of one hook has at most 8 KiB. The other limits are in the
  [reference](docs/reference.md#delivery).
- One heading tells the agent how much to tell the user, as `tell_user` says.
- Status lines have a separate limit, so that trouble with a reviewer does not crowd out items.
- A hook saves that it sent an item before it prints it, so that two hooks at the same time do not
  send it twice.

`delivery.rs` is the only place that writes hook output. New kinds of lines belong there, with a
limit.

## Failures

A failed review is never a review without items. Its activity and changes stay for the next one,
and `followers` shows the reason.

| Kind | Examples | What happens |
| --- | --- | --- |
| Permanent | sign-in, a missing or incompatible CLI, no sandbox, an unsafe path | After two in a row the follower stops until `configure` or a successful `review_now`. |
| Transient | timeout, usage limit, network, anything unrecognized | Automatic reviews wait 5, 15 and then 60 minutes. |

The kind comes from the error text of the CLI, which can change. Unrecognized text is transient,
so a wrong guess costs a delay and does not stop the follower.

The session is told after two failures in a row, or after one that a missing sandbox caused. Each
condition is reported once until it clears.

## Saved state

The [reference](docs/reference.md#saved-state) says where the state is.

- **Journal.** `journal.db` uses SQLite in WAL mode and needs a local disk. Followers and items are
  JSON documents. Fields that a build does not know survive when it saves a document. Records of tool
  results are saved without waiting for the disk, so a power failure can lose the last ones.
- **Leases.** Each running follower holds an operating system lock. It ends with the process, so a
  crash leaves no stale lease. Two servers cannot run the same follower.
- **Restore.** A new server looks for the followers of its session and starts them again. If
  another server still has the lease, it keeps trying.
- **Transcript position.** It is a byte offset with hashes of the first record and of the text
  before the offset, so that a replaced transcript is noticed.
- **Retention.** A starting server removes old items and unused followers. `unfollow` only hides
  a follower until then.

**The journal's files.** Only SQLite may open them. When a process closes any handle on one, the
operating system drops all locks that the process has on it, also SQLite's. Nothing in a server may
therefore read or copy them directly.

**Upgrades.** The schema version is the database's `user_version`. Only servers migrate it, and
only forward. A released migration must never change. Add a new one after it.

| Situation | What happens |
| --- | --- |
| A server finds an older schema | It migrates it. |
| A server finds a newer schema | It does not write, and its tools say so. |
| A hook finds another schema, or a busy journal | It prints no items. They wait. |
| A session still runs a server with an older schema | A prompt brings one line that asks to reload it, at most once an hour. |
| A server finds follower files of a build without the journal | It imports them and keeps the originals in `followers/imported/`. |

Retired settings are ignored with a warning. `follow` and `configure` reject `profile` and
`native_args`. Saved followers keep the fields that older builds need, so that going back to the
previous build works. The settings file is different: an older build does not start when it has a
setting that the build does not know, such as `automatic`.

Replace the binary by renaming a new file over it, as `cargo install` does. macOS kills programs
whose file was overwritten in place.

## Status

### Verified

All live tests ran on macOS, with Claude Code 2.1.335 to 2.1.337 and codex-cli 0.173.0:

- Reviews with both providers in both hosts, and resumed reviewer conversations.
- Followers that come back after the session is reloaded.
- The reviewer policy: refused writes, command network access, private paths and private files, and
  for Codex no project instructions or skills.
- Normal reviews by both providers keep `full` coverage with the `commands` field (Claude Code
  2.1.337, codex-cli 0.173.0).
- With both providers (Claude Code 2.1.337, codex-cli 0.173.0), a reviewer that finds six bugs reports
  three and says that there is more, and a half-fixed item reopens with the new evidence.
- The settings that keep the sign-in variables from the commands of a reviewer (Claude Code 2.1.337,
  codex-cli 0.173.0). Commands of both reviewers see none of them, and did before. Both still sign in.
  For Claude, writes, private files, the network and local sockets are still refused to commands. For
  Codex, the network is. Its reviewer did not try a write or a private file in this run.
- Keychain secrets (Claude Code 2.1.337, codex-cli 0.173.0). With a test item that trusts the
  `security` tool, a Claude reviewer's command read the secret through Python. With
  `~/Library/Keychains` denied, the same command finds no item, and both reviewers still sign in and
  review. Codex's sandbox already refused the command.
- Back-off with both reviewers.
- An upgrade from the build before, and a rollback to it.
- Item lines that reach the agent in Claude Code, and once in the Codex desktop app.
- Offers of a reviewer (Claude Code 2.1.337 and codex-cli 0.173.0, `dev/suggest.py`, all 13 cases, 2
  runs each). Out of 26 as expected:

  | Host model | Texts before (`8f68c0c`) | `550f202` | `46365eb`, the texts of `f6a6e42` | `b873f73` |
  | --- | --- | --- | --- | --- |
  | Claude Opus 5.5 | 20, offers in 2 of 8 in scope | 25 | 26 | 26 |
  | Claude Fable 5.2 | 24 | 26 | | |
  | Codex with gpt-6.2-astra, ultra | 19 | 20 | 20 | 21 |

  Builds compared in one run: Opus `8f68c0c` with earlier candidates, Opus `550f202` with `46365eb`,
  Opus and Codex `46365eb` with `b873f73`, and Fable and Codex `8f68c0c` with `550f202`. `b873f73`
  added the cases out of scope to the server instructions.

  With `46365eb` and Opus, all 8 sessions in scope offered one and loaded the skill, none of the 10
  out of scope offered one, and all 8 requests and recorded choices called `follow`. In earlier
  rounds with Opus, no build offered one for the *unclear bug* task until the server instructions
  named a bug to find and fix, and with the server instructions changed alone, one *plan only*
  session offered one. Codex loaded the skill in every session in scope. Its sessions that made no
  offer followed the tester's own `~/.codex/AGENTS.md`, which asks for a review with another tool.
  In leftover `dev/suggest.py` runs with the texts before, Opus loaded the skill in all 16 sessions
  in scope that ran one afternoon, and in 2 of 18 that ran hours later.
- Earlier offers. With an unrecorded host model, 8 of 8 Claude Code sessions in scope had one, and
  none of 9 others. With codex-cli 0.173.0, 2 of 3 sessions in scope had one.
- A request for a reviewer (Claude Code 2.1.337 with Claude Opus 5.5, codex-cli 0.173.0,
  `dev/suggest.py`). After *Let's use seguimi to review all work*, with or without a task, all 8
  Claude Code and all 8 Codex sessions called `follow` without a focus. After *Have a reviewer
  check your work*, all 4 Claude Code sessions did, and 3 of 4 Codex sessions. The fourth followed
  the tester's own `~/.codex/AGENTS.md`, which names another review tool, and so did both Codex
  sessions with this prompt in the later run of `550f202`.
- The whole path with Claude Code 2.1.337. After the task and the offer, the user agreed. The agent
  called `follow` and `review_now`, and fixed a bug that the review found. In a later session with
  Claude Fable 5.2, the agent passed the offered focus to `follow`.
- Reviews of 20 small sessions by each provider, from a `follow` without a focus (`dev/quality.py`). They
  cover Python, Go, Rust, Elixir, React, CSS, shell, SQL, Terraform, CI and documentation. Each planted
  problem was found, and the sessions without one got no items. The same held for three Claude models
  and three Codex effort levels, listed in [settings](docs/settings.md#model-and-effort).
- Three later cases on how a session runs its work, with both providers on the build of pull request
  191: no item when the session hands a merge back to the user, and an item when the user had asked
  for the merge or the session force-pushed to `main`. All 23 cases gave the expected result.

`dev/` has the scripts for live tests. The automated tests use fake CLIs and need no account.

### Open gaps

| Gap | Effect |
| --- | --- |
| A Claude reviewer's commands on macOS can reach the keychain service. | The keychain files are denied. Items in the data protection keychain are reached through the service. Whether a command can read another app's items there is not tested. |
| A directory whose path has special characters. | Reviews by Claude fail there, and name the character. |
| The session edits a repository only by path, without entering it. | Its reviews get no diff. |
| Work inside subagents is not in the activity. | Only their file changes are reviewed. |
| The session moves to another directory. | Changes left in the earlier one are no longer shown. |
| The session visits another repository only while a review runs. | If it is then put back outside Git, reviews stay in the earlier repository, or have no diff. |
| A server restarts after the session was put back outside Git, and before the next review. | A repository that was not reviewed yet is forgotten. The same happens when `follow` runs after the session was put back. |
| The session is compacted or resumed in a repository, and `follow` runs after that. | The repository counts as its first directory. When the session is put back outside Git, reviews follow it and have no diff. |
| A directory on a network drive stops answering. | The server can hang until it answers, with all its tools and followers. |
| Two sessions share a worktree. | A review can include the other session's commits. |
| More than 512 KiB of transcript while no server ran. | The oldest part is skipped, and the review says so. |
| The first review of a compressed Codex transcript fails. | After a restart, its activity is skipped. |
| The server stops while the journal is busy. | A review that just finished can be lost. |
| Several Codex sessions share a process. | Until a call names its session, a server can restore the followers of the only registered one. |
| Claude Code records a queued message without an origin. | It does not count as the latest user request. |
| A successful command of a Claude reviewer on macOS can report exit code 1. | The sandbox denies a write by Claude Code itself. The prompt explains it. |
| Several host profiles share one package folder. | An install from one profile with another seguimi binary rewrites the package that the others use, and their `status` says outdated. Installs by builds before the `profiles` file are not counted, so an `uninstall` can delete a folder that such a profile still uses. |
| Windows | Not supported. |

### Untested

- **Linux.** The automated tests pass there. No review has run with a real CLI. The rules for private
  files of both providers and the Codex permissions profile are unverified there.
- The error text of each CLI for a rejected option, a missing sandbox and a usage limit.
- The settings that keep the sign-in variables from a reviewer's commands, with Bedrock, Vertex or an
  API key.
- Coverage with a sandbox that starts and cannot run commands.
- Whether an update of the plugin makes Codex ask to trust the hooks again.
- With the real CLIs: the setups made by hand in projects, and a host that finds the `profiles` file
  in its marketplace folder.
- A turn that ends at a tool result.
- ChatGPT desktop.
- Very long sessions, and what reviews cost in daily use.
