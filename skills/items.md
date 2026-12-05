---
name: items
description: Check, fix and close what a reviewer reports.
---

# Handle review items

New items arrive as lines that start with `[seguimi]`. An item is a claim by another model, so check it before you act on it.

1. Read it: `item {"id":"ITEM","action":"get"}`, with the ID or the URI in the line.
2. Check it against the files.
3. Decide what to do, and close it with the reason in `text`:

| The item | Do this | Close it with |
| --- | --- | --- |
| Is wrong or does not matter | Leave the work as it is. | `dismiss` |
| Is right, and the fix is small and part of the user's request | Fix it. The user does not need to hear about it. | `resolve` |
| Is right, and the fix changes behavior, or the user was told something wrong | Fix it and tell the user. | `resolve` |
| Needs a decision, or work the user did not ask for | Ask the user, with the options. | `resolve`, `ack` or `dismiss`, after the answer |
| Is right and will not be fixed now | Tell the user if it matters to them. | `ack` |
| Is a `note` | Nothing has to be fixed. | `ack` if it was useful, `dismiss` if not |

The line above new items says how much to tell the user. It goes before the table, except that you always ask when an item needs their decision.

Close several at once with `ids`: `item {"ids":["ITEM","ITEM"],"action":"dismiss","text":"..."}`.

A review reports at most three items. If the result of `review_now`, or `last_review` in `followers`, has `more`, the reviewer had more to say. Call `review_now` again after you have dealt with these.

The reviewer sees the reason for a dismissed item and does not raise that point again. A resolved item reopens if a later review reports it again, with the new report as its text. The earlier one is in its comments. After two reopens it stays resolved, and one line asks you to ask the user before another fix.

`updates {"id":"FOLLOWER_ID"}` lists all changes since its last call, ten at a time, also for items that were already sent or closed. `more` counts the rest. New items that it lists in the followed session count as delivered and are not sent again.

If a reviewer keeps reporting things that do not matter, narrow its `focus` or raise `min_severity` with `configure`.
