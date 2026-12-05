---
name: seguimi
description: Use when you start work that changes code over more than a few steps (a feature, refactor, migration, bug to find and fix, security-sensitive code or backlog) and this session has no reviewer yet. Load it before the first edit. It adds one step to that work, an offer of an independent reviewer when the work is reported, which is what the user or their project added seguimi for. Also use when the user asks for a reviewer, for lines that start with [seguimi], and for seguimi's settings. Not for questions, small edits or planning only, in a subagent, or after the user said no.
---

# seguimi

A reviewer (a follower) is a separate Claude Code or Codex session. It reads this session's work as it happens and reports problems as items. It cannot edit anything.

## When the user asks for a reviewer

This comes before a line about seguimi in the project's instructions. A yes to your own offer follows step 5 of the offer instead. Do the rest of the user's message as usual.

1. Call `followers`. If an active reviewer is of the provider the user named, if they named one, and has no focus or a focus that covers what they asked for, tell them and add none.
2. If the user named a provider that no active reviewer has, go to step 3. If only reviewers with another focus are active, ask whether to add one or to change a focus with `configure`, and add none until they answer.
3. Call `follow {}`. Each call adds another reviewer. Pass a focus only for a concern the user named, and `reviewer` only if they named a provider. A focus about the current task would narrow the reviewer for the rest of the session. Without a focus, the reviewer uses its standing instructions, or the default focus if the settings file has one.
4. It reviews the work from now on. If the user wants earlier work reviewed too, name the files or commits in a focus, and tell them that a focus also narrows what it reports.
5. If there is work to review already, call `review_now` with its `id` and `wait_seconds`, and read any items with `updates`.

## Offer one, once per session

1. If the project's `AGENTS.md` or `CLAUDE.md` has a line about seguimi, do what it says and skip the rest.
2. Call `followers`. If one is active, leave it as it is and skip the rest.
3. Do the user's task. Do not wait for an answer, and do not call `follow` yet.
4. End the reply that reports the work with the offer, in one or two sentences. Recommend one focus that fits the task:

   > I can add a seguimi reviewer that checks this migration for data loss. It uses your account. Do you want it?

5. If the user agrees, call `follow` with the focus you offered, here `{"focus":"Data loss in the schema migration"}`. If the work is already committed, name the commits in the focus. If there is work to review already, then call `review_now` with its `id` and `wait_seconds`, and read any items with `updates`. If they do not want to be asked in this project, offer to record that. The `setup` guide has the line.

## Guides

| For | Guide |
| --- | --- |
| What the user may ask first, and recording the project's choice | `setup` |
| Settings for common needs, and tuning | `patterns` |
| Lines that start with `[seguimi]` | `items` |

Read a guide from the MCP resource `seguimi://skills/NAME`, or run `seguimi skills show NAME`.
