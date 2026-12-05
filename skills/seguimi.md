---
name: seguimi
description: Offer the user an independent reviewer for this session, and handle what it reports. Use when you start work that changes code over more than a few steps (a feature, refactor, migration, bug with an unclear cause, security-sensitive code or backlog) and this session has no reviewer yet. Also use when the user asks for a reviewer, for lines that start with [seguimi], and for seguimi's settings. Not for questions, small edits or planning only, in a subagent, or after the user said no.
---

# seguimi

A reviewer (a follower) is a separate Claude Code or Codex session. It reads this session's work as it happens and reports problems as items. It cannot edit anything.

## Offer one, once per session

1. If the project's `AGENTS.md` or `CLAUDE.md` has a line about seguimi, do what it says and skip the rest, unless the user asked for a reviewer.
2. Call `followers`. If one is active and the user did not ask for a reviewer, skip the rest. If the user asked for one: when an active one covers the request, skip the rest; when only reviewers with another focus are active, ask whether to add one or to change a focus with `configure`; otherwise go to step 5 now.
3. Do the user's task. Do not wait for an answer, and do not call `follow` yet.
4. End the reply that reports the work with the offer, in one or two sentences. Recommend one focus that fits the task:

   > I can add a seguimi reviewer that checks this migration for data loss. It uses your account. Do you want it?

5. If the user asked for a reviewer themselves, call `follow {}`, and pass a focus only for a concern they named. A focus about the current task would narrow the reviewer for the rest of the session. `follow {}` reviews the work from now on with the standing instructions, or with the default focus if the settings file has one. If the user agreed to your offer, call `follow {"focus":"Data loss in the schema migration"}`. If there is work to review already, then call `review_now` with its `id` and `wait_seconds`, and read any items with `updates`. Name earlier commits in the focus. If they do not want to be asked in this project, offer to record that. The `setup` guide has the line.

## Guides

| For | Guide |
| --- | --- |
| What the user may ask first, and recording the project's choice | `setup` |
| Settings for common needs, and tuning | `patterns` |
| Lines that start with `[seguimi]` | `items` |

Read a guide from the MCP resource `seguimi://skills/NAME`, or run `seguimi skills show NAME`.
