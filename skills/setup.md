---
name: setup
description: Add reviewers to this session, answer the user's questions about them, and record the project's choice.
---

# Set up seguimi for a project

1. If the project's `AGENTS.md` or `CLAUDE.md` has a line about seguimi, do what it says and do not ask.
2. Check `followers`. Each `follow` adds another reviewer. Leave `automatic` off where it is off.
3. Recommend one reviewer that fits the task. Say that it uses the user's account and which provider gets the session's content.
4. After the user agrees, call `follow {"reviewer":"auto","focus":"Tests and error handling"}`. `auto` is the session's own provider and `other` the one it does not use. Without `reviewer`, the user's settings file decides.
5. Offer once to record the choice in that instructions file, so that later sessions do not ask:
   - `At the start of a session, call seguimi's followers tool. If no reviewer is active, call follow with {"reviewer":"auto","focus":"Tests and error handling"}.`
   - `Do not suggest seguimi reviewers in this project.`

## What the user may ask

- **What is sent?** The latest request, excerpts of the recent activity, and diffs of the code changes. The excerpts can include tool results and the text of edits. `"capture_diff":false` leaves out only the diffs.
- **What can it read?** Files on this machine, also outside the project. Common credential files, `.env` files, most private key files, shell history in its usual place and saved sessions are blocked. Other files with secrets can be readable.
- **How does it stop?** `configure` with `"automatic":false` turns off automatic reviews. `unfollow` removes the reviewer and hides its items, which are deleted after `retention_days`.

## Limits

- A reviewer comes back when its session is reloaded. A new session has none.
- It starts near the latest turn. For a focus on something earlier, name a file that has it.
- If `coverage` in `followers` is `partial` or `none`, it did not see all it needed, and `reason` says why.

Outside a Git repository a reviewer sees the session's activity and no diff.
