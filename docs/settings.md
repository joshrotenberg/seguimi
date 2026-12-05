# seguimi settings

There are ten settings for a reviewer. Set them in one of three places:

| Where | Applies to |
| --- | --- |
| `[defaults]` in the settings file | New followers |
| `follow` | The follower it creates |
| `configure` | One existing follower |

The settings file is `$XDG_CONFIG_HOME/seguimi/config.toml` (by default
`~/.config/seguimi/config.toml`), or the file that `SEGUIMI_CONFIG` names. Restart open
sessions after changing it.

```toml
retention_days = 30

[hooks]
enabled = true

[defaults]
focus = "Error handling and regressions"
min_severity = "high"

# Optional, for one provider
[reviewers.claude]
model = "claude-model-name"
effort = "low"
```

## For a reviewer

| Setting | Default | Meaning |
| --- | --- | --- |
| `focus` | none | Text that each review gets with the reviewer's standing instructions, at most 4,096 bytes. See [what a reviewer looks for](../README.md#what-a-reviewer-looks-for). |
| `reviewer` | `auto` | `auto` is the session's own provider, `other` the one it does not use, and `claude` or `codex` the one named. `follow` fails if that provider's CLI is not on `PATH`. An existing follower keeps its provider until you set `reviewer`. |
| `model`, `effort` | provider's default | Effort is `low`, `medium` or `high`. The tool's arguments come first, then the provider's table under `[reviewers]`, then `[defaults]`. See [model and effort](#model-and-effort). |
| `tell_user` | `mention` | What the agent tells the user about items: `never` (only when the user must decide), `mention` (in passing) or `detailed` (a short list now and then). |
| `automatic` | `true` | Review on its own. With it off, only `review_now` starts a review. Items of earlier reviews still reach the session. Passing it to `configure` also ends [back-off](reference.md#pace). |
| `reviews_per_hour` | `12` | Limit for each follower. Zero turns off all reviews, also from `review_now`. |
| `min_severity` | `medium` | `low`, `medium`, `high` or `critical`. Items below it are only in `updates`. |
| `capture_diff` | `true` | Whether the reviewer gets diffs of the code changes. [Other text of the changes](privacy.md#what-is-left-out) can still be sent. `SEGUIMI_CAPTURE_DIFF`, set to `true` or `false`, replaces the value in the settings file for new followers. |
| `label` | none | A name that shows which reviewer an item is from. Up to 40 characters without double quotes or square brackets. An empty one removes it. Only `follow` and `configure` accept it. |

### Model and effort

The provider's default is a good start. To spend less, use a model with a lower price, such as Claude
Haiku, or low effort for Codex. In the test below, Haiku wrote more output tokens than the larger
Claude models, so the saving comes from its price.

In 20 small test sessions, each of these setups found every planted problem and reported nothing in
the sessions without one:

| Reviewer | Median duration | Output tokens | Input context |
| --- | --- | --- | --- |
| Claude Haiku 5.5, medium effort | 9 s | 956 | 14,716 |
| Claude Sonnet 5.5, medium effort | 8 s | 451 | 13,526 |
| Claude Opus 5.5, medium effort | 10 s | 482 | 13,558 |
| Codex gpt-6.2-sol, low effort | 15 s | 204 | 12,986 |
| Codex gpt-6.2-sol, medium effort | 16 s | 276 | 13,239 |
| Codex gpt-6.2-sol, high effort | 16 s | 419 | 13,442 |

Tokens are the means for one review. Output tokens count every model call of the review. Input
context is that of the last model call, cached tokens included. A resumed reviewer conversation also sends its earlier turns. The sessions are small, so
the test does not show which setup finds harder problems. [`dev/quality.py`](../dev/quality.py) runs
it with any settings.

## For seguimi

These are only in the settings file.

| Setting | Default | Meaning |
| --- | --- | --- |
| `retention_days` | `30` | When a server starts, it removes items that were closed for that long and followers that were not used for that long. Items that were open for that long become `expired`. |
| `hooks.enabled` | `true` | With it off, sessions are not registered and no items are sent. |

An unknown name is an error. An older build does not know `automatic`, so it does not
start with a settings file that has it.

## Retired settings

These settings have no effect. `followers` names the ones that it found in the
settings file, the environment or a saved follower. `follow` and `configure` ignore the
ones for a reviewer with a warning, except `profile` and `native_args`.

| Settings | Now |
| --- | --- |
| `turn_end`, `tool_calls`, `interval_seconds` | `automatic` turns all automatic reviews on or off. A saved follower that was paused, or had all three off, has it off. |
| `min_tool_calls`, `min_gap_seconds`, `idle_seconds`, `timeout_seconds`, `initial_context_bytes`, `rotate_after_input_tokens`, `max_items`, `max_reopens`, `lines_per_delivery`, `lines_per_hook`, `lines_per_hour`, `max_concurrent_reviews`, `restore`, `max_depth` | The earlier default always applies. |
| `auto_follow`, `delivery`, `stop_block`, `block_severity`, `rechecks`, `profile`, `profiles`, `native_args` | Removed. Items that waited with `quiet` or `offer` delivery are not sent. `updates` and `item` still read them. |
| `tell_user = "verbose"` | Means `detailed`. |
| An environment variable for a setting, such as `SEGUIMI_MODEL` | Settings come from the settings file, `follow` and `configure`. The exception is `SEGUIMI_CAPTURE_DIFF`, which still works. |
