#!/usr/bin/env python3
"""Migration test between two seguimi builds, with a registered host session.

Set SMOKE_DIR (scratch directory with config.toml) and TRANSCRIPT (the target
transcript path). Each phase registers the target as the host session through
`seguimi hook`, as a host would at SessionStart.

phase1: the old binary follows the host session, runs one review, and exits
without unfollowing.
phase2: the new binary should restore the follower on its own (it adopts it if
not), runs a review after the second-turn script, and reports whether the
reviewer resumed the old conversation.
usage: migrate.py phase1|phase2 <binary> <cwd> <session> <provider> <reviewer> <label> [second-turn-script]"""
import json, os, subprocess, sys, time, queue, threading
phase, binary, cwd, session, provider, reviewer, label = sys.argv[1:8]
second = sys.argv[8] if len(sys.argv) > 8 else None
W = os.environ.get("SMOKE_DIR") or sys.exit("set SMOKE_DIR to a scratch directory holding config.toml; state, logs and runtime files go there")
env = dict(os.environ)
env.update(SEGUIMI_STATE_DIR=f"{W}/state-{label}", SEGUIMI_CONFIG=f"{W}/config.toml", SEGUIMI_RUNTIME_DIR=f"{W}/runtime-{label}")
for d in (env["SEGUIMI_STATE_DIR"], env["SEGUIMI_RUNTIME_DIR"]): os.makedirs(d, exist_ok=True)
transcript = os.environ["TRANSCRIPT"]
hook = subprocess.run([binary, "hook", "--provider", provider], cwd=cwd, env=env, input=json.dumps({"session_id": session, "transcript_path": transcript, "cwd": cwd, "hook_event_name": "SessionStart", "source": "startup" if phase == "phase1" else "resume"}), capture_output=True, text=True, timeout=30)
print(f"[{label} {phase}] hook exit", hook.returncode, hook.stdout[:200], hook.stderr[:200], flush=True)
p = subprocess.Popen([binary, "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{W}/server-{label}-{phase}.stderr", "w"), text=True, bufsize=1)
lines = queue.Queue()
def reader():
    for line in p.stdout: lines.put(line)
    lines.put(None)
threading.Thread(target=reader, daemon=True).start()
nid = 0
def send(o): p.stdin.write(json.dumps(o) + "\n"); p.stdin.flush()
def rpc(method, params, timeout=90):
    global nid; nid += 1
    send({"jsonrpc": "2.0", "id": nid, "method": method, "params": params})
    end = time.time() + timeout
    while time.time() < end:
        try: line = lines.get(timeout=1)
        except queue.Empty: continue
        if line is None: raise SystemExit(f"server closed during {method}")
        msg = json.loads(line)
        if msg.get("id") == nid: return msg
    raise SystemExit(f"timeout waiting for {method}")
def tool(name, args, timeout=90):
    res = rpc("tools/call", {"name": name, "arguments": args}, timeout)
    res = res.get("result") or res
    if "structuredContent" in res: return res["structuredContent"]
    try: return json.loads(res["content"][0]["text"])
    except Exception: return res
def pick(d): 
    r = d.get("last_review") or {}
    return {"state": d.get("state"), "active": d.get("active"), "restored": d.get("restored"), "reviews": d.get("reviewer_reviews"), "findings": d.get("findings"),
            "last_review": {k: r.get(k) for k in ("reviewer_session", "reviewer_start", "resume_error", "duration_ms", "input_tokens", "error", "timed_out", "warnings", "rotation_reason")}, "error": d.get("error")}
def get(fid, all_=False):
    d = tool("followers", {"detail": True, "all": all_})
    return next((x for x in d.get("followers", []) if x.get("id") == fid), d)
def wait(fid, review_id_before, limit=300):
    end = time.time() + limit; d = None
    while time.time() < end:
        d = get(fid); r = d.get("last_review") or {}
        if r.get("completed_at") and r.get("id") != review_id_before and d.get("state") != "reviewing": return d
        time.sleep(3)
    return d
init = rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "migrate", "version": "0"}})
print(f"[{label} {phase}] server", init["result"]["serverInfo"]["version"], flush=True)
send({"jsonrpc": "2.0", "method": "notifications/initialized"})
idfile = f"{W}/follower-{label}.id"
if phase == "phase1":
    f = tool("follow", {"reviewer": reviewer, "delivery": "quiet", "turn_end": False, "interval_seconds": 0, "tool_calls": 0, "timeout_seconds": 240})
    print("follow", json.dumps(f)[:300], flush=True); fid = f["id"]; open(idfile, "w").write(fid)
    print("review_now", json.dumps(tool("review_now", {"id": fid}))[:200], flush=True)
    print("after review:", json.dumps(pick(wait(fid, None)), indent=1), flush=True)
else:
    fid = open(idfile).read().strip()
    print("stored before adopt:", json.dumps(pick(get(fid, True)), indent=1)[:900], flush=True)
    time.sleep(8)
    now = get(fid, True)
    print("after startup:", json.dumps({k: now.get(k) for k in ("state", "active", "restored", "restored_at", "error")}), flush=True)
    if not now.get("active"):
        a = tool("follow", {"adopt": fid})
        print("adopt", json.dumps(a)[:400], flush=True)
    before = (get(fid).get("last_review") or {}).get("id")
    if second:
        subprocess.run(["bash", second], cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300); time.sleep(2)
    print("review_now", json.dumps(tool("review_now", {"id": fid}))[:200], flush=True)
    print("after review:", json.dumps(pick(wait(fid, before)), indent=1), flush=True)
    print("updates", json.dumps(tool("updates", {"id": fid, "limit": 5}))[:700], flush=True)
    print("unfollow", json.dumps(tool("unfollow", {"id": fid}))[:200], flush=True)
p.stdin.close()
try: p.wait(timeout=30)
except subprocess.TimeoutExpired: p.kill(); print("server killed", flush=True)
print(f"[{label} {phase}] server exit", p.returncode, flush=True)
