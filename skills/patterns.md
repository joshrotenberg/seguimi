---
name: patterns
description: Follower settings for common needs.
---

# Reviewer patterns

Each example is the arguments of a `follow` call. Settings combine. `configure` accepts the same settings for an existing follower, with its `id`. If the user asks for a setting that your tool definition does not list, pass it anyway, because the definition can be from an older build. seguimi rejects a name it does not know.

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
| Lower cost | `{"effort":"low","min_gap_seconds":900}` |
| Review by the other provider | `{"reviewer":"other"}` |

A change of `delivery` also applies to items that are already waiting. After a change from `quiet` to `push`, items that are still `new` are pushed, within `min_severity` and the line limits. `updates` then lists each of them once more. To avoid the push, read `updates` in the followed session before the change. Opening an item with `item get` does not avoid it.

## Writing a focus

Name what to check and what to leave out. "Report only problems in the code under `src/`" keeps a reviewer from commenting on notes and reports.

A focus can only use files the reviewer can read. What works outside the session's working directory depends on the reviewer:

| Reviewer | Outside the working directory |
| --- | --- |
| Claude | Searches can be refused. Opening a file by its path is not tested. |
| Codex | Files can be read. |

Neither can read common credential files, `.env` files, `~/.zsh_history`, `~/.bash_history`, or saved Claude Code and Codex sessions. Excerpts of this session's recent activity are part of each review's prompt. Refused calls appear under `warnings` in `followers` with `detail:true`.

A review without items is only good news if the reviewer saw the work. `followers` shows its `coverage` under `last_review`: `full`, `partial`, `none`, or `unknown` when the reviewer did not say.

## Tuning

A follower waits for three tool calls or changed files, and for five minutes after its last review. When its items are not used, it reviews less often. `followers` shows a trigger that is waiting, and why, under `held`.

| Sign | Change with `configure` |
| --- | --- |
| Items about things that do not matter | Narrow the focus. Raise `min_severity`. Lower `max_items`. |
| Too many reviews for the work done | Raise `min_gap_seconds` or `min_tool_calls`. Turn off `turn_end`. |
| Items arrive after the work is reported | Lower `tool_calls` or `min_gap_seconds`. |
| Reviews wanted only at chosen points | Turn off every automatic trigger and call `review_now`. |
| A problem was missed | Check `followers` for `coverage`, `held` and `failures` first. Then widen the focus. |
| No review left (`held` for `budget`) | Raise `reviews_per_hour`, or raise `min_gap_seconds` so that it lasts the hour. |
| No more items are sent | Narrow the focus, or raise `lines_per_hour`. `updates` has the rest. |
| Reviews less often (`held` for `back_off`) | Change the focus, or call `resume` to return to the normal pace. |

You can change these settings without asking. Tell the user when you pause or remove a follower.

## Several reviewers

Call `follow` once for each, with a different `focus`. Two or three is usually enough, because each one uses its own review budget.

Give each one a `label` to tell them apart:

- `follow {"label":"Tests","focus":"Missing cases and tests that cannot fail"}`
- `follow {"label":"Docs","focus":"Claims in the docs that the code contradicts","delivery":"quiet"}`

An item from the first one arrives as `[seguimi] reviewer finding from "Tests", ...`. Items from the second one are in `updates`, whose result has the label `Docs`. `followers` lists each label with its follower ID, and `item` with `get` names the follower of an item.

After a reload, all reviewers of a session come back on their own. A new session can take over a reviewer of an earlier one with `follow {"adopt":"FOLLOWER_ID","session":"SESSION_ID"}`, where the session is the new one.
