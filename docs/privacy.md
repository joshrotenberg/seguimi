# What a reviewer gets and can read

Reviews send parts of your session to the reviewer's provider. The
[specification](../SPEC.md#reviewer-policy) has the exact policy, with every argument and path.

## What a review sends

| Sent | Not sent |
| --- | --- |
| The latest user request and the focus | The whole session. A new follower starts at the latest turn in the last 65,536 bytes of the transcript. |
| Recent messages of the agent, tool calls and their results | Work inside subagents |
| Uncommitted and new committed changes, and small untracked text files. [`capture_diff`](settings.md) turns these off. | Changes to files with [private names](../SPEC.md#prompt), such as `.env` or keys. They are listed by name only. |

- **Limits:** a review gets at most 24 KiB of activity and 32 KiB of changes. Shortened text is
  marked, and the review's `warnings` say so.
- **Secrets:** common secret shapes are removed first. Not every secret is recognized.
- **Private files can still be in the activity.** If the session reads or writes such a file, the
  tool call is sent, with the same secret removal. A copy under another name is sent like any file.

## Who gets it

Claude reviews go to Anthropic and Codex reviews to OpenAI. By default that is the company the
session already uses. Endpoint variables in the environment, such as `ANTHROPIC_BASE_URL` or
`OPENAI_BASE_URL`, are passed on and change it. Provider settings in Codex's `config.toml` are not
used.

Reviewer conversations stay in the session history of Claude Code or Codex.

## What a reviewer can read

A reviewer can open files itself, and reads are not limited to the repository.

| | Claude reviewer | Codex reviewer |
| --- | --- | --- |
| Common credential files, `.env` files, most private key files, shell history, saved sessions | Denied | Denied |
| Other files | Yes. A search outside the session's directory can be refused, which the review's `warnings` list. | Yes |
| Deny rules in your Claude Code settings | Followed. Rules in a file that cannot be read are missing. | Not followed |
| The project's instructions and skills | Not loaded | Not loaded |
| Your own `~/.codex/AGENTS.md` | Not loaded | Loaded |

Other files that hold secrets can be readable, such as certificates, a project's `.npmrc` or shell
history in another file.

On macOS, a Claude reviewer's sandbox can reach the keychain service. In a test it read an item's
metadata. Whether it can read a secret is not known.
