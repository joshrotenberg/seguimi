#!/bin/bash
# Installed as both provider names in an isolated test PATH.
set -eu

provider=${0##*/}
depth=${SEGUIMI_REVIEWER_DEPTH:-0}
root=${0%/*}/..
directory="$root/$provider"
if [ "$depth" = 2 ] && [ -f "$root/codex/nested-probe" ]; then
    directory="$root/codex-level-two"
fi
if [ "${1:-}" = --version ]; then
    printf '.\n' >> "$directory/version-calls"
    if [ "$provider" = claude ]; then
        printf '2.1.334 (Claude Code)\n'
    else
        printf 'codex-cli 0.173.0\n'
    fi
    exit 0
fi

argv=("$@")
resume=
output=
schema=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --resume) resume=$2; shift ;;
        --output-schema|--json-schema) schema=$2; shift ;;
        --output-last-message) output=$2; shift ;;
        -m|--model|--effort|--disable|-c|--sandbox|--setting-sources|--settings|--mcp-config|--permission-mode|--tools)
            shift ;;
        resume) resuming=1 ;;
        -) ;;
        *)
            if [ "${resuming:-0}" = 1 ] && [[ "$1" != --* ]]; then resume=$1; fi ;;
    esac
    shift
done

number=1
while ! /bin/mkdir "$directory/run-$number" 2>/dev/null; do
    [ -d "$directory/run-$number" ] || exit 1
    number=$((number + 1))
done
run="$directory/run-$number"
trap '/usr/bin/touch "$run/exited"' EXIT
trap 'exit 130' INT TERM
printf '%s\0' "${argv[@]}" > "$run/argv"
/usr/bin/env > "$run/env"
printf '%s\n' "$$" > "$run/pid"
pwd -P > "$run/native-cwd"
printf '%s\n' "$depth" > "$run/depth"
printf '%s\n' "$resume" > "$run/resume"
/bin/cat > "$run/stdin"
if [ "$provider" = codex ]; then
    /bin/cp "$schema" "$run/schema"
else
    printf '%s\n' "$schema" > "$run/schema"
fi
if [ "$provider" = claude ]; then
    first_native=10000000-0000-4000-8000-000000000001
else
    first_native=10000000-0000-4000-8000-000000000002
fi
native=${resume:-$first_native}
if [ "$depth" = 2 ]; then native=10000000-0000-4000-8000-000000000004; fi
if [ -f "$directory/fail-resume" ] && [ -z "$resume" ]; then
    native=10000000-0000-4000-8000-000000000003
fi
printf '%s\n' "$native" > "$run/native"
/usr/bin/touch "$run/ready"

if [ -f "$directory/fail-resume" ] && [ "$resume" = "$first_native" ]; then
    if [ "$provider" = codex ]; then
        printf '%s\n' '{"type":"turn.failed","error":{"message":"fixture resume rejected"}}'
    else
        printf '%s\n' '{"type":"result","is_error":true,"result":"fixture resume rejected"}'
    fi
    exit 0
fi
if [ -f "$root/codex/nested-probe" ] && [ "$provider" = codex ]; then
    IFS= read -r probe < "$root/codex/nested-probe"
    SEGUIMI_TEST_REVIEW_PROBE_ROOT="$root" SEGUIMI_TEST_REVIEW_PROBE_LEVEL="$depth" \
        "$probe" --ignored --exact nested_reviewer_mcp_fixture --nocapture \
        > "$directory/probe.log" 2>&1 &
    probe_pid=$!
    printf '%s\n' "$probe_pid" > "$directory/probe-pid"
    wait "$probe_pid"
fi

while [ -f "$directory/hold-turn" ]; do /bin/sleep 0.02; done
if [ -f "$directory/fail-review" ]; then
    printf '%s\n' 'error: fixture model unavailable' >&2
    exit 1
fi
if [ -f "$directory/gate-review-reply" ]; then
    while [ ! -f "$directory/release-review" ]; do /bin/sleep 0.02; done
fi

reply_file="$directory/review-reply"
prompt=$(<"$run/stdin")
if [[ "$prompt" == *"The previous reply was not valid JSON"* ]] && [ -f "$directory/review-retry-reply" ]; then
    reply_file="$directory/review-retry-reply"
fi
structured=1
if [ -f "$reply_file" ]; then
    structured=0
    reply=$(<"$reply_file")
    quoted=$(<"$reply_file.json")
else
    reply='{"findings":[{"severity":"high","title":"Finding '"$number"'","detail":"Reviewer detail","evidence":"fixture.rs:1","fingerprint":"fixture-'"$number"'"}],"rechecks":[]}'
    quoted='"Use the structured output field."'
fi

if [ "$provider" = codex ]; then
    codex_home=${CODEX_HOME:-$HOME/.codex}
    day="$codex_home/sessions/2026/12/02"
    /bin/mkdir -p "$day"
    rollout="$day/rollout-2026-12-02T11-00-00-$native.jsonl"
    printf '%s\n' '{"type":"turn_context","payload":{"model":"fixture-codex-model"}}' >> "$rollout"
    printf '%s\n' '{"type":"thread.started","thread_id":"'"$native"'"}'
    printf '%s\n' '{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":2}}'
    printf '%s\n' "$reply" > "$output"
else
    result='{"type":"result","subtype":"success","is_error":false,"result":'"$quoted"',"session_id":"'"$native"'","usage":{"input_tokens":10,"output_tokens":2}'
    if [ "$structured" = 1 ]; then result="$result,\"structured_output\":$reply"; fi
    if [ -f "$directory/array-reply" ]; then
        printf '%s\n' '[{"type":"system","subtype":"init","model":"fixture-claude-model","claude_code_version":"2.1.000"},'"$result"'}]'
    else
        printf '%s\n' "$result"',"modelUsage":{"fixture-claude-model":{}}}'
    fi
fi
