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
| Only important items | `{"min_severity":"high"}` |
| Fewer items from each review | `{"max_items":1}` |
| No interruptions | `{"delivery":"quiet"}`, then read `updates` when you want them |
| Review only on request | `{"turn_end":false,"interval_seconds":0,"tool_calls":0}`, then call `review_now`, with `wait_seconds` to wait for the result |
| The user sees every item and review | `{"tell_user":"verbose"}` |
| The user hears nothing about reviews | `{"tell_user":"never"}` |
| Lower cost | `{"effort":"low","reviews_per_hour":3}` |
| Review by the other provider | `{"reviewer":"other"}` |

## Writing a focus

Name what to check and what to leave out. "Report only problems in the code under `src/`" keeps a reviewer from commenting on notes and reports.

A focus can only use files the reviewer can read. What works outside the session's working directory depends on the reviewer:

| Reviewer | Outside the working directory |
| --- | --- |
| Claude | Searches can be refused. Opening a file by its path is not tested. |
| Codex | Files can be read. |

Neither reads credentials, `.env` files or session transcripts. Refused calls appear under `warnings` in `followers` with `detail:true`.

A review without items is only good news if the reviewer saw the work. `followers` shows its `coverage` under `last_review`: `full`, `partial`, `none`, or `unknown` when the reviewer did not say.

## Several reviewers

Call `follow` once for each, with a different `focus`. Two or three is usually enough, because each one uses its own review budget.

After a reload, all reviewers of a session come back on their own. A new session can take over a reviewer of an earlier one with `follow {"adopt":"FOLLOWER_ID","session":"SESSION_ID"}`, where the session is the new one.
