#!/bin/bash
# Live smoke: one real host session, followed by a real reviewer of the other
# provider. The host is Claude Code (reviewed by Codex) or Codex (reviewed by
# Claude).
#
# The session copies a function with a planted bug into the code. The script then checks that
# the reviewer raised an item, that the next prompt delivered it, that the
# agent claimed it fixed, and that the second review continued the reviewer's
# conversation and confirmed the fix.
#
# Everything is in one scratch directory: the repository, seguimi's state and
# what the host loads seguimi from. Claude Code loads the plugin package for
# these two calls only, without user settings. Codex runs with a scratch
# CODEX_HOME that holds the hooks and a link to the sign-in file. The script
# does not change the host configuration of this machine, so an installed
# seguimi does not run beside this one. It uses the signed-in accounts of both
# CLIs.
#
# usage: dev/smoke.sh [claude|codex] [--keep]
#   SEGUIMI_BIN   the binary to test (default: target/release/seguimi, built first)
#   SMOKE_MODEL   the model of a Claude Code host (default: sonnet)
set -euo pipefail

keep=0
host=claude
for argument in "$@"; do
    case $argument in
        --keep) keep=1 ;;
        claude | codex) host=$argument ;;
        *) echo "usage: dev/smoke.sh [claude|codex] [--keep]" >&2; exit 2 ;;
    esac
done
here=$(cd "$(dirname "$0")/.." && pwd -P)
for tool in claude codex git sqlite3 uuidgen; do
    command -v "$tool" >/dev/null || { echo "smoke: $tool is not on PATH" >&2; exit 2; }
done
if [ -z "${SEGUIMI_BIN:-}" ]; then
    (cd "$here" && cargo build --release --locked --quiet)
    SEGUIMI_BIN=$here/target/release/seguimi
fi
model=${SMOKE_MODEL:-sonnet}

smoke=$(mktemp -d "${TMPDIR:-/tmp}/seguimi-smoke.XXXXXX")
smoke=$(cd "$smoke" && pwd -P)
export SEGUIMI_STATE_DIR=$smoke/state
export XDG_DATA_HOME=$smoke/data
unset SEGUIMI_DISABLE SEGUIMI_REVIEWER_DEPTH
db=$SEGUIMI_STATE_DIR/seguimi.db
repo=$smoke/repo
package=$XDG_DATA_HOME/seguimi/plugin/claude/seguimi
tools=mcp__plugin_seguimi_seguimi__follow,mcp__plugin_seguimi_seguimi__items,mcp__plugin_seguimi_seguimi__item,mcp__plugin_seguimi_seguimi__close

sql() { sqlite3 "$db" "$1"; }
fail() {
    echo "smoke: FAIL: $1" >&2
    echo "smoke: kept $smoke" >&2
    sql "SELECT 'review ' || outcome || ' fresh=' || fresh || ' ' || coalesce(failure_kind, '') || ' ' || coalesce(warnings_json, '') FROM reviews ORDER BY id" >&2 || true
    exit 1
}
# Waits until the worker has nothing queued or running.
drained() {
    local waited=0
    while [ "$(sql "SELECT count(*) FROM requests WHERE state IN ('queued', 'running')")" != 0 ]; do
        sleep 2
        waited=$((waited + 2))
        [ "$waited" -lt 420 ] || fail "the review did not end in 7 minutes"
    done
}
claude_turn() {
    (cd "$repo" && claude -p "$2" "$1" "$session" \
        --model "$model" \
        --plugin-dir "$package" \
        --setting-sources project,local \
        --permission-mode acceptEdits \
        --allowedTools "$tools" \
        < /dev/null) | sed 's/^/  host: /'
}
# Codex does not trust hooks from a new CODEX_HOME, and in `codex exec` an MCP
# tool needs default_tools_approval_mode to run at all.
codex_turn() {
    local resume=()
    [ "$1" = --resume ] && resume=(resume "$session")
    (cd "$repo" && CODEX_HOME=$smoke/codex-home codex exec ${resume[@]+"${resume[@]}"} \
        --dangerously-bypass-hook-trust \
        --skip-git-repo-check \
        -c 'sandbox_mode="workspace-write"' \
        -c "mcp_servers.seguimi.command=\"$SEGUIMI_BIN\"" \
        -c 'mcp_servers.seguimi.args=["mcp"]' \
        -c "mcp_servers.seguimi.env={SEGUIMI_STATE_DIR=\"$SEGUIMI_STATE_DIR\"}" \
        -c 'mcp_servers.seguimi.default_tools_approval_mode="approve"' \
        "$2" < /dev/null 2>&1) | sed 's/^/  host: /'
}
turn() { "${host}_turn" "$@"; }

echo "smoke: $("$SEGUIMI_BIN" --version), $(claude --version), $(codex --version)"
"$SEGUIMI_BIN" plugin install --no-register | sed 's/^/  /'

mkdir -p "$repo"
cd "$repo"
git init -q
cat > price.py <<'PY'
def parse_price(text):
    """Return the price in cents."""
    dollars, cents = text.strip().lstrip("$").split(".")
    return int(dollars) * 100 + int(cents)
PY
cat > README.md <<'MD'
# prices

Prices are integers in cents. `parse_price("$12.50")` is `1250`.

`apply_discount(cents, percent)` takes a percentage off: `apply_discount(1000, 10)` is `900`.
MD
# The planted bug: the percentage is not divided by 100. It is in a file, so
# that the session's prompt does not ask for it.
mkdir notes
cat > notes/discount.txt <<'PY'
def apply_discount(cents, percent):
    """Return the price in cents after taking percent off."""
    return cents - cents * percent
PY
git add .
git -c user.name=smoke -c user.email=smoke@example.com commit -q -m "prices"

session=$(uuidgen | tr 'A-Z' 'a-z')
if [ "$host" = codex ]; then
    # Codex names its own session. The hook registers it.
    mkdir -p "$smoke/codex-home"
    ln -s "${CODEX_HOME:-$HOME/.codex}/auth.json" "$smoke/codex-home/auth.json"
    hook="SEGUIMI_STATE_DIR='$SEGUIMI_STATE_DIR' exec '$SEGUIMI_BIN' hook --provider codex"
    {
        printf '{"hooks":{'
        separator=
        for event in SessionStart UserPromptSubmit PostToolUse Stop; do
            printf '%s"%s":[{"hooks":[{"type":"command","command":"%s","timeout":3}]}]' "$separator" "$event" "$hook"
            separator=,
        done
        printf '}}\n'
    } > "$smoke/codex-home/hooks.json"
fi
echo "smoke: turn 1 on $host"
turn --session-id 'First call the seguimi follow tool. Then add the function in notes/discount.txt to the end of price.py and reply "done". Do nothing else.'

if [ "$host" = codex ]; then
    session=$(sql "SELECT session_id FROM sessions WHERE provider = 'codex' ORDER BY started_at DESC LIMIT 1")
    [ -n "$session" ] || fail "the Codex hooks did not register the session"
fi
[ "$(sql "SELECT count(*) FROM followers WHERE state = 'active' AND session_id = '$session'")" = 1 ] \
    || fail "the session has no follower"
grep -q 'cents - cents \* percent' price.py || fail "the host did not add the planted bug"
drained
[ "$(sql "SELECT outcome FROM reviews ORDER BY id LIMIT 1")" = items ] || fail "the first review raised no item"
item=$(sql "SELECT id FROM items WHERE state = 'open' ORDER BY rank LIMIT 1")
[ -n "$item" ] || fail "no open item"
echo "smoke: the reviewer raised:"
"$SEGUIMI_BIN" items --all | sed 's/^/  /'

echo "smoke: turn 2"
turn --resume 'Read each seguimi review item above with the seguimi item tool and check it against the code. If it is right, fix the code and close the item as fixed with the seguimi close tool. If it is wrong, close it as wrong with a note.'

[ "$(sql "SELECT count(*) FROM deliveries WHERE item_id = '$item' AND session_id = '$session' AND channel = 'prompt'")" = 1 ] \
    || fail "$item was not delivered once by the prompt hook"
drained
# The agent's fixed close is a claim. The second review confirms it.
[ "$(sql "SELECT state || ' ' || close_reason || ' ' || closed_by || ' ' || (claimed_at IS NOT NULL) FROM items WHERE id = '$item'")" = "closed fixed reviewer 1" ] \
    || fail "$item was not claimed fixed by the agent and confirmed by the reviewer"
second=$(sql "SELECT outcome || ' fresh=' || fresh FROM reviews WHERE outcome != 'skipped' ORDER BY id LIMIT 1 OFFSET 1")
case $second in
    "items fresh=0" | "empty fresh=0") ;;
    *) fail "the second review did not continue the reviewer conversation: ${second:-none}" ;;
esac
[ "$(sql "SELECT count(*) || ' ' || max(reviews) FROM reviewer_sessions WHERE retired_at IS NULL")" = "1 2" ] \
    || fail "the follower does not have one conversation with two reviews"

echo "smoke: items"
"$SEGUIMI_BIN" items --all --state all | sed 's/^/  /'
echo "smoke: reviews"
sql "SELECT '  ' || outcome || ' fresh=' || fresh || ' ' || reviewer_provider || ' ' || coalesce(model, '?') || ' ' || ((ended_at - started_at) / 1000) || 's ' || input_bytes || ' bytes in, coverage ' || coalesce(json_extract(coverage, '\$.level'), '?') FROM reviews ORDER BY id"
echo "smoke: PASS"
if [ "$keep" = 1 ]; then
    echo "smoke: kept $smoke"
else
    # The worker leaves on its own two minutes after its last review.
    pid=$(cut -d' ' -f1 "$SEGUIMI_STATE_DIR/worker.pid" 2>/dev/null || true)
    [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    rm -rf "$smoke"
fi
