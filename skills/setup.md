---
name: setup
description: Offer and add a reviewer, answer the user's questions about it, and record the project's choice.
---

# Set up seguimi for a project

The `seguimi` skill has the same steps. Do not repeat what you did there, and never offer a reviewer twice in a session. Do not offer one in a subagent or after the user said no.

1. If the project's `AGENTS.md` or `CLAUDE.md` has a line about seguimi, do what it says and skip the rest, unless the user asked for a reviewer.
2. Call `followers`. Each `follow` adds another reviewer. If one is active and the user did not ask for a reviewer, skip the rest. If the user asked for one: when an active one covers the request, skip the rest; when only reviewers with another focus are active, ask whether to add one or to change a focus with `configure`; otherwise go to step 5 now. Leave its `automatic` as it is.
3. Do the user's task. Do not wait for an answer, and do not call `follow` yet.
4. End the reply that reports the work with the offer, in one or two sentences. Recommend one focus that fits the task, and say that reviews use the user's account.
5. If the user asked for a reviewer themselves, call `follow {}`, and pass a focus only for a concern they named. A focus about the current task would narrow the reviewer for the rest of the session. `follow {}` reviews the work from now on with the standing instructions, or with the default focus if the settings file has one. If the user agreed to your offer, call `follow {"focus":"Tests and error handling"}`. Pass `reviewer` only if they name a provider. If the work is already committed, name the commits in the focus. If there is work to review already, then call `review_now` with its `id` and `wait_seconds`, and read any items with `updates`.

## Record the choice

If the user wants a reviewer in every session of this project, or does not want to be asked, offer to add a line to its `AGENTS.md` or `CLAUDE.md`:

- `At the start of a session, call seguimi's followers tool. If no active reviewer covers tests and error handling, call follow with {"focus":"Tests and error handling"}.`
- `Do not suggest seguimi reviewers in this project.`

## What the user may ask

- **Which provider gets the session's content?** The session's own, unless `reviewer` in `~/.config/seguimi/config.toml` or in the `follow` call says otherwise. The reply to `follow` names it.
- **What is sent?** The latest request, excerpts of the recent activity, and diffs of the code changes. The excerpts can include tool results and the text of edits. `"capture_diff":false` leaves out only the diffs.
- **What can it read?** Files on this machine, also outside the project. Common credential files, `.env` files, most private key files, shell history in its usual place and saved sessions are blocked. Other files with secrets can be readable.
- **How does it stop?** `configure` with `"automatic":false` turns off automatic reviews. `unfollow` removes the reviewer and hides its items, which are deleted after `retention_days`.

## Limits

- A reviewer comes back when its session is reloaded. A new session has none.
- It starts near the latest turn. For a focus on something earlier, name a file or commit that has it.
- If `coverage` in `followers` is `partial` or `none`, it did not see all it needed, and `reason` says why.
- Inactive reviewers can belong to other sessions. Remove one only if the user agrees, because its items are hidden too.
- A session that was never in a Git repository gives a reviewer its activity and no diff.
