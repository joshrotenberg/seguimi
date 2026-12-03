#!/usr/bin/env python3
"""Checks that followers survive a change of seguimi builds.

migrate.py items OLD NEW
    Runs without a reviewer, in a temporary directory. The old build creates a
    follower, then both builds change its items in turn: a session that has
    not reloaded, the new build, the old build after a rollback, and the new
    build again. Every item, status and comment must still be there.

migrate.py phase1|phase2 BINARY CWD SESSION PROVIDER REVIEWER LABEL [SECOND_TURN_SCRIPT]
    Runs real reviews. Set SMOKE_DIR (scratch directory with config.toml) and
    TRANSCRIPT (the target transcript path). phase1: the old build follows the
    session, runs one review, and exits without unfollowing. phase2: the new
    build should restore the follower on its own (it adopts it if not), runs a
    review after the second-turn script, and reports whether the reviewer
    resumed the old conversation.

Each server runs for a session that was registered through `seguimi hook`, as
a host would at SessionStart."""
import json, os, pathlib, queue, subprocess, sys, tempfile, threading, time


def hook(binary, cwd, env, provider, session, transcript, event, **more):
    body = {"session_id": session, "transcript_path": str(transcript), "cwd": str(cwd), "hook_event_name": event, **more}
    return subprocess.run([binary, "hook", "--provider", provider], cwd=cwd, env=env, input=json.dumps(body), capture_output=True, text=True, timeout=30)


class Server:
    def __init__(self, binary, cwd, env, stderr):
        self.p = subprocess.Popen([binary, "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(stderr, "w"), text=True, bufsize=1)
        self.lines, self.nid = queue.Queue(), 0
        threading.Thread(target=self.read, daemon=True).start()
        init = self.rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "migrate", "version": "0"}})
        self.version = init["result"]["serverInfo"]["version"]
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def read(self):
        for line in self.p.stdout: self.lines.put(line)
        self.lines.put(None)

    def send(self, message):
        self.p.stdin.write(json.dumps(message) + "\n"); self.p.stdin.flush()

    def rpc(self, method, params, timeout=90):
        self.nid += 1
        self.send({"jsonrpc": "2.0", "id": self.nid, "method": method, "params": params})
        end = time.time() + timeout
        while time.time() < end:
            try: line = self.lines.get(timeout=1)
            except queue.Empty: continue
            if line is None: raise SystemExit(f"server closed during {method}")
            msg = json.loads(line)
            if msg.get("id") == self.nid: return msg
        raise SystemExit(f"timeout waiting for {method}")

    def tool(self, name, args):
        res = self.rpc("tools/call", {"name": name, "arguments": args})
        res = res.get("result") or res
        if "structuredContent" in res: return res["structuredContent"]
        try: return json.loads(res["content"][0]["text"])
        except Exception: return res

    def follower(self, fid, all_=False):
        d = self.tool("followers", {"detail": True, "all": all_})
        return next((x for x in d.get("followers", []) if x.get("id") == fid), d)

    def close(self):
        self.p.stdin.close()
        try: self.p.wait(timeout=30)
        except subprocess.TimeoutExpired: self.p.kill(); print("server killed", flush=True)
        return self.p.returncode


def check(name, got, expected):
    print("ok  " if got == expected else "FAIL", name, flush=True)
    if got != expected: raise SystemExit(f"got      {got}\nexpected {expected}")


def items(old, new):
    old, new = (str(pathlib.Path(path).resolve()) for path in (old, new))
    with tempfile.TemporaryDirectory() as scratch:
        root = pathlib.Path(scratch).resolve()
        session, cwd = "deadbeef-0000-0000-0000-000000000000", root / "work"
        transcript = root / f"home/.claude/projects/test/{session}.jsonl"
        for path in (cwd, transcript.parent, root / "runtime"): path.mkdir(parents=True)
        (root / "runtime").chmod(0o700)
        transcript.write_text("")
        # These stand-ins keep the real providers out. Nothing should start them.
        (root / "bin").mkdir()
        for name in ("claude", "codex"):
            (root / "bin" / name).write_text(f'#!/bin/sh\necho "$0 $*" >> "{root}/started"\nexit 1\n')
            (root / "bin" / name).chmod(0o755)
        env = {"HOME": str(root / "home"), "PATH": f"{root}/bin:/usr/bin:/bin", "SEGUIMI_STATE_DIR": str(root / "state"), "SEGUIMI_CONFIG": str(root / "config.toml"), "SEGUIMI_RUNTIME_DIR": str(root / "runtime")}
        (root / "config.toml").write_text("")

        def start(binary, fid=None):
            hook(binary, cwd, env, "claude", session, transcript, "SessionStart", source="startup")
            server = Server(binary, cwd, env, root / "stderr")
            end = time.time() + 30
            while fid and not server.follower(fid).get("active"):
                if time.time() > end: raise SystemExit(f"not restored: {server.follower(fid, True)}\n{(root / 'stderr').read_text()}")
                time.sleep(0.2)
            return server

        def pushed(binary):
            out = hook(binary, cwd, env, "claude", session, transcript, "PostToolUse", tool_name="Read", tool_input={}).stdout
            return json.loads(out)["hookSpecificOutput"]["additionalContext"] if out.strip() else ""

        def stored():
            """Status, title and comments of every item in the file."""
            records = json.loads(file.read_text())["findings"]
            return [(r.get("status", "new"), r["title"], [n["text"] for n in r.get("notes", [])]) for _, r in sorted(records.items(), key=lambda entry: int(entry[0]))]

        server = start(old)
        print("old build", server.version, flush=True)
        reply = server.tool("follow", {"turn_end": False, "interval_seconds": 0, "tool_calls": 0, "notes_per_delivery": 1})
        fid = reply.get("id") or sys.exit(f"follow: {reply}")
        server.close()
        file = next((root / "state").rglob(f"{fid}.json"))
        state = json.loads(file.read_text())
        state["findings"] = [{"severity": "high", "title": f"Item {n}", "detail": "d", "evidence": "e", "fingerprint": str(n), "disposition": "open", "delivered": False, "offered": False, "blocked": False} for n in range(1, 8)]
        file.write_text(json.dumps(state))

        server = start(old, fid)
        change = lambda name, number, action, **more: server.tool(name, {"id": f"{fid}-{number}", "action": action, **more})
        change("finding", 1, "ack")
        change("finding", 2, "dismiss")
        change("finding", 3, "resolve")
        change("finding", 3, "note", text="from the old build")
        # The state after an install: a new hook next to an old server.
        line = pushed(new)
        uri = line[line.index("seguimi://"):].split(")")[0]
        check("a line of the new hook can be read by the old server", "Item 4" in json.dumps(server.rpc("resources/read", {"uri": uri}).get("result")), True)
        server.close()
        state = json.loads(file.read_text())
        state["findings"]["4"]["status"] = "disputed"
        file.write_text(json.dumps(state))
        expected = [("acked", "Item 1", []), ("dismissed", "Item 2", []), ("resolved", "Item 3", ["from the old build"]), ("delivered", "Item 4", []), ("disputed", "Item 5", []), ("new", "Item 6", []), ("new", "Item 7", [])]
        check("the old build wrote every item", stored(), expected)

        server = start(new, fid)
        print("new build", server.version, flush=True)
        check("the new build keeps every item", stored(), expected)
        check("a setting keeps its value under the new name", server.follower(fid)["settings"]["lines_per_delivery"], 1)
        check("the new build pushes", "Item 6" in pushed(new), True)
        server.tool("item", {"ids": [f"{fid}-4", f"{fid}-6"], "action": "dismiss", "text": "from the new build"})
        server.tool("configure", {"id": fid, "stop_block": True})
        server.close()
        expected[3] = ("dismissed", "Item 4", ["from the new build"])
        expected[5] = ("dismissed", "Item 6", ["from the new build"])
        check("the new build wrote every item", stored(), expected)

        server = start(old, fid)
        check("a rollback keeps every item", stored(), expected)
        # The old build also pushes the disputed item, one line for each hook.
        check("the old build pushes", "Item 7" in pushed(old) + pushed(old), True)
        check("the old build reads a comment of the new one", change("finding", 4, "get")["notes"][0]["text"], "from the new build")
        # Another install while a session still runs the old server.
        state = json.loads(file.read_text())
        state["findings"]["6"]["status"] = "new"
        file.write_text(json.dumps(state))
        check("a new hook knows that the old server is back", f"seguimi://findings/{fid}-7" in pushed(new), True)
        change("finding", 7, "note", text="after the rollback")
        server.close()
        expected[6] = ("delivered", "Item 7", ["after the rollback"])

        server = start(new, fid)
        check("the next upgrade keeps every item", stored(), expected)
        check("a new setting survived the rollback", server.follower(fid)["settings"]["stop_block"], True)
        check("the pending recheck is still in the file", bool(json.loads(file.read_text())["findings"]["2"].get("pending_recheck")), True)
        server.close()
        check("no reviewer was started", (root / "started").exists(), False)
        print("all checks passed", flush=True)


def pick(d):
    r = d.get("last_review") or {}
    return {"state": d.get("state"), "active": d.get("active"), "restored": d.get("restored"), "reviews": d.get("reviewer_reviews"), "items": d.get("items", d.get("findings")),
            "last_review": {k: r.get(k) for k in ("reviewer_session", "reviewer_start", "resume_error", "duration_ms", "input_tokens", "error", "timed_out", "warnings", "rotation_reason")}, "error": d.get("error")}


def phase(phase, binary, cwd, session, provider, reviewer, label, second=None):
    W = os.environ.get("SMOKE_DIR") or sys.exit("set SMOKE_DIR to a scratch directory holding config.toml; state, logs and runtime files go there")
    env = dict(os.environ)
    env.update(SEGUIMI_STATE_DIR=f"{W}/state-{label}", SEGUIMI_CONFIG=f"{W}/config.toml", SEGUIMI_RUNTIME_DIR=f"{W}/runtime-{label}")
    for d in (env["SEGUIMI_STATE_DIR"], env["SEGUIMI_RUNTIME_DIR"]): os.makedirs(d, exist_ok=True)
    started = hook(binary, cwd, env, provider, session, os.environ["TRANSCRIPT"], "SessionStart", source="startup" if phase == "phase1" else "resume")
    print(f"[{label} {phase}] hook exit", started.returncode, started.stdout[:200], started.stderr[:200], flush=True)
    server = Server(binary, cwd, env, f"{W}/server-{label}-{phase}.stderr")
    tool, get = server.tool, server.follower
    print(f"[{label} {phase}] server", server.version, flush=True)

    def wait(fid, review_id_before, limit=300):
        end = time.time() + limit; d = None
        while time.time() < end:
            d = get(fid); r = d.get("last_review") or {}
            if r.get("completed_at") and r.get("id") != review_id_before and d.get("state") != "reviewing": return d
            time.sleep(3)
        return d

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
    print(f"[{label} {phase}] server exit", server.close(), flush=True)


if len(sys.argv) == 4 and sys.argv[1] == "items": items(*sys.argv[2:])
elif len(sys.argv) >= 8 and sys.argv[1] in ("phase1", "phase2"): phase(*sys.argv[1:9])
else: sys.exit(__doc__)
