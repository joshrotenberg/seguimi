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
            """Status, title, kind and comments of every item in the file."""
            records = json.loads(file.read_text())["findings"]
            return [(r.get("status", "new"), r["title"], r.get("kind"), [n["text"] for n in r.get("notes", [])]) for _, r in sorted(records.items(), key=lambda entry: int(entry[0]))]

        def edit(change):
            state = json.loads(file.read_text())
            change(state)
            file.write_text(json.dumps(state))

        server = start(old)
        print("old build", server.version, flush=True)
        reply = server.tool("follow", {"turn_end": False, "interval_seconds": 0, "tool_calls": 0, "lines_per_delivery": 1})
        fid = reply.get("id") or sys.exit(f"follow: {reply}")
        server.close()
        file = next((root / "state").rglob(f"{fid}.json"))
        item = lambda n: {"severity": "high", "title": f"Item {n}", "detail": "d", "evidence": "e", "fingerprint": str(n), "disposition": "open", "delivered": False, "offered": False, "blocked": False}
        edit(lambda state: state.update(findings=[item(n) for n in range(1, 7)]))

        server = start(old, fid)
        settings = server.follower(fid)["settings"]
        change = lambda number, action, **more: server.tool("item", {"id": f"{fid}-{number}", "action": action, **more})
        change(1, "ack")
        change(2, "dismiss", text="from the old build")
        change(3, "resolve")
        # The state after an install: a new hook next to an old server.
        line = pushed(new)
        uri = line[line.index("seguimi://"):].split(")")[0]
        check("a line of the new hook can be read by the old server", "Item 4" in json.dumps(server.rpc("resources/read", {"uri": uri}).get("result")), True)
        server.close()
        expected = [("acked", "Item 1", None, []), ("dismissed", "Item 2", None, ["from the old build"]), ("resolved", "Item 3", None, []), ("delivered", "Item 4", None, []), ("new", "Item 5", None, []), ("new", "Item 6", None, [])]
        check("the old build wrote every item", stored(), expected)

        server = start(new, fid)
        print("new build", server.version, flush=True)
        check("the new build keeps every item", stored(), expected)
        kept = server.follower(fid)["settings"]
        check("the new build keeps every setting", {key: kept.get(key) for key in settings}, settings)
        check("the new build pushes", "Item 5" in pushed(new), True)
        server.tool("configure", {"id": fid, "max_items": 2, "min_gap_seconds": 60})
        server.close()
        # What a review by the new build adds. No reviewer runs here.
        coverage = {"level": "partial", "reason": "r"}
        def reviewed(state):
            state["findings"]["5"].update(kind="note", unrated=True, severity="medium")
            state["last_review"] = {"started_at": 1, "completed_at": 2, "reason": "manual", "coverage": coverage, "dropped": 1, "findings": {"note": 1}}
            state["raised"] = {"conversation": "c", "at": 1}
        edit(reviewed)
        expected[4] = ("delivered", *expected[4][1:])
        expected[5] = ("new", "Item 6", "note", [])
        check("the new build wrote every item", stored(), expected)
        server = start(new, fid)
        follower = server.follower(fid)
        check("the new build shows the coverage", follower["last_review"].get("coverage"), coverage)
        check("a note without a severity has none", change(6, "get").get("severity"), None)
        server.close()

        server = start(old, fid)
        check("a rollback keeps every item", stored(), expected)
        check("the old build reads a note", change(6, "get")["title"], "Item 6")
        check("the old build pushes it", "Item 6" in pushed(old), True)
        change(6, "comment", text="after the rollback")
        server.close()
        expected[5] = ("delivered", "Item 6", "note", ["after the rollback"])

        server = start(new, fid)
        check("the next upgrade keeps every item", stored(), expected)
        follower = server.follower(fid)
        check("new settings survived the rollback", [follower["settings"][key] for key in ("max_items", "min_gap_seconds")], [2, 60])
        check("the coverage survived the rollback", follower["last_review"].get("coverage"), coverage)
        check("an item without a severity still has none", change(6, "get").get("severity"), None)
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
