---
name: items
description: Check, fix and close what a reviewer reports.
---

# Handle review items

New items arrive as lines that start with `[seguimi]`. An item is a claim by another model, so check it before acting on it.

1. Read it: `item {"id":"ITEM","action":"get"}`. The ID and the URI in the line both work. This does not change the item's status or what `updates` lists next.
2. Check it against the files.
3. Decide what to do, and close it:

| The item | Do this | Close it with |
| --- | --- | --- |
| Is wrong or does not matter | Leave the work as it is. | `dismiss`, with the reason |
| Is right, and the fix is small and part of the user's request | Fix it. The user does not need to hear about it. | `resolve` |
| Is right, and the fix changes behavior, or the user was told something wrong | Fix it and tell the user. | `resolve` |
| Needs a decision, or work the user did not ask for | Ask the user, with the options. | `resolve`, `ack` or `dismiss`, after the answer |
| Is right and will not be fixed now | Tell the user if it matters to them. | `ack`, with the reason |
| Is a `note` | Nothing has to be fixed. | `ack` if it was useful, `dismiss` if not |

The reviewer sees the reason for a dismissed item and does not raise that point again. If a later review reports a resolved item again, it reopens. After two reopens it stays resolved, and one line asks you to ask the user before another fix.

Give the reason in `text`. To close several items at once, pass `ids`: `item {"ids":["ITEM","ITEM"],"action":"dismiss","text":"..."}`. `unchanged` in the reply means that the item already had that status.

The line above new items says how much to tell the user about them. It goes before the table, except that you always ask when an item needs their decision.

`updates {"id":"FOLLOWER_ID"}` lists what changed since the last `updates`. In the followed session it marks the new items it lists as `delivered`, so they are not pushed.

If a reviewer keeps reporting things the user does not care about, offer to narrow its `focus` or raise its `min_severity` with `configure`.
