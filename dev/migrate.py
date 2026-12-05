#!/usr/bin/env python3
"""Checks that followers survive a change of seguimi builds.

migrate.py items OLD NEW
    Runs without a reviewer, in a temporary directory. Both builds keep
    followers in the journal. The old build creates a follower, then both
    builds change its items in turn: a session that has not reloaded, the new
    build, the old build after a rollback, and the new build again. Every item,
    status and comment must still be there, and automatic reviews must stay on
    or off. If the old build can move the follower to another session, the new
    one must restore it there.

migrate.py journal OLD NEW
    Runs without a reviewer, in a temporary directory. OLD keeps followers in
    files and NEW in the journal. Checks each case of the upgrade,
    then a rollback and a second upgrade.

migrate.py phase1|phase2 BINARY CWD SESSION PROVIDER REVIEWER LABEL [SECOND_TURN_SCRIPT]
    Runs real reviews. Set SMOKE_DIR (scratch directory with config.toml) and
    TRANSCRIPT (the target transcript path). phase1: the old build follows the
    session, runs one review, and exits without unfollowing. phase2: the new
    build should restore the follower on its own (it uses configure if not), runs a
    review after the second-turn script, and reports whether the reviewer
    resumed the old conversation.

items and journal need builds with debug assertions, as `cargo build` makes
them. A release build ignores the limits that these modes set.

Each server runs for a session that was registered through `seguimi hook`, as
a host would at SessionStart."""
import json, os, pathlib, queue, re, sqlite3, subprocess, sys, tempfile, threading, time


def hook(binary, cwd, env, provider, session, transcript, event, **more):
    body = {"session_id": session, "transcript_path": str(transcript), "cwd": str(cwd), "hook_event_name": event, **more}
    return subprocess.run([binary, "hook", "--provider", provider], cwd=cwd, env=env, input=json.dumps(body), capture_output=True, text=True, timeout=30)


class Server:
    def __init__(self, binary, cwd, env, stderr):
        self.p = subprocess.Popen([binary, "mcp"], cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(stderr, "w"), text=True, bufsize=1)
        self.lines, self.nid = queue.Queue(), 0
        threading.Thread(target=self.read, daemon=True).start()
        try: init = self.rpc("initialize", {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "migrate", "version": "0"}})
        except SystemExit: self.p.kill(); raise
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

    def takes(self, name):
        """Whether follow has this argument."""
        tools = self.rpc("tools/list", {})["result"]["tools"]
        return name in next(tool for tool in tools if tool["name"] == "follow")["inputSchema"]["properties"]

    def off(self):
        """Arguments of follow that turn automatic reviews off, for any build."""
        if self.takes("automatic"): return {"automatic": False}
        return {"turn_end": False, "interval_seconds": 0, "tool_calls": 0}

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


SESSION = "deadbeef-0000-0000-0000-000000000000"


REMOVED = (
    "delivery", "stop_block", "block_severity", "rechecks", "turn_end", "tool_calls", "interval_seconds", "min_tool_calls",
    "min_gap_seconds", "idle_seconds", "lines_per_delivery", "lines_per_hook", "lines_per_hour", "max_items", "max_reopens",
    "initial_context_bytes", "rotate_after_input_tokens", "timeout_seconds",
)


def prepare(root):
    """A home directory, a working directory and an environment for the builds."""
    cwd, transcript = root / "work", root / f"home/.claude/projects/test/{SESSION}.jsonl"
    for path in (cwd, transcript.parent, root / "runtime"): path.mkdir(parents=True)
    (root / "runtime").chmod(0o700)
    transcript.write_text("")
    # These stand-ins keep the real providers out. Nothing should start them.
    (root / "bin").mkdir()
    for name in ("claude", "codex"):
        (root / "bin" / name).write_text(f'#!/bin/sh\necho "$0 $*" >> "{root}/started"\nexit 1\n')
        (root / "bin" / name).chmod(0o755)
    (root / "config.toml").write_text("")
    # Builds without a setting for this limit take it from here.
    (root / "limits.json").write_text('{"lines_per_delivery": 1}')
    env = {"SEGUIMI_TEST_LIMITS": str(root / "limits.json"), "HOME": str(root / "home"), "PATH": f"{root}/bin:/usr/bin:/bin", "SEGUIMI_STATE_DIR": str(root / "state"), "SEGUIMI_CONFIG": str(root / "config.toml"), "SEGUIMI_RUNTIME_DIR": str(root / "runtime")}
    return cwd, transcript, env


def item(n):
    return {"severity": "high", "title": f"Item {n}", "detail": "d", "evidence": "e", "fingerprint": str(n), "disposition": "open", "delivered": False, "offered": False, "blocked": False, "status": "new"}


def items(old, new):
    old, new = (str(pathlib.Path(path).resolve()) for path in (old, new))
    with tempfile.TemporaryDirectory() as scratch:
        root, session = pathlib.Path(scratch).resolve(), SESSION
        cwd, transcript, env = prepare(root)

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
            """Status, title, kind and comments of every item in the journal."""
            rows = sql("SELECT doc FROM items WHERE follower = ? ORDER BY idx", fid)
            return [(r["status"], r["title"], r.get("kind"), [n["text"] for n in r.get("notes", [])]) for r in (json.loads(doc) for doc, in rows)]

        def sql(query, *values):
            journal = sqlite3.connect(root / "state/journal.db")
            with journal: rows = journal.execute(query, values).fetchall()
            journal.close()
            return rows

        def saved_settings():
            return json.loads(sql("SELECT doc FROM followers WHERE id = ?", fid)[0][0])["settings"]

        def automatic(binary, change=None):
            """Whether a build starts reviews by itself, before a change."""
            server = start(binary, fid)
            follower = server.follower(fid)
            settings = follower["settings"]
            if change is not None: server.tool("configure", {"id": fid, "automatic": change})
            server.close()
            if "turn_end" not in settings: return settings["automatic"]
            return follower["state"] != "paused" and any(settings[key] for key in ("turn_end", "interval_seconds", "tool_calls"))

        server = start(old)
        print("old build", server.version, flush=True)
        off = server.off()
        reply = server.tool("follow", off)
        fid = reply.get("id") or sys.exit(f"follow: {reply}")
        server.close()
        # Builds with this setting read it here.
        sql("UPDATE followers SET doc = json_set(doc, '$.settings.notes_per_delivery', 1) WHERE id = ?", fid)
        for n in range(6): sql("INSERT INTO items (follower, idx, doc) VALUES (?, ?, ?)", fid, n, json.dumps(item(n + 1)))

        server = start(old, fid)
        # Newer builds show a value in place of a null, and do not show removed settings.
        settings = {key: value for key, value in server.follower(fid)["settings"].items() if value is not None and key not in (*REMOVED, "automatic")}
        saved = saved_settings()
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
        server.tool("configure", {"id": fid, "reviews_per_hour": 9, "min_severity": "low"})
        server.close()
        # What a review by the new build adds. No reviewer runs here.
        coverage = {"level": "partial", "reason": "r"}
        review = {"started_at": 1, "completed_at": 2, "reason": "manual", "coverage": coverage, "dropped": 1, "findings": {"note": 1}}
        sql("UPDATE items SET doc = json_set(doc, '$.kind', 'note', '$.unrated', json('true'), '$.severity', 'medium') WHERE follower = ? AND idx = 5", fid)
        sql("INSERT INTO reviews (follower, at, doc) VALUES (?, 2, ?)", fid, json.dumps(review))
        sql("UPDATE followers SET doc = json_set(doc, '$.raised', json(?)) WHERE id = ?", '{"conversation": "c", "at": 1}', fid)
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
        check("new settings survived the rollback", [follower["settings"][key] for key in ("reviews_per_hour", "min_severity")], [9, "low"])
        check("the coverage survived the rollback", follower["last_review"].get("coverage"), coverage)
        check("an item without a severity still has none", change(6, "get").get("severity"), None)
        server.close()
        if ("automatic" in kept) != ("automatic" in off):
            # `with_switch` has the setting, and `without` has the settings that it replaced.
            with_switch, without = (new, old) if "automatic" in kept else (old, new)
            now = saved_settings()
            check("the saved values of removed settings are unchanged", {key: now[key] for key in REMOVED if key in saved}, {key: saved[key] for key in REMOVED if key in saved})
            check("automatic reviews are off in both builds", (automatic(without), automatic(with_switch, True)), (False, False))
            check("they are on in both after they were turned on", (automatic(without), automatic(with_switch, False)), (True, True))
            check("and off in both after they were turned off", (automatic(without), automatic(with_switch)), (False, False))
        server = start(old, fid)
        movable = server.takes("adopt")
        server.close()
        if movable:
            expected = stored()
            hook(old, cwd, env, "claude", session, transcript, "SessionEnd", reason="other")
            session = SESSION.replace("dead", "cafe")
            transcript = transcript.with_name(f"{session}.jsonl")
            transcript.write_text("")
            server = start(old)
            server.tool("follow", {"adopt": fid, "session": session, "provider": "claude"})
            check("the old build moved the follower", server.follower(fid)["target"]["id"], session)
            server.close()
            for binary in (new, old, new):
                server = start(binary, fid)
                check("a moved follower returns with its items", stored(), expected)
                check("they keep their session", change(1, "get")["session"]["id"], SESSION)
                server.close()
        check("no reviewer was started", (root / "started").exists(), False)
        print("all checks passed", flush=True)


def journal(old, new):
    old, new = (str(pathlib.Path(path).resolve()) for path in (old, new))
    with tempfile.TemporaryDirectory() as scratch:
        root = pathlib.Path(scratch).resolve()
        cwd, transcript, env = prepare(root)
        state, other = root / "state", SESSION.replace("dead", "cafe")
        followers, told = state / "followers", state / f"reload-told/claude-{SESSION}"
        transcript.with_name(f"{other}.jsonl").write_text("")

        def run(binary, event, session=SESSION):
            path = transcript.with_name(f"{session}.jsonl")
            more = {"source": "startup"} if event == "SessionStart" else {}
            reply = hook(binary, cwd, env, "claude", session, path, event, **more)
            check_quiet(reply.stderr)
            return json.loads(reply.stdout)["hookSpecificOutput"]["additionalContext"] if reply.stdout.strip() else ""

        def check_quiet(stderr):
            if stderr: raise SystemExit(f"hook: {stderr}")

        def start(binary, session=SESSION, restored=()):
            run(binary, "SessionStart", session)
            server, end = Server(binary, cwd, env, root / "stderr"), time.time() + 30
            while not all(server.follower(fid).get("active") for fid in restored):
                if time.time() > end: raise SystemExit(f"not restored: {server.tool('followers', {'all': True})}\n{(root / 'stderr').read_text()}")
                time.sleep(0.2)
            # Older builds say "restore and auto-follow complete".
            while not re.search("restore (and auto-follow )?complete", (root / "stderr").read_text()):
                if time.time() > end: raise SystemExit(f"not started: {(root / 'stderr').read_text()}")
                time.sleep(0.05)
            return server

        def statuses(server, fid):
            return [server.tool("item", {"id": f"{fid}-{n}", "action": "get"}).get("status") for n in range(1, 7)]

        def unread(server, fid):
            return [entry["title"] for entry in server.tool("updates", {"id": fid, "limit": 2})["updates"]]

        def follow(server):
            off = server.off()
            reply = server.tool("follow", off if "automatic" in off else {**off, "lines_per_delivery": 1})
            return reply.get("id") or sys.exit(f"follow: {reply}")

        server = start(old)
        print("old build", server.version, flush=True)
        first = follow(server)
        server.close()
        file = followers / f"{first}.json"
        saved = json.loads(file.read_text())
        saved["findings"] = [item(n) for n in range(1, 7)]
        file.write_text(json.dumps(saved))
        server = start(old, restored=[first])
        server.tool("item", {"id": f"{first}-1", "action": "ack"})
        server.tool("item", {"id": f"{first}-2", "action": "dismiss", "text": "why"})
        check("the old build gives the first page", unread(server, first), ["Item 1", "Item 2"])
        expected = statuses(server, first)
        check("the old build has new items", expected[-1], "new")

        # The new build is installed. The session has not reloaded.
        content = file.read_bytes()
        check("a hook before any new server asks for a reload", "Reload the session" in run(new, "UserPromptSubmit"), True)
        check("it asks once an hour", run(new, "UserPromptSubmit"), "")
        check("a session without followers hears nothing", run(new, "UserPromptSubmit", other), "")
        check("hooks do not create the journal", list(state.glob("journal.db*")), [])
        newer = start(new, other)
        print("new build", newer.version, flush=True)
        row = newer.follower(first, True)
        check("a new server sees the follower of the old one", (row.get("id"), row.get("leased_elsewhere")), (first, True))
        check("and leaves its file alone", file.read_bytes() == content, True)
        os.utime(told, (time.time() - 4000,) * 2)
        check("the hook asks again after an hour", "Reload the session" in run(new, "UserPromptSubmit"), True)
        check("and only then", run(new, "UserPromptSubmit"), "")
        newer.close()

        second = follow(server)
        check("the old server still writes files", (followers / f"{second}.json").exists(), True)
        server.close()
        content = file.read_bytes()

        os.utime(told, (time.time() - 4000,) * 2)
        server = start(new, restored=[first, second])
        rows = [row["id"] for row in server.tool("followers", {"all": True})["followers"]]
        check("the reloaded session has each follower once", sorted(rows), sorted([first, second]))
        check("every status survived", statuses(server, first), expected)
        check("the cursor survived", unread(server, first), ["Item 3", "Item 4"])
        check("the files moved", (sorted(path.stem for path in (followers / "imported").iterdir()), list(followers.glob("*.json"))), (sorted([first, second]), []))
        check("the moved file is unchanged", (followers / f"imported/{first}.json").read_bytes() == content, True)
        line = run(new, "UserPromptSubmit")
        check("a hook delivers the next new item and asks nothing", ("Item 5" in line, "Reload" in line), (True, False))
        server.tool("item", {"id": f"{first}-6", "action": "ack"})
        server.close()

        aside = root / "aside"
        aside.mkdir()
        for path in state.glob("journal.db*"): path.rename(aside / path.name)
        for path in (followers / "imported").iterdir(): path.rename(followers / path.name)
        server = start(old, restored=[first, second])
        check("a rollback returns the followers as they were at the import", statuses(server, first), expected)
        check("the old build delivers again", "Item 3" in run(old, "UserPromptSubmit"), True)
        server.tool("item", {"id": f"{first}-5", "action": "resolve"})
        expected = statuses(server, first)
        server.close()

        server = start(new, restored=[first, second])
        check("a later upgrade imports them again", statuses(server, first), expected)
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
        f = tool("follow", {"reviewer": reviewer, **server.off()})
        print("follow", json.dumps(f)[:300], flush=True); fid = f["id"]; open(idfile, "w").write(fid)
        print("review_now", json.dumps(tool("review_now", {"id": fid}))[:200], flush=True)
        print("after review:", json.dumps(pick(wait(fid, None)), indent=1), flush=True)
    else:
        fid = open(idfile).read().strip()
        print("stored:", json.dumps(pick(get(fid, True)), indent=1)[:900], flush=True)
        time.sleep(8)
        now = get(fid, True)
        print("after startup:", json.dumps({k: now.get(k) for k in ("state", "active", "restored", "restored_at", "error")}), flush=True)
        if not now.get("active"):
            print("configure", json.dumps(tool("configure", {"id": fid, **server.off()}))[:400], flush=True)
        before = (get(fid).get("last_review") or {}).get("id")
        if second:
            subprocess.run(["bash", second], cwd=cwd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300); time.sleep(2)
        print("review_now", json.dumps(tool("review_now", {"id": fid}))[:200], flush=True)
        print("after review:", json.dumps(pick(wait(fid, before)), indent=1), flush=True)
        print("updates", json.dumps(tool("updates", {"id": fid, "limit": 5}))[:700], flush=True)
        print("unfollow", json.dumps(tool("unfollow", {"id": fid}))[:200], flush=True)
    print(f"[{label} {phase}] server exit", server.close(), flush=True)


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "items": items(*sys.argv[2:])
    elif len(sys.argv) == 4 and sys.argv[1] == "journal": journal(*sys.argv[2:])
    elif len(sys.argv) >= 8 and sys.argv[1] in ("phase1", "phase2"): phase(*sys.argv[1:9])
    else: sys.exit(__doc__)
