---
name: items
description: Check, fix and close what a reviewer reports.
---

# Handle review items

New items arrive as lines that start with `[seguimi]`. An item is a claim by another model, so check it before acting on it.

1. Read it: `item {"id":"ITEM","action":"get"}`. The ID and the URI in the line both work.
2. Check it against the code.
3. Close it with one of these actions:
   - `resolve` after fixing it. If a later review reports it again, the item reopens.
   - `dismiss` if it is wrong or does not matter.
   - `ack` if it is right but will not be fixed now.

Give the reason in `text`. To close several items at once, pass `ids`: `item {"ids":["ITEM","ITEM"],"action":"dismiss","text":"..."}`.

The line above new items says how much to tell the user about them. Always ask when an item needs their decision.

Stay on the user's task. Do not start large changes because of an item without asking them.

`updates {"id":"FOLLOWER_ID"}` lists what changed since the last read. If a reviewer keeps reporting things the user does not care about, offer to narrow its `focus` or raise its `min_severity` with `configure`.
