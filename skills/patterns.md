---
name: patterns
description: Follower settings for common needs.
---

# Reviewer patterns

Each example is the arguments of a `follow` call. Settings combine. `configure` accepts the same settings for an existing follower, with its `id`. If the user asks for a setting that your tool definition does not list, pass it anyway, because the definition can be from an older build. seguimi rejects a name it does not know. The reply says when a setting no longer has an effect.

| Need | Arguments |
| --- | --- |
| General review | `{}` |
| One concern | `{"focus":"Tests: missing cases and tests that cannot fail"}` |
| The plan is followed | `{"focus":"Check the work against the plan in PLAN.md"}` |
| Only important items | `{"min_severity":"high"}` |
| Review only on request | `{"automatic":false}`, then call `review_now`, with `wait_seconds` to wait for the result |
| The user hears about every item | `{"tell_user":"detailed"}` |
| The user hears nothing about reviews | `{"tell_user":"never"}` |
| Lower cost | `{"effort":"low","reviews_per_hour":4}` |
| Review by the other provider | `{"reviewer":"other"}` |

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
| Items about things that do not matter | Narrow the focus. Raise `min_severity`. |
| Too many reviews for the work done | Lower `reviews_per_hour`. |
| Items arrive after the work is reported | Call `review_now` with `wait_seconds` before reporting. |
| Reviews wanted only at chosen points | Set `automatic` to `false` and call `review_now`. |
| A problem was missed | Check `followers` for `coverage`, `held` and `failures` first. Then widen the focus. |
| No review left (`held` for `budget`) | Raise `reviews_per_hour`, or wait. |
| No more items are sent | Narrow the focus or raise `min_severity`. `updates` has the rest. |
| Reviews less often (`held` for `back_off`) | Change the focus, or set `automatic` to `true` again to return to the normal pace. |

You can change these settings without asking. Tell the user when you turn off automatic reviews or remove a follower.

## Several reviewers

Call `follow` once for each, with a different `focus`. Two or three is usually enough, because each one uses its own review budget.

Give each one a `label` to tell them apart:

- `follow {"label":"Tests","focus":"Missing cases and tests that cannot fail"}`
- `follow {"label":"Docs","focus":"Claims in the docs that the code contradicts"}`

An item from the first one arrives as `[seguimi] reviewer finding from "Tests", ...`. The result of `updates` has the label too. `followers` lists each label with its follower ID, and `item` with `get` names the follower of an item.

After a reload, all reviewers of a session come back on their own. A new session can take over a reviewer of an earlier one with `follow {"adopt":"FOLLOWER_ID","session":"SESSION_ID"}`, where the session is the new one.
