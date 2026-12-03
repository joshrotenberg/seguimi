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
   - with both CLIs installed, the reviewer is the other provider, so that provider sees the code. `reviewer` picks one.
4. **Create what they chose** with one `follow` call per reviewer. Tell them they can change it with `configure`, pause it with `pause` or remove it with `unfollow`.
5. **Offer to record the choice** in the project's instructions file, so later sessions do not ask. Write it only if they agree. For example:
   - `At the start of a session, call seguimi's follow tool with {"focus":"Tests and error handling"}.`
   - `Do not offer seguimi reviewers in this project.`

A follower belongs to one session. Reloading that session brings its reviewer back, but a new session needs its own `follow` call.

Defaults for every project are in `~/.config/seguimi/config.toml`. Change that file only if the user asks.
