---
name: setup
description: Help the user choose reviewers for a project, including none.
---

# Set up seguimi for a project

The user decides whether this project gets reviewers. None is a fine answer.

1. **Look for an earlier choice.** Check the project's `AGENTS.md` or `CLAUDE.md` for a line about seguimi. If there is one, follow it and do not ask again.
2. **Look at the project** briefly: its language, its tests, and what the user is working on.
3. **Ask the user once**, at a natural point in the work. Offer:
   - no reviewers
   - one general reviewer
   - one or more focused reviewers that fit this project, such as tests, security or docs (see the `patterns` guide)

   Say which one you recommend and why. Also tell the user that:
   - reviews use their Claude Code or Codex account
   - a reviewer uses the session's own provider, or the other one with `{"reviewer":"other"}`. Each review sends that provider the latest request, excerpts of the recent activity and diffs of the code changes. The excerpts can include tool results, paths and the text of edits. Turning `capture_diff` off removes only the diffs. The reviewer can also read files.
   - a Claude reviewer can be refused when it searches outside the session's working directory. A Codex reviewer reads files there too. Neither can read common credential files, `.env` files, most private key files, `~/.zsh_history`, `~/.bash_history`, or saved Claude Code and Codex sessions. Other files that hold secrets can be readable, including shell history that is kept in another file.
4. **Create what they chose** with one `follow` call per reviewer. Tell them they can change it with `configure`, which also turns automatic reviews off and on, or remove it with `unfollow`, which also hides its items. They are deleted after `retention_days`.
5. **Offer to record the choice** in the project's instructions file, so later sessions do not ask. Write it only if they agree. For example:
   - `At the start of a session, call seguimi's followers tool. If no active reviewer covers tests and error handling, call follow with {"focus":"Tests and error handling"}.`
   - `Do not offer seguimi reviewers in this project.`

A follower belongs to one session. Reloading that session brings its reviewers back, but a new session needs its own `follow` call. `follow` always adds a reviewer, so first check `followers` for an active one. If its `automatic` is `false`, leave it off unless the user wants automatic reviews back.

Inactive ones can belong to earlier sessions. Remove one with `unfollow` only if the user agrees, because its items are no longer shown.

A new reviewer starts near the latest turn. It gets no earlier text of the session, so do not give it a focus on something said before that. Name a file instead. After its first review, check `coverage` under `last_review` in `followers`. `none` or `partial` means that it did not see all it needed, and `reason` says what was missing.

When the session's directory is outside Git, a reviewer gets the changes from the repositories that the session edited files in. Changes by shell commands there are not found.

Defaults for every project are in `~/.config/seguimi/config.toml`. Change that file only if the user asks.
