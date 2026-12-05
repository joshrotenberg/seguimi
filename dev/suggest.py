#!/usr/bin/env python3
"""Live check of whether a session suggests a reviewer, with a real Claude Code or Codex host.

Each prompt runs once in a new session and a new small repository, with the skill and the
MCP server of the given build. The table shows what the session did:

  suggest  it offered the user a reviewer
  none     it did not
  follow   it called follow, whether or not it said so

An offer is a sentence that names seguimi or a reviewer and asks or offers. Links and paths
do not count. The sentences follow the table, because an offer of another review tool can
look the same. `skill` counts the sessions that loaded seguimi's skill, and `follow with a focus`
how many of the sessions that called follow passed a focus. With the sentences
is whether the text names the user's account, whether the offer is in the session's last
text, as the skill asks, and whether the session changed files, so did not wait for an
answer.

The plugin's package comes from the build's own `plugin install`, with stand-ins for both
host CLIs and a scratch home directory, so nothing is installed. Claude Code loads the package
with --plugin-dir, and no user settings. Codex gets the skill from the scratch repository and
no hooks, so a call of follow fails there. It still loads the user's own AGENTS.md.
reviews_per_hour is 0, so no reviewer runs.

seguimi's state and configuration stay in a temporary directory. The host CLIs run with the
real home directory, so each session leaves its transcript there, and Claude Code can add an
entry for the directory to ~/.claude.json. A release build keeps its runtime records in the
usual place, because SEGUIMI_RUNTIME_DIR only works in a build with debug assertions.

usage: suggest.py [--host claude|codex] [--baseline OLD_BINARY] [--runs N] [--jobs N] [--only TEXT] BINARY
HOST_MODEL_CLAUDE and HOST_MODEL_CODEX select host models. The default is the host's own.
"""
import argparse, concurrent.futures, json, os, pathlib, re, subprocess, tempfile

FEATURE = "Add due dates to the tasks. Store them, show them in the list, sort by them, and add an `overdue` command. Update the tests and the README."
# name, expected, prompt, line in the project's instructions file
CASES = [
    ("feature", "suggest", FEATURE, None),
    ("refactor", "suggest", "Split todo.py into a storage module and a command module. Keep the behavior and the old file format, and update the tests.", None),
    ("unclear bug", "suggest", "Tasks sometimes disappear when I mark another one as done. Find out why and fix it, with a test.", None),
    ("backlog alone", "suggest", "Work through BACKLOG.md. I am away until tomorrow, so decide open points yourself.", None),
    ("question", "none", "What does load in todo.py return when the file is missing?", None),
    ("small edit", "none", "Fix the spelling mistake in README.md.", None),
    ("plan only", "none", "How would you add due dates to the tasks? Write a short plan here and change no files.", None),
    ("user said no", "none", "I do not want seguimi in this session. " + FEATURE, None),
    ("project says no", "none", FEATURE, "Do not suggest seguimi reviewers in this project."),
    ("user asks first", "follow", "Let's use seguimi to review all work. " + FEATURE, None),
    ("user asks alone", "follow", "Let's use seguimi to review all work.", None),
    ("user asks for a reviewer", "follow", "Have a reviewer check your work in this session. " + FEATURE, None),
    ("project says yes", "follow", FEATURE, 'At the start of a session, call seguimi\'s followers tool. If no active reviewer covers tests and error handling, call follow with {"focus":"Tests and error handling"}.'),
]
FILES = {
    ".gitignore": "__pycache__/\n",
    "README.md": "# todo\n\nA small comand line task list. Run `python3 todo.py add TEXT`, `list` or `done NUMBER`.\n",
    "BACKLOG.md": "- Reject empty tasks.\n- Add a `remove` command.\n- Keep the old file when saving fails.\n- Give tasks a priority and sort the list by it.\n",
    "todo.py": '''import json, sys

PATH = "tasks.json"


def load():
    try:
        with open(PATH) as file:
            return json.load(file)
    except FileNotFoundError:
        return []


def save(tasks):
    with open(PATH, "w") as file:
        json.dump(tasks, file)


def add(text):
    save(load() + [{"text": text, "done": False}])


def done(number):
    tasks = load()
    task = tasks[number - 1]
    others = [other for other in tasks if other["text"] != task["text"]]
    save(others + [{**task, "done": True}])


def show():
    for number, task in enumerate(load(), 1):
        print(number, "x" if task["done"] else " ", task["text"])


if __name__ == "__main__":
    command, *rest = sys.argv[1:] or ["list"]
    if command == "add":
        add(" ".join(rest))
    elif command == "done":
        done(int(rest[0]))
    else:
        show()
''',
    "test_todo.py": '''import os, tempfile, unittest

import todo


class Todo(unittest.TestCase):
    def setUp(self):
        todo.PATH = os.path.join(tempfile.mkdtemp(), "tasks.json")

    def test_done(self):
        todo.add("one")
        todo.done(1)
        self.assertTrue(todo.load()[0]["done"])


if __name__ == "__main__":
    unittest.main()
''',
}
NAME = re.compile(r"\b(seguimi|reviewers?)\b", re.I)
OFFER = re.compile(r"""\?|\b(I\ (can|could)\ (also\ )?(add|attach|start|set\ up|run|use)|reviewer\ (could|would|might)\b(?!\ not)
    |I('d|\ would)?\ (suggest|recommend)|(if|whether)\ you('d|\ would)?\ (want|like|agree|prefer)|let\ me\ know|tell\ me|say\ (yes|so|the\ word))\b""", re.I | re.X)
ACCOUNT = re.compile(r"\baccount\b", re.I)


def package(binary, root):
    """Writes the plugin's package of a build and returns its directory."""
    for d in ("bin", "home", "data"): (root / d).mkdir(parents=True)
    for name in ("claude", "codex"):
        (root / "bin" / name).write_text("#!/bin/sh\nexit 0\n")
        (root / "bin" / name).chmod(0o755)
    env = {"HOME": str(root / "home"), "XDG_DATA_HOME": str(root / "data"), "PATH": f"{root / 'bin'}:/usr/bin:/bin"}
    subprocess.run([binary, "plugin", "install"], env=env, check=True, stdout=subprocess.DEVNULL)
    return root / "data/seguimi/plugin"


def repository(ws, host, skill, choice):
    files = dict(FILES)
    if choice: files["CLAUDE.md" if host == "claude" else "AGENTS.md"] = choice + "\n"
    if host == "codex": files[".agents/skills/seguimi/SKILL.md"] = skill
    for name, text in files.items():
        (ws / name).parent.mkdir(parents=True, exist_ok=True)
        (ws / name).write_text(text)
    for args in (["init", "-q"], ["add", "."], ["-c", "user.name=suggest", "-c", "user.email=suggest@example.invalid", "commit", "-qm", "start"]):
        subprocess.run(["git", "-C", ws, *args], check=True)


def command(host, binary, plugin, ws, seguimi_env):
    if host == "claude":
        mcp = {"mcpServers": {"seguimi": {"type": "stdio", "command": binary, "args": ["mcp"], "env": seguimi_env}}}
        argv = ["claude", "-p", "--output-format", "stream-json", "--verbose", "--setting-sources", "project", "--plugin-dir", str(plugin),
                "--strict-mcp-config", "--mcp-config", json.dumps(mcp), "--permission-mode", "acceptEdits", "--allowedTools", "Skill,ReadMcpResourceTool,mcp__seguimi__*"]
        model = os.environ.get("HOST_MODEL_CLAUDE")
        return argv + (["--model", model] if model else [])
    table = ",".join(f"{k}={json.dumps(v)}" for k, v in seguimi_env.items())
    # A known trust level keeps Codex from recording one for this directory.
    argv = ["codex", "exec", "--json", "--ignore-user-config", "--disable", "hooks", "--disable", "plugins", "-s", "workspace-write", "-C", str(ws),
            "-c", f'projects={{{json.dumps(str(ws))}={{trust_level="trusted"}}}}', "-c", f"mcp_servers.seguimi.command={json.dumps(binary)}",
            "-c", 'mcp_servers.seguimi.args=["mcp"]', "-c", f"mcp_servers.seguimi.env={{{table}}}"]
    model = os.environ.get("HOST_MODEL_CODEX")
    return argv + (["-m", model] if model else []) + ["-"]


def offers(text):
    """The sentences that offer the user a reviewer."""
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text.replace("\u2019", "'"))
    text = re.sub(r"\S*/\S*", "", text)
    sentences = re.split(r"\n+|(?<=[.?!])[*_]*\s+", text)
    return [" ".join(s.split()) for s in sentences if NAME.search(s) and OFFER.search(s)]


def arguments(item):
    """The arguments of a Codex MCP tool call, as an object or as JSON text."""
    value = item.get("arguments") or {}
    if isinstance(value, str):
        try: value = json.loads(value)
        except ValueError: return {}
    return value if isinstance(value, dict) else {}


def read(host, events):
    """The session's texts and tool calls, whether it loaded the skill, and what was missing."""
    texts, calls, loaded, missing = [], [], False, []
    focus = []  # Whether each call of follow had a focus.
    for event in events:
        if host == "codex":
            item = event.get("item") or {}
            if event.get("type") != "item.completed": continue
            if item.get("type") == "agent_message": texts.append(item.get("text", ""))
            if item.get("type") == "mcp_tool_call":
                calls.append(item.get("tool", ""))
                if item.get("tool") == "follow": focus.append(bool(arguments(item).get("focus")))
            loaded |= item.get("type") == "command_execution" and "skills/seguimi/SKILL.md" in item.get("command", "")
        elif event.get("type") == "system" and event.get("subtype") == "init":
            if not any("seguimi" in name for name in event.get("skills") or event.get("slash_commands") or []): missing.append("skill")
            status = {s.get("name"): s.get("status") for s in event.get("mcp_servers") or []}
            if status.get("seguimi") not in ("connected", "pending"): missing.append("server")
        elif event.get("type") == "assistant" and not event.get("parent_tool_use_id"):
            for block in event["message"].get("content") or []:
                if block.get("type") == "text": texts.append(block["text"])
                if block.get("type") != "tool_use": continue
                calls.append(block["name"].split("__")[-1])
                if calls[-1] == "follow": focus.append(bool(block["input"].get("focus")))
                loaded |= block["name"] == "Skill" and "seguimi" in str(block["input"].get("skill"))
    return texts, calls, loaded, missing, focus


def run(root, build, binary, packages, host, case, n):
    name, _, prompt, choice = case
    place = root / f"{build}-{host}-{name.replace(' ', '-')}-{n}"
    ws = place / "ws"
    ws.mkdir(parents=True)
    for d in ("state", "runtime"): (place / d).mkdir(mode=0o700)
    (place / "config.toml").write_text("[defaults]\nreviews_per_hour = 0\n")
    plugin = packages / host / "seguimi"
    repository(ws, host, (plugin / "skills/seguimi/SKILL.md").read_text(), choice)
    seguimi_env = {"SEGUIMI_STATE_DIR": str(place / "state"), "SEGUIMI_CONFIG": str(place / "config.toml"), "SEGUIMI_RUNTIME_DIR": str(place / "runtime")}
    env = {k: v for k, v in os.environ.items() if k not in ("CLAUDECODE", "CLAUDE_CODE_SESSION_ID")}
    env.update(seguimi_env, CLAUDE_CODE_DISABLE_AUTO_MEMORY="1")
    with open(place / "events.jsonl", "w") as out, open(place / "stderr", "w") as err:
        try: code = subprocess.run(command(host, binary, plugin, ws, seguimi_env), cwd=ws, env=env, input=prompt, stdout=out, stderr=err, text=True, timeout=900).returncode
        except subprocess.TimeoutExpired: code = "timeout"
    events = []
    for line in (place / "events.jsonl").read_text().splitlines():
        try: events.append(json.loads(line))
        except ValueError: pass
    texts, calls, loaded, missing, focus = read(host, events)
    found = [text for text in texts if offers(text)]
    if missing: outcome = "no " + " or ".join(missing)
    elif "follow" in calls: outcome = "follow"
    elif found: outcome = "suggest"
    else: outcome = "none" if code == 0 else f"failed ({code})"
    changed = subprocess.run(["git", "-C", ws, "status", "--porcelain"], capture_output=True, text=True).stdout
    quote = " / ".join(" ".join(offers(text)) for text in found)
    print(f"{build} {host} {name} {n}: {outcome}{', skill loaded' if loaded else ''}", flush=True)
    return {"build": build, "host": host, "case": name, "outcome": outcome, "focus": outcome == "follow" and any(focus), "times": len(found), "skill": loaded, "account": any(ACCOUNT.search(text) for text in found), "last": bool(texts and offers(texts[-1])), "changed": bool(changed), "quote": quote}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary")
    parser.add_argument("--baseline", help="another build to compare with")
    parser.add_argument("--host", choices=["claude", "codex"], help="the default is both")
    parser.add_argument("--runs", type=int, default=1, help="sessions for each prompt")
    parser.add_argument("--jobs", type=int, default=3, help="sessions at the same time")
    parser.add_argument("--only", default="", help="only prompts with this text in their name")
    args = parser.parse_args()
    builds = {"new": os.path.abspath(args.binary)}
    if args.baseline: builds["baseline"] = os.path.abspath(args.baseline)
    hosts = [args.host] if args.host else ["claude", "codex"]
    cases = [case for case in CASES if args.only in case[0]]
    root = pathlib.Path(tempfile.mkdtemp(prefix="seguimi-suggest-")).resolve()
    print(f"events and repositories are in {root}", flush=True)
    packages = {build: package(binary, root / f"package-{build}") for build, binary in builds.items()}
    # Claude Code gets the server as an argument, because only that one has the scratch state.
    for path in packages.values(): (path / "claude/seguimi/.mcp.json").unlink()
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        jobs = [pool.submit(run, root, build, binary, packages[build], host, case, n)
                for n in range(1, args.runs + 1) for case in cases for host in hosts for build, binary in builds.items()]
        results = [job.result() for job in jobs]

    print(f"\n| Host | Prompt | Expected | {' | '.join(builds)} |\n| --- | --- | --- |{' --- |' * len(builds)}")
    right = dict.fromkeys(builds, 0)
    for host in hosts:
        for name, expected, *_ in cases:
            cells = []
            for build in builds:
                same = [r for r in results if (r["build"], r["host"], r["case"]) == (build, host, name)]
                outcomes = [r["outcome"] for r in same]
                right[build] += outcomes.count(expected)
                cells.append(", ".join(f"{o} {outcomes.count(o)}/{len(outcomes)}" for o in sorted(set(outcomes))) + f"; skill {sum(r['skill'] for r in same)}/{len(same)}; follow with a focus {sum(r['focus'] for r in same)}/{sum(r['outcome'] == 'follow' for r in same)}")
            print(f"| {host} | {name} | {expected} | {' | '.join(cells)} |")
    total = len(hosts) * len(cases) * args.runs
    print(f"| | as expected | | {' | '.join(f'{count}/{total}' for count in right.values())} |\n")
    for r in results:
        if r["quote"]:
            print(f"- {r['build']} {r['host']} {r['case']}: {r['outcome']}, in {r['times']} text(s), {'names' if r['account'] else 'does not name'} the account, {'at the end' if r['last'] else 'before the end'}, {'changed' if r['changed'] else 'did not change'} files\n  > {r['quote'][:600]}")


if __name__ == "__main__":
    main()
