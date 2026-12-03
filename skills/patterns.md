---
name: patterns
description: Follower settings for common needs.
---

# Reviewer patterns

Each example is the arguments of a `follow` call. Settings combine. `configure` accepts the same settings for an existing follower, with its `id`.

| Need | Arguments |
| --- | --- |
| General review | `{}` |
| One concern | `{"focus":"Tests: missing cases and tests that cannot fail"}` |
| The plan is followed | `{"focus":"Check the work against the plan in PLAN.md"}` |
| Only important findings | `{"min_severity":"high"}` |
| No interruptions | `{"delivery":"quiet"}`, then read `updates` when you want them |
| Review only on request | `{"turn_end":false,"interval_seconds":0,"tool_calls":0}`, then call `review_now` |
| Lower cost | `{"effort":"low","reviews_per_hour":3}` |
| One provider only | `{"reviewer":"claude"}` or `{"reviewer":"codex"}` |

## Writing a focus

Name what to check and what to leave out. "Report only problems in the code under `src/`" keeps a reviewer from commenting on notes and reports.

A focus can only use files the reviewer can read. What works outside the session's working directory depends on the reviewer:

| Reviewer | Outside the working directory |
| --- | --- |
| Claude | Searches can be refused. Opening a file by its path is not tested. |
| Codex | Files can be read. |

Neither reads credentials, `.env` files or session transcripts. Refused calls appear under `warnings` in `followers` with `detail:true`.

## Several reviewers

Call `follow` once for each, with a different `focus`. Two or three is usually enough, because each one uses its own review budget.

After a reload, only the most recently active reviewer of a session comes back on its own. Bring back another with `{"adopt":"FOLLOWER_ID"}`. `followers` lists the ids.
