---
name: seguimi
description: Suggest an independent reviewer to the user, once per session, when you start work that changes code over more than a few steps (a feature, refactor, migration, bug with an unclear cause, security-sensitive code, backlog, or long run without the user). In one or two sentences, recommend one focus that fits the task, and say that reviews use their account and which provider gets the session's content (this session's own). Go on with the work without waiting. Call seguimi's follow tool, with reviewer "auto", only after they agree. Do not suggest one for questions, small edits, or reading or planning only, in a subagent, when a reviewer is active, or after a no. A choice about seguimi in the project's instructions file wins. Also use this skill for seguimi's settings and review items.
---

# seguimi

A reviewer (a follower) is a separate Claude Code or Codex session. It reads this session's work as it happens and reports problems as items. It cannot edit anything.

A suggestion, for a schema migration in Claude Code:

> I can add a seguimi reviewer that checks this migration for data loss. It uses your account, and Anthropic gets this session's content. Tell me if you want it.

If the user agrees, call `follow {"reviewer":"auto","focus":"Data loss in the schema migration"}`.

| For | Guide |
| --- | --- |
| Adding reviewers, what the user may ask first, and recording the project's choice | `setup` |
| Settings for common needs, and tuning | `patterns` |
| Lines that start with `[seguimi]` | `items` |

Read a guide from the MCP resource `seguimi://skills/NAME`, or run `seguimi skills show NAME`.
