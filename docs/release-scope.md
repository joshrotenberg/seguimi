# Scope of the first public release

Agreed on 2026-12-04. `SPEC.md` describes the current build and changes with each removal.

## What the release is

seguimi gives a Claude Code or Codex session a second set of eyes. A reviewer follows the session, checks the work against the files, and tells the agent what matters. It never changes anything.

It is small on purpose. It is not a way to run agents, share findings between sessions or react to outside events.

## Summary

| | Now | Release |
| --- | --- | --- |
| Tools | 9 | 7 |
| Settings for a reviewer | 27 | 10 |
| Ways to deliver items | 3 | 1 |

## What stays

**Behavior**

- A reviewer follows a session and reviews on its own, within a limit per hour.
- It reads files and runs read-only commands. The policy is fixed.
- It reports at most three items per review, and does not repeat what was closed.
- It slows down when its reviews are rejected.
- It comes back after a reload, and the session is told when it stops working.
- Secrets are filtered out of what it is sent.
- Both hosts, with a reviewer from either provider.
- Two or three reviewers on one session.

**Tools:** `follow`, `unfollow`, `followers`, `configure`, `review_now`, `updates`, `item`.

**Commands:** `plugin`, `skills` and `report`, and `mcp` and `hook` for the hosts.

**Settings**

| Setting | Why it stays |
| --- | --- |
| `focus` | What to look for. 12 of 16 saved reviewers have one. |
| `label` | Tells two reviewers apart. |
| `reviewer`, `model`, `effort` | Provider, quality and cost. |
| `automatic` | New. Replaces three timing settings, `pause` and `resume`. When off, only `review_now` starts a review. |
| `reviews_per_hour` | Limits cost. |
| `min_severity` | Limits noise. |
| `tell_user` | `never`, `mention` or `detailed`. |
| `capture_diff` | Leaves diffs out of what the provider gets. |

## What is parked

Each feature is removed from the code, not hidden behind a setting. It can return when there is a need for it.

| Parked | Reason |
| --- | --- |
| `pause` and `resume` | `automatic` covers them. |
| `turn_end`, `tool_calls`, `interval_seconds` | One switch is enough. 4 of 16 saved reviewers had reviews at turn end off. |
| `quiet` and `offer` delivery | Items always go to the agent. Issues 122, 137 and 144, all from one day of use, are about `quiet` items or a change of delivery. |
| `stop_block`, `block_severity` | Off by default. It is the only feature that forces a turn. |
| `rechecks`, `disputed` | Off by default. A point that is raised again still reopens its item. |
| `adopt` | A new session starts a new reviewer with one call. |
| `auto_follow` | Reviews cost money, so a person decides where they run. |
| `tell_user = "verbose"` | `detailed` is enough. |
| Resource subscriptions and the follower and item lists as resources | Tools do the same. Guides, schemas and single items stay as resources. |
| An environment variable for each setting | The settings file is enough. `SEGUIMI_CONFIG`, `SEGUIMI_STATE_DIR` and `SEGUIMI_RUNTIME_DIR` stay. So does `SEGUIMI_CAPTURE_DIFF`, because a machine that turned diffs off with it would start to send them. |

These become fixed values: `min_tool_calls`, `min_gap_seconds`, `idle_seconds`, `lines_per_delivery`, `lines_per_hook`, `lines_per_hour`, `max_items`, `max_reopens`, `initial_context_bytes`, `rotate_after_input_tokens`, `timeout_seconds`, `restore`, `max_depth` and `max_concurrent_reviews`.

Of the settings for a reviewer that become fixed, only `idle_seconds` was ever changed on this Mac. Reviewers on other machines were not checked.

**Not built, and not in the release:** issues 19, 22, 23, 24, 25, 92, 134, 138 and 142.

**One gap to fix for the release:** issue 136. A reviewer misses code changes when the session is not in a Git directory.

## Decisions

| Question | Decision |
| --- | --- |
| Remove `quiet` delivery? | Yes. It causes the most confusion. |
| Remove `adopt`? It was to stay if it is needed. | Yes. The cost is that a new session loses the old reviewer's memory. |
| Remove `auto_follow`? | Yes. |
| Keep `report`? | Yes, because the trial needs its numbers. |
| A fresh repository, or this one made public? | A fresh one. |

## Existing reviewers and settings files

- Reviewers saved by today's build must load. Removed settings are ignored. A reviewer with all automatic triggers off gets `automatic = false`.
- A settings file with a removed setting must not be an error. seguimi warns once and names the setting.
- A rollback to the build before the cut must still work.
- Each of these gets a test.

## The public repository

Making this repository public would expose every issue, pull request and old commit. A check found no real secrets, but some text is better left private, and GitHub keeps old versions after an edit.

1. Tag the last full version here, so parked features are easy to find.
2. Make the cut here, in reviewed rounds.
3. Rename this repository to `seguimi-archive` and keep it private.
4. Create a public `seguimi` repository with the trimmed code as its first commit. Update the Git remotes on each machine.
5. Turn on CI there, including Linux.

Before step 4:

- [ ] Find out if a Claude reviewer on macOS can read a keychain password. If it can, close the gap.
- [ ] Compare the reviewer's instructions with the text of the "You should know" plugin. Rewrite anything that is copied.
- [ ] Replace the test fixture that follows Claude Code's own code with one based on observed output, or remove it.
- [ ] Write a shorter `SPEC.md` without issue numbers or private notes.
- [ ] Search the trimmed code for private details again.

## Order

1. Merge pull request 155, then tag the last full version.
2. Make the cut in three rounds, each with a review and an install:
   1. **Delivery:** `quiet` and `offer`, `stop_block`, `rechecks` and `verbose`. This round also makes saved reviewers and settings files with removed settings load.
   2. **Timing:** add `automatic`, remove `pause`, `resume` and the timing settings, and fix the values of the rest.
   3. **The remainder:** `adopt`, `auto_follow`, the parked resources and the environment variables. Shorten the guides.
3. Go public, and get CI working on macOS and Linux.
4. Restart the two-week trial on the trimmed build.
5. Release version 0.1.0.

After that, a new feature needs a reason from real use. Fixes to what is already there come first.
