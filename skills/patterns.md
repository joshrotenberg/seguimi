---
name: patterns
description: Reviewer settings for common needs, and how to tune a reviewer.
---

# Reviewer patterns

These are arguments of `follow`, and they combine. `configure` takes the same ones with the `id` of an existing reviewer. Call `follow` only after the user agrees or if the project's instructions file says so. Change `reviewer` only after the user agrees.

| Need | Arguments |
| --- | --- |
| General review | `{}` |
| One concern | `{"focus":"Tests: missing cases and tests that cannot fail"}` |
| The plan is followed | `{"focus":"Check the work against the plan in PLAN.md"}` |
| Only important items | `{"min_severity":"high"}` |
| Review only on request | `{"automatic":false}`, then `review_now` |
| The user hears about every item | `{"tell_user":"detailed"}` |
| The user hears only about decisions | `{"tell_user":"never"}` |
| Lower cost | `{"effort":"low","reviews_per_hour":4}` |
| Review by the other provider, which then gets the session's content | `{"reviewer":"other"}` |

If the user asks for a setting that your tool definition does not list, pass it anyway. The definition can be from an older build.

## Focus

Without a focus, a reviewer reports real problems of any kind. A focus is added to that: it reports what the focus asks for, and other points only when they are high or critical. Name what to check and what to leave out, such as "Report only problems in the code under `src/`". Common credential files, `.env` files, most private key files and saved sessions are blocked. Other files with secrets can be readable. A Claude reviewer can be refused when it searches outside the session's directory.

## Several reviewers

Call `follow` once for each, with its own `focus` and `label`. Two or three is usually enough, because each has its own review budget.

- `follow {"label":"Tests","focus":"Missing cases and tests that cannot fail"}`
- `follow {"label":"Docs","focus":"Claims in the docs that the code contradicts"}`

The label is in the line of each item and in `followers`.

## Tuning

A reviewer waits for three tool calls or changed files, and for five minutes after its last review. `followers` shows a review that waits, and why, under `held`.

| Sign | Change with `configure` |
| --- | --- |
| Items about things that do not matter | Narrow the focus. Raise `min_severity`. |
| Too many reviews for the work done | Lower `reviews_per_hour`. |
| Items arrive after the work is reported | Call `review_now` with `wait_seconds` before reporting. |
| Reviews wanted only at chosen points | Set `automatic` to `false` and call `review_now`. |
| A problem was missed | Check `coverage`, `held` and `failures` in `followers` first. Then widen the focus. |
| No review left (`held` for `budget`) | Raise `reviews_per_hour`, or wait. |
| No more items are sent | Narrow the focus or raise `min_severity`. `updates` has the rest. |
| Reviews less often (`held` for `back_off`) | Its items were not used. Change the focus, or set `automatic` to `true` again to return to the normal pace. |

You can make these changes without asking. Tell the user when you turn off automatic reviews or remove a reviewer. Inactive reviewers can belong to other sessions. Remove one only if the user agrees, because its items are hidden too.
