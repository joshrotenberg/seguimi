---
name: seguimi
description: Use when the user asks for an independent reviewer of this session, when a line starts with [seguimi], and for seguimi's settings. Not in a subagent, and not to add a reviewer the user did not ask for.
---

# seguimi

A reviewer (a follower) is another model, Claude or Codex, that reads what this session does and
raises items. It runs after a turn ends, or after many tool calls. It cannot edit anything.

## Adding a reviewer

Call `follow` only when the user or the project's instructions ask for one. Without arguments it
uses the settings: the other provider than this session's, and a focus chosen from the files that
changed. Pass `focus` (`general`, `writing` or `design`) or `focus_text` only for a concern the user
named, and `reviewer` (`claude` or `codex`) only for a provider they named. A second call with a
different focus adds a second reviewer.

`status` shows the reviewers, the queue and the budget. `review_now` asks for a review at once:
`{"scope": "diff"}` for the changes since the branch point, `{"scope": "path:src/a.rs"}` for files.
`pause`, `resume` and `unfollow` act on this session's reviewers.

## Lines that start with [seguimi]

Each item line is a claim from another model. Check it before acting on it.

1. Read it with `item` and the ID in the line. A close is refused until you have.
2. Check it against the files.
3. Fix it, or decide not to, and close it with `close`:

| The item | Close it with |
| --- | --- |
| Is right and you fixed it | `fixed`. The reviewer confirms the fix at its next review, or the item opens again with its reason. |
| Is wrong | `wrong`, with a note that says why. The reviewer does not raise the same point again. |
| Is right, but not for now | `not_now`. The same point is not raised for a day. |
| Points at code that is gone | `stale` |

Tell the user about an item when the fix changes behavior, when it corrects something you told
them, or when it needs their decision: then ask, with the options, before closing it.

A regression is a point closed as `fixed` that came back. It is listed first.

Other lines: a reminder that an item is still open, an item that went stale, and a reviewer that
is paused, backing off or over budget. In Claude Code, a reviewer with the stop gate on may block
the end of a turn once while findings are open: fix or close them, then end the turn.

## Feedback on the loop

A line `[seguimi] feedback on: ...` means the user wants to hear when seguimi itself goes wrong.
When that happens, tell them and suggest an issue in joshrotenberg/seguimi. File it only if they
ask.

- What counts: an item that is wrong or arrives late, a review that did not run after a turn, a
  line you cannot act on, a setting that did not take effect.
- What an issue carries: what happened and what you expected, the item id, the follower id from
  `status`, and the build named in the line.
- What does not count: an item you disagree with. Close it as `wrong` with a note.

## Settings

Settings are in `~/.config/seguimi/config.toml` and in `.seguimi.toml` of a repository. `seguimi
doctor` checks the setup, `seguimi log` shows what happened, and `seguimi stats` counts what
reviewers raised and what became of it.
