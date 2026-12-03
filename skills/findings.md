---
name: findings
description: Check, fix and close findings.
---

# Handle findings

New findings arrive as lines that start with `[seguimi]`. A finding is a claim by another model, so check it before acting on it.

1. Read it: `finding {"id":"FINDING_ID","action":"get"}`.
2. Check it against the code.
3. Close it with one of these actions:
   - `resolve` after fixing it. The next review checks the fix and can reopen the finding.
   - `dismiss` if it is wrong or does not matter. To say why, first call `finding` with `{"id":"FINDING_ID","action":"note","text":"..."}`.
   - `ack` if it is right but will not be fixed now.

The line above new findings says how much to tell the user about them. Always ask when a finding needs their decision.

Stay on the user's task. Do not start large changes because of a finding without asking them.

If a finding blocks the end of a turn, use one of the actions above and finish. If it is marked `disputed`, ask the user before trying another fix.

`updates {"id":"FOLLOWER_ID"}` lists what changed since the last read. If a reviewer keeps reporting things the user does not care about, offer to narrow its `focus` or raise its `min_severity` with `configure`.
