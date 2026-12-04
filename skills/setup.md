---
name: setup
description: Add reviewers to this session, answer the user's questions about them, and record the project's choice.
---

# Set up seguimi for a project

1. If the project's `AGENTS.md` or `CLAUDE.md` has a line about seguimi, do what it says and do not ask.
2. Check `followers`. Each `follow` adds another reviewer. Leave `automatic` off where it is off.
3. If the user has not agreed yet, recommend one reviewer that fits the task. Say that reviews use the user's account.
4. When they have agreed, call `follow {"focus":"Tests and error handling"}`. Pass `reviewer` only if they name a provider.
5. Offer once to record the choice in that instructions file, so that later sessions do not ask:
   - `At the start of a session, call seguimi's followers tool. If no active reviewer covers tests and error handling, call follow with {"focus":"Tests and error handling"}.`
   - `Do not suggest seguimi reviewers in this project.`

## What the user may ask

- **Which provider gets the session's content?** The session's own, unless `reviewer` in `~/.config/seguimi/config.toml` or in the `follow` call says otherwise. The reply to `follow` names it.
- **What is sent?** The latest request, excerpts of the recent activity, and diffs of the code changes. The excerpts can include tool results and the text of edits. `"capture_diff":false` leaves out only the diffs.
- **What can it read?** Files on this machine, also outside the project. Common credential files, `.env` files, most private key files, shell history in its usual place and saved sessions are blocked. Other files with secrets can be readable.
- **How does it stop?** `configure` with `"automatic":false` turns off automatic reviews. `unfollow` removes the reviewer and hides its items, which are deleted after `retention_days`.

## Limits

- A reviewer comes back when its session is reloaded. A new session has none.
- It starts near the latest turn. For a focus on something earlier, name a file that has it.
- If `coverage` in `followers` is `partial` or `none`, it did not see all it needed, and `reason` says why.
- Inactive reviewers can belong to other sessions. Remove one only if the user agrees, because its items are hidden too.
- A session that was never in a Git repository gives a reviewer its activity and no diff.
