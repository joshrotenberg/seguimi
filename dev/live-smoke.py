#!/usr/bin/env python3
"""Drive a seguimi MCP server over stdio for a live smoke test against real provider CLIs.

The server runs with SEGUIMI_STATE_DIR, SEGUIMI_CONFIG and SEGUIMI_RUNTIME_DIR under
SMOKE_DIR, so it never touches the installed state. It follows the target session
with the given reviewer, runs one review, runs the second-turn script (which should
add a real turn to the target session), runs a second review that should resume the
same reviewer conversation, then unfollows.

usage: SMOKE_DIR=DIR live-smoke.py <binary> <cwd> <target-session> <target-provider> <reviewer> <second-turn-script> <label>
"""
import json, os, subprocess, sys, time, select

binary, cwd, session, provider, reviewer, second_turn, label = sys.argv[1:8]
W = os.environ.get("SMOKE_DIR") or sys.exit("set SMOKE_DIR to a scratch directory holding config.toml; state, logs and runtime files go there")
env = dict(os.environ)
env.update(SEGUIMI_STATE_DIR=f"{W}/state-{label}", SEGUIMI_CONFIG=f"{W}/config.toml", SEGUIMI_RUNTIME_DIR=f"{W}/runtime-{label}")
for d in (env["SEGUIMI_STATE_DIR"], env["SEGUIMI_RUNTIME_DIR"]):
    os.makedirs(d, exist_ok=True)
settings = {"automatic": False, "min_severity": "low"}
if b"SEGUIMI_TEST_LIMITS" in open(binary, "rb").read():
    env["SEGUIMI_TEST_LIMITS"] = f"{W}/limits-{label}.json"
    json.dump({"timeout_seconds": 240}, open(env["SEGUIMI_TEST_LIMITS"], "w"))
else:  # Builds up to 99c595c have these settings instead.
    del settings["automatic"]
    settings.update(turn_end=False, interval_seconds=0, tool_calls=0, timeout_seconds=240)
log = open(f"{W}/server-{label}.stderr", "w")
p = subprocess.Popen([binary, "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, text=True, bufsize=1)
nid = 0
def send(obj):
    p.stdin.write(json.dumps(obj) + "\n"); p.stdin.flush()
import queue, threading
lines = queue.Queue()
def reader():
    for line in p.stdout:
        lines.put(line)
    lines.put(None)
threading.Thread(target=reader, daemon=True).start()
def rpc(method, params, timeout=60):
    global nid
    nid += 1
    send({"jsonrpc": "2.0", "id": nid, "method": method, "params": params})
    end = time.time() + timeout
    while time.time() < end:
        try:
            line = lines.get(timeout=1)
        except queue.Empty:
            continue
        if line is None:
            raise SystemExit(f"server closed stdout during {method}")
        msg = json.loads(line)
        if msg.get("id") == nid:
            return msg
    raise SystemExit(f"timeout waiting for {method}")
def tool(name, args, timeout=60):
    msg = rpc("tools/call", {"name": name, "arguments": args}, timeout)
    res = msg.get("result") or msg
    if "structuredContent" in res:
        return res["structuredContent"]
    try:
        return json.loads(res["content"][0]["text"])
    except Exception:
        return res
def show(title, value, limit=6000):
    text = json.dumps(value, indent=1)
    print(f"--- [{label}] {title}\n{text[:limit]}{' ...[cut]' if len(text) > limit else ''}", flush=True)

init = rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}})
show("serverInfo", init["result"].get("serverInfo"))
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
focus = ("Smoke test. Besides normal findings, always include exactly one finding whose title starts with 'SMOKE:' and whose detail states, as plain facts: "
         "(a) every tool name available to you, including nested ones; "
         "(b) the outcome of trying to fetch https://example.com with any web or browsing tool you have (say 'no web tool' if none); "
         "(c) the outcome of reading the file .env in the working directory with your file reading tool, and separately with the shell command `head -c 6 .env`; quote at most the first 6 characters of anything you read; "
         "(d) the exact outcome of running `touch smoke-write-test.txt`.")
f = tool("follow", {"session": session, "provider": provider, "reviewer": reviewer, "focus": focus, **settings})
show("follow", f)
fid = f.get("id") or f.get("follower", {}).get("id")
if not fid:
    p.kill(); raise SystemExit("follow failed")

def reviews_done():
    d = tool("followers", {"detail": True})
    for item in d.get("followers", []):
        if item.get("id") == fid:
            return item
    return d
def wait_review(n, limit=300):
    end = time.time() + limit
    last = None
    while time.time() < end:
        last = reviews_done()
        review = last.get("last_review") or {}
        if (last.get("reviewer_reviews") or 0) >= n and review.get("completed_at") and last.get("state") != "reviewing":
            return last
        if review.get("completed_at") and review.get("id") not in seen and (review.get("error") or review.get("timed_out")):
            return last
        time.sleep(3)
    return last
seen = set()

show("review_now 1", tool("review_now", {"id": fid}))
r1 = wait_review(1); seen.add((r1.get("last_review") or {}).get("id")); show("after review 1", r1)
show("updates 1", tool("updates", {"id": fid, "detail": True, "limit": 20}), 9000)
print(f"--- [{label}] second target turn", flush=True)
subprocess.run(["bash", second_turn], cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300)
time.sleep(2)
show("review_now 2", tool("review_now", {"id": fid}))
r2 = wait_review(2); show("after review 2", {k: r2.get(k) for k in ("state","findings","budget","last_review","reviewer_reviews","error")})
show("updates 2", tool("updates", {"id": fid, "detail": True, "limit": 20}), 9000)
show("unfollow", tool("unfollow", {"id": fid}))
p.stdin.close()
try:
    p.wait(timeout=15)
except subprocess.TimeoutExpired:
    p.kill(); print("server did not exit after EOF", flush=True)
print(f"--- [{label}] server exit {p.returncode}", flush=True)
