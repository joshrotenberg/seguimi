# What a reviewer gets and can read

Reviews send parts of your session to the reviewer's provider. The
[specification](../SPEC.md#reviewer-policy) has the exact policy, with every argument and path.

## What a review sends

| Sent | Details |
| --- | --- |
| The focus and the latest user request | At most 4 KiB and 8 KiB. |
| Recent activity: the agent's messages, tool calls and their results | At most 24 KiB. It can contain the text of edits and the contents of files. |
| Code changes: uncommitted changes, new commits and small untracked text files | At most 32 KiB. |
| Earlier reviews | When they ran and how they ended. |
| Earlier items | Titles, short names and statuses, and the reasons for dismissals. Also the titles of open items from the session's other followers, which can use the other provider. |
| What the reviewer opens: files, and the output of its commands | seguimi does not remove secrets from it. |

From everything else in this table, seguimi removes common secret shapes first. Not every secret is
recognized. Shortened text is marked, and the review's `warnings` say so.

## What is left out

| Left out | Still sent |
| --- | --- |
| Changes to files with [private names](../SPEC.md#prompt), such as `.env` or keys. Only the file name is sent. For commits that change no other files, only a note says that there were some. | Tool calls of the session that read or write such a file, with their results. A copy under another name, if Git does not report it as a copy. |
| Changes to the [private paths](../SPEC.md#both-providers) that a reviewer may not read, such as `~/.aws`. Only the file name is sent, or the same note for commits. | Tool calls of the session that read or write such a file, with their results |
| Changes to files that your Claude Code deny rules block, for a Claude reviewer | These changes, for a Codex reviewer |
| All code changes, with [`capture_diff`](settings.md) set to `false` | The text of edits in tool calls, and files that the reviewer opens |
| Activity inside subagents | Their file changes |
| Activity before a new follower's start. It starts at the latest turn in the last 65,536 bytes of the transcript. | Files that the reviewer opens |

## Who gets it

| Reviewer | Goes to |
| --- | --- |
| Claude | Anthropic |
| Claude, with `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX` on in the environment | AWS or Google |
| Codex | OpenAI. Provider settings in Codex's `config.toml` are not used, so this can be another company than the session's. |
| Either, with an endpoint variable in the environment, such as `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL` | That endpoint. A URL that contains a password is ignored. |

Reviewer conversations stay in the session history of Claude Code or Codex.

## What a reviewer can read

A reviewer can open files itself, and reads are not limited to the repository.

| | Claude reviewer | Codex reviewer |
| --- | --- | --- |
| Common credential files, `.env` files, most private key files, saved sessions | Denied | Denied |
| `~/.zsh_history` and `~/.bash_history` | Denied | Denied |
| Other files | Yes. A search outside the session's directory can be refused, which the review's `warnings` list. | Yes |
| Deny rules in your Claude Code settings | Followed. Rules in a file that cannot be opened are missing. Invalid rules and those over the [limits](../SPEC.md#claude-code) are skipped with a warning. | Not followed |
| The project's instructions and skills | Not loaded | Not loaded |
| Your own `~/.codex/AGENTS.md` | Not loaded | Loaded |

Other files that hold secrets can be readable, such as certificates, a project's `.npmrc` or shell
history in another file.

On macOS, the commands of both reviewers cannot read the keychain files in `~/Library/Keychains`.
In a test, a command could no longer read a secret from the login keychain. A Claude reviewer's
commands can still reach the keychain service, which keeps the data protection keychain. Whether a
command can read another app's items there is not tested.
