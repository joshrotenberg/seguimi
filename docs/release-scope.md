# Scope of the first public release

The rewrite, planned on 2026-12-10, replaces the scope agreed on 2026-12-04. [SPEC.md](../SPEC.md)
is its design and records what is tested.

## What the release is

seguimi gives a Claude Code or Codex session a second set of eyes. A reviewer follows the session,
checks the work against the files, and tells the agent what matters. It never changes anything.

It is small on purpose. It is not a way to run agents, share findings between machines or react to
outside events.

## In 0.1.0

**Behavior**

- Hooks queue reviews, and one worker runs them, so a hook never waits for a reviewer.
- A reviewer of the other provider by default, or the same, or both taking turns.
- Reviews at the end of a turn and during long turns, within hourly budgets.
- Several followers on one session, each with its own focus.
- Git repositories, plain directories and conversations without files.
- Items as one-line hook output, at most three per review, closed by the agent with a reason. A
  `fixed` close is a claim that the reviewer confirms or reopens. `wrong` closes become suppressions
  and slow a follower down.
- Regressions first; no severity.
- An optional stop gate in Claude Code.
- Following by settings: globs for the user, a switch for a repository.
- The fixed reviewer policy, redaction and withheld files of the previous build.
- Old rows are deleted after a window set in the user's settings.
- A setting, off by default, that asks the agent to report problems of the review loop itself.

**Tools:** `follow`, `unfollow`, `pause`, `resume`, `review_now`, `status`, `items`, `item`, `close`,
`scope`, `tag`.

**Commands:** the same, and `log`, `stats`, `doctor`, `suppressions`, `unsuppress` and `plugin`.

**Settings:** [settings.md](settings.md).

## Not in 0.1.0

| Not in | Note |
| --- | --- |
| The stop gate in Codex | Until Codex's stop-block output is tested. |
| The live test matrix | The harness runs its first scenarios. |
| Windows | |
| Following across repositories, shared or remote state, severity | Non-goals in SPEC.md. |
| State of builds before the rewrite | Not read. `doctor` names the old files. |

## Before the release

- [x] CI passes on macOS and Linux.
- [ ] Merge `rewrite` into `main`.
- [ ] A Codex smoke: a Codex host with a Claude reviewer, and a Codex reviewer with its own home.
- [ ] Live checks of the Codex reviewer's policy with its own home.
- [ ] Install from `main` with `seguimi plugin install`, then `seguimi doctor` with no failures.
- [ ] Use it for a week, and fix what comes up first.
