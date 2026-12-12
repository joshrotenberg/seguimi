# What a reviewer gets and can read

Reviews send parts of your session to the reviewer's provider. [SPEC.md](../SPEC.md#reviewer-invocation)
has the launch of each reviewer and its policy.

## What a review sends

| Sent | At most |
| --- | --- |
| A header: the trigger, the focus, the workspace and the scope | 1 KiB |
| Items: open ones, ones closed in the last 7 days with their reasons and notes, and suppressions. Also the open items of the session's other followers, which can use the other provider. | 8 KiB |
| The latest user request | 8 KiB |
| Activity since the last review: the agent's messages, tool calls and their results. It can hold the text of edits and the contents of files. | 24 KiB |
| Changes: uncommitted changes, new commits and small new text files, or for a plain directory the changes since the last review | 32 KiB |
| What the reviewer opens: files, and the output of its commands | |

A review sends at most `budget.max_input_kib` (80 KiB) in all. seguimi removes common secret shapes
from everything but what the reviewer opens, before any cut. Not every secret is recognized. Cuts
are marked, and the review records them (`seguimi log --review ID`).

## What is left out

| Left out | Still sent |
| --- | --- |
| Changes to files with private names: `.env` and `.env.*`, `.envrc`, key files (`*.key`, `*key*.pem`, `*.p12`, `*.pfx`, `*.kdbx`, `id_rsa*`, `id_ecdsa*`, `id_ed25519*`). Only the name is sent. | Tool calls of the session that read or write such a file, with their results |
| Changes to the private paths a reviewer may not read, inside the workspace. Only the name is sent. | The same |
| Activity before the follower started | Files that the reviewer opens |
| Activity inside subagents | Their file changes |

## Who gets it

| Reviewer | Goes to |
| --- | --- |
| Claude | Anthropic |
| Claude, with `CLAUDE_CODE_USE_BEDROCK` or `CLAUDE_CODE_USE_VERTEX` in the environment | AWS or Google |
| Codex | OpenAI. It runs in its own Codex home with only your `auth.json`, so provider settings in your `config.toml` are not used. |
| Either, with an endpoint variable in the environment, such as `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL` | That endpoint |

A reviewer gets only the environment variables on a fixed allowlist. Claude reviewer conversations
stay in Claude Code's history. Codex reviewer sessions stay in the reviewer's own home, next to
seguimi's database.

## What a reviewer can read

A reviewer can open files itself, and reads are not limited to the repository.

| | Claude reviewer | Codex reviewer |
| --- | --- | --- |
| Common credential files, `.env` files, most private key files, saved sessions | Denied | Denied |
| `~/.zsh_history` and `~/.bash_history` | Denied | Denied |
| Other files | Yes | Yes |
| Deny rules in your Claude Code settings | Followed | Not followed |
| The project's instructions and skills | Not loaded | Not loaded |
| Your own `~/.codex/AGENTS.md` | Not loaded | Not loaded: the reviewer's Codex home has none. Not yet checked live. |

Other files that hold secrets can be readable, such as certificates, a project's `.npmrc` or shell
history in another file.

On macOS, the commands of both reviewers cannot read the keychain files in `~/Library/Keychains`. A
Claude reviewer's commands can still reach the keychain service. Whether a command can read another
app's items there is not tested.
