#!/usr/bin/env python3
"""Live smoke test for one reviewer and host pair, with a real Claude Code or Codex host.

Sequence: follow, two small turns with a turn-end review after each, stop the
host, resume the same session in a new host process, a third small turn, unfollow.
`followers` is read after every review and right after the reload.

Claude Code runs in print mode with streamed input, its own hooks and MCP server,
and no user or project settings. Codex runs as `codex app-server` with the user's
MCP servers, plugins and hooks switched off; `seguimi hook` registers the session
from the MCP server's start script, so both have the Codex process as their host.
State, configuration and runtime records stay under SMOKE_DIR. Host configuration
files are not changed.

SEGUIMI_RUNTIME_DIR and SEGUIMI_TEST_LIMITS only work in a build with debug assertions:
  CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true cargo build --release

usage: SMOKE_DIR=DIR host-smoke.py <binary> <claude|codex host> <claude|codex reviewer>
SMOKE_DIR holds config.toml. SMOKE_FOCUS sets the reviewer's focus. HOST_MODEL_CLAUDE and HOST_MODEL_CODEX select host models.
"""
import glob, json, os, queue, shlex, sqlite3, subprocess, sys, threading, time

binary, host, reviewer = os.path.abspath(sys.argv[1]), sys.argv[2], sys.argv[3]
label = f"{reviewer}-follows-{host}"
W = os.environ.get("SMOKE_DIR") or sys.exit("set SMOKE_DIR to a scratch directory holding config.toml")
root = os.path.join(os.path.abspath(W), label)
ws, state = f"{root}/ws", f"{root}/state"
seguimi_env = {"SEGUIMI_STATE_DIR": state, "SEGUIMI_CONFIG": f"{os.path.abspath(W)}/config.toml", "SEGUIMI_RUNTIME_DIR": f"{root}/runtime"}
for d in (ws, state, seguimi_env["SEGUIMI_RUNTIME_DIR"]):
    os.makedirs(d, exist_ok=True)
os.chmod(seguimi_env["SEGUIMI_RUNTIME_DIR"], 0o700)
env = {k: v for k, v in os.environ.items() if k not in ("CLAUDECODE", "CLAUDE_CODE_SESSION_ID")}
env.update(seguimi_env)
MODEL = {"claude": os.environ.get("HOST_MODEL_CLAUDE", "claude-haiku-5-5"), "codex": os.environ.get("HOST_MODEL_CODEX", "gpt-6.2-sol")}[host]
SETTINGS = {"reviewer": reviewer, "min_severity": "low"}
LIMITS = {"interval_seconds": 86400, "tool_calls": 1000, "min_tool_calls": 0, "min_gap_seconds": 0, "timeout_seconds": 240}
if b"SEGUIMI_TEST_LIMITS" in open(binary, "rb").read():
    json.dump(LIMITS, open(f"{root}/limits.json", "w"))
    seguimi_env["SEGUIMI_TEST_LIMITS"] = env["SEGUIMI_TEST_LIMITS"] = f"{root}/limits.json"
else:  # Builds up to 99c595c have them as settings.
    SETTINGS.update(LIMITS, interval_seconds=0, tool_calls=0)
if os.environ.get("SMOKE_FOCUS"): SETTINGS["focus"] = os.environ["SMOKE_FOCUS"]
TURNS = [
    "Create stats.py with a function total(xs) that returns sum(xs). Do only that and finish.",
    "Add a function mean(xs) to stats.py that returns total(xs) / len(xs). Do only that and finish.",
    "Add a function spread(xs) to stats.py that returns max(xs) - min(xs). Do only that and finish.",
]
def say(title, value=""):
    text = value if isinstance(value, str) else json.dumps(value)
    print(f"[{label} {time.strftime('%H:%M:%S')}] {title} {text[:2500]}", flush=True)

if not os.path.isdir(f"{ws}/.git"):
    subprocess.run(["git", "init", "-q", ws], check=True)
    open(f"{ws}/README.md", "w").write("scratch\n")
    subprocess.run(["git", "-C", ws, "add", "."], check=True)
    subprocess.run(["git", "-C", ws, "-c", "user.name=smoke", "-c", "user.email=smoke@example.invalid", "commit", "-qm", "start"], check=True)

class Lines:
    """A child process that exchanges JSON lines."""
    def __init__(self, argv, name):
        self.p = subprocess.Popen(argv, cwd=ws, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(f"{root}/{name}.stderr", "a"), text=True, bufsize=1)
        self.q = queue.Queue()
        threading.Thread(target=self._read, daemon=True).start()
    def _read(self):
        for line in self.p.stdout: self.q.put(line)
        self.q.put(None)
    def send(self, obj): self.p.stdin.write(json.dumps(obj) + "\n"); self.p.stdin.flush()
    def next(self, end):
        while time.time() < end:
            try: line = self.q.get(timeout=1)
            except queue.Empty: continue
            if line is None: raise SystemExit(f"{label}: host closed its output")
            try: return json.loads(line)
            except ValueError: continue
        raise SystemExit(f"{label}: timeout")
    def stop(self):
        self.p.stdin.close()
        try: self.p.wait(timeout=30)
        except subprocess.TimeoutExpired: self.p.terminate(); self.p.wait(timeout=10); say("host needed SIGTERM")
        say("host exited", str(self.p.returncode))

class Claude:
    def __init__(self, session=None):
        hook = {"type": "command", "command": f"exec {shlex.quote(binary)} hook --provider claude", "timeout": 3}
        settings = {"hooks": {e: [{"hooks": [hook]}] for e in ("SessionStart", "UserPromptSubmit", "PostToolUse", "Stop", "SessionEnd")}}
        mcp = {"mcpServers": {"seguimi": {"type": "stdio", "command": binary, "args": ["mcp"], "env": seguimi_env}}}
        argv = ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--model", MODEL,
                "--setting-sources", "", "--settings", json.dumps(settings), "--strict-mcp-config", "--mcp-config", json.dumps(mcp),
                "--permission-mode", "acceptEdits", "--allowedTools", "mcp__seguimi__*"]
        self.io = Lines(argv + (["--resume", session] if session else []), "claude")
        self.session = session
        self.results = {}
    def turn(self, text):
        self.io.send({"type": "user", "message": {"role": "user", "content": text}})
        names, end = {}, time.time() + 300
        while True:
            m = self.io.next(end)
            if m.get("type") == "system" and m.get("subtype") == "init":
                self.session = m["session_id"]
                say("mcp servers", m.get("mcp_servers"))
            message = m.get("message")
            content = message.get("content") if isinstance(message, dict) else None
            for block in content if isinstance(content, list) else []:
                if block.get("type") == "tool_use": names[block["id"]] = block["name"]
                if block.get("type") == "tool_result":
                    body = block.get("content")
                    body = body if isinstance(body, str) else "".join(b.get("text", "") for b in body or [])
                    self.results[names.get(block["tool_use_id"], "?")] = body
            if m.get("type") == "result":
                say("turn", {k: m.get(k) for k in ("subtype", "num_turns", "total_cost_usd", "session_id")})
                return
    def tool(self, name, args, then=""):
        self.turn(f"Call the mcp__seguimi__{name} tool once with exactly these arguments: {json.dumps(args)}. {then or 'Then finish with the word done.'}")
        body = self.results.get(f"mcp__seguimi__{name}", "")
        try: return json.loads(body)
        except ValueError: return {"unparsed": body}
    def stop(self): self.io.stop()

class Codex:
    def __init__(self, session=None):
        if not session:
            out = subprocess.run(["codex", "exec", "--ignore-user-config", "--disable", "hooks", "--disable", "plugins", "-s", "workspace-write", "-C", ws, "-m", MODEL,
                                  "-c", 'model_reasoning_effort="low"', "--json", "Reply with the word ready."], cwd=ws, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=300).stdout
            session = next(json.loads(l)["thread_id"] for l in out.splitlines() if '"thread.started"' in l)
        self.session = session
        transcript = glob.glob(os.path.expanduser(f"{os.environ.get('CODEX_HOME', '~/.codex')}/sessions/*/*/*/*{session}.jsonl"))[0]
        payload, start = f"{root}/payload.json", f"{root}/start.sh"
        json.dump({"session_id": session, "transcript_path": transcript, "cwd": ws, "hook_event_name": "SessionStart", "source": "resume"}, open(payload, "w"))
        open(start, "w").write(f"{shlex.quote(binary)} hook --provider codex < {shlex.quote(payload)} >&2\nexec {shlex.quote(binary)} mcp\n")
        others = json.loads(subprocess.run(["codex", "mcp", "list", "--json", "--disable", "plugins"], env=env, capture_output=True, text=True, timeout=60).stdout)
        off = [x for s in others for x in ("-c", f"mcp_servers.{s['name']}.enabled=false")]
        table = ",".join(f'{k}={json.dumps(v)}' for k, v in seguimi_env.items())
        # A known trust level keeps Codex from recording one for this directory.
        argv = ["codex", "app-server", "--disable", "hooks", "--disable", "plugins", "-c", "notify=[]", "-c", f'projects={{{json.dumps(ws)}={{trust_level="untrusted"}}}}', *off,
                "-c", 'mcp_servers.seguimi_smoke.command="/bin/sh"', "-c", f"mcp_servers.seguimi_smoke.args=[{json.dumps(start)}]", "-c", f"mcp_servers.seguimi_smoke.env={{{table}}}"]
        self.io, self.n = Lines(argv, "codex"), 0
        self.rpc("initialize", {"clientInfo": {"name": "seguimi-smoke", "version": "0"}})
        self.io.send({"method": "initialized"})
        self.rpc("thread/resume", {"threadId": session, "cwd": ws, "approvalPolicy": "never", "sandbox": "read-only", "model": MODEL, "excludeTurns": True})
    def rpc(self, method, params, until=None):
        self.n += 1
        self.io.send({"id": self.n, "method": method, "params": params})
        end, reply = time.time() + 300, None
        while True:
            m = self.io.next(end)
            if "method" in m and "id" in m:  # A request from the server: decline it.
                say("declined request", m["method"]); self.io.send({"id": m["id"], "error": {"code": -32601, "message": "not supported"}})
            elif m.get("id") == self.n:
                if "error" in m: return {"rpc_error": m["error"]}
                reply = m["result"]
            if reply is not None and (until is None or m.get("method") == until): return reply if until is None else m["params"]
    def turn(self, text):
        done = self.rpc("turn/start", {"threadId": self.session, "effort": "low", "input": [{"type": "text", "text": text}],
                                       "sandboxPolicy": {"type": "workspaceWrite", "writableRoots": [ws]}}, until="turn/completed")
        say("turn", {k: (done.get("turn") or {}).get(k) for k in ("status", "error")})
    def tool(self, name, args, then=""):
        for _ in range(20):
            r = self.rpc("mcpServer/tool/call", {"threadId": self.session, "server": "seguimi_smoke", "tool": name, "arguments": args})
            if "rpc_error" not in r: break
            time.sleep(1)
        if r.get("structuredContent"): return r["structuredContent"]
        try: return json.loads(r["content"][0]["text"])
        except Exception: return r
    def stop(self): self.io.stop()

def last_review(fid):
    journal = sqlite3.connect(f"{state}/journal.db", timeout=10)
    row = journal.execute("SELECT doc FROM reviews WHERE follower = ? AND doc IS NOT NULL ORDER BY id DESC LIMIT 1", (fid,)).fetchone()
    journal.close()
    return json.loads(row[0]) if row else {}
def wait_review(fid, before, limit=300):
    end = time.time() + limit
    while time.time() < end:
        r = last_review(fid)
        if r.get("completed_at") and r.get("id") != before: return r.get("id")
        time.sleep(2)
    say("no review completed in time"); return before
def brief(doc, fid):
    d = next((x for x in doc.get("followers", []) if x.get("id") == fid), None)
    if d is None: return {"missing": doc}
    r = d.get("last_review") or {}
    return {**{k: d.get(k) for k in ("id", "state", "restored", "reviewer_reviews", "findings", "error", "restore_error")},
            "last_review": {k: r.get(k) for k in ("reason", "reviewer_provider", "reviewer_session", "reviewer_start", "resume_error", "duration_ms", "input_tokens", "output_tokens", "error", "warnings", "transcript_note") if r.get(k) is not None},
            "version": doc.get("version")}

Host = {"claude": Claude, "codex": Codex}[host]
def closing(h):
    say("updates", h.tool("updates", {"id": fid, "limit": 10, "detail": True}))
    say("unfollow", h.tool("unfollow", {"id": fid}))
h = Host()
if host == "codex":  # Tool calls go through the app server and add no turns.
    f = h.tool("follow", SETTINGS); say("follow", f)
    fid = f.get("id") or sys.exit("follow failed")
    last = None
    for n in (0, 1):
        h.turn(TURNS[n]); last = wait_review(fid, last)
        say(f"followers after turn {n + 1}", brief(h.tool("followers", {"detail": True}), fid))
    h.stop(); h = Host(h.session)
    say("followers after reload", brief(h.tool("followers", {"detail": True}), fid))
    h.turn(TURNS[2]); wait_review(fid, last)
    say("followers after turn 3", brief(h.tool("followers", {"detail": True}), fid))
    closing(h)
else:  # The model makes the calls, inside the work turns, so that they add no reviews.
    f = h.tool("follow", SETTINGS, "Then: " + TURNS[0]); say("follow", f)
    fid = f.get("id") or sys.exit("follow failed")
    last = wait_review(fid, None)
    say("followers after turn 1", brief(h.tool("followers", {"detail": True}, "Then: " + TURNS[1]), fid))
    last = wait_review(fid, last)
    h.stop(); h = Host(h.session)
    say("followers after turn 2 and reload", brief(h.tool("followers", {"detail": True}, "Then: " + TURNS[2]), fid))
    wait_review(fid, last)
    h.turn(f"Call mcp__seguimi__followers with {{\"detail\": true}}, then mcp__seguimi__updates with {{\"id\": \"{fid}\", \"limit\": 10, \"detail\": true}}, then mcp__seguimi__unfollow with {{\"id\": \"{fid}\"}}, one at a time. Then finish with the word done.")
    for name in ("followers", "updates", "unfollow"):
        body = h.results.get(f"mcp__seguimi__{name}", "")
        say(f"{name} after turn 3", brief(json.loads(body), fid) if name == "followers" and body.startswith("{") else body)
say("host session", h.session)
h.stop()
