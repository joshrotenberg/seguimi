//! One run of a scenario: the scratch layout, the driven session, the steps
//! and the report.

use std::{
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::{
    Result,
    db::Db,
    events,
    scenario::{self, Scenario, Step},
    screen::{self, Screen},
    tmux::Server,
};

const POLL: Duration = Duration::from_millis(500);
const READY_TIMEOUT: Duration = Duration::from_secs(45);
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(clap::Args)]
pub struct Args {
    /// The scenario, such as S01. `seguimi-harness scenarios` lists them.
    scenario: String,
    /// The seguimi binary to test.
    #[arg(long, default_value = "target/debug/seguimi")]
    seguimi: PathBuf,
    /// Model of the driven Claude Code session.
    #[arg(long, default_value = "haiku")]
    model: String,
    /// Model of the Claude reviewer.
    #[arg(long, default_value = "haiku")]
    reviewer_model: String,
    /// How many runs, one after the other.
    #[arg(long, default_value_t = 1)]
    runs: u32,
    /// Seconds to wait for one turn, and again for its review.
    #[arg(long, default_value_t = 300)]
    timeout: u64,
    /// Start. The runs use your Claude account.
    #[arg(long)]
    yes: bool,
}

pub fn main(args: &Args) -> Result<bool> {
    let scenario = scenario::find(&args.scenario).ok_or_else(|| {
        format!(
            "no scenario {}; see seguimi-harness scenarios",
            args.scenario
        )
    })?;
    let turns = scenario.steps.len() as u32 * args.runs;
    let reviews = scenario
        .steps
        .iter()
        .filter(|step| step.wait_review)
        .count() as u32
        * args.runs;
    println!(
        "{}: {} run(s), {turns} turn(s) of Claude Code ({}) and up to {reviews} review(s) by Claude ({}).",
        scenario.name, args.runs, args.model, args.reviewer_model
    );
    if !args.yes {
        println!("They use your Claude account. Add --yes to start.");
        return Ok(false);
    }
    let seguimi = std::path::absolute(&args.seguimi)?;
    if !seguimi.is_file() {
        return Err(format!(
            "no seguimi binary at {}; run cargo build first",
            seguimi.display()
        )
        .into());
    }
    let claude = on_path("claude").ok_or("claude is not on PATH")?;
    let mut passed = 0;
    for number in 1..=args.runs {
        let dir = std::path::absolute("target/harness")?.join(format!(
            "{}-{}-{number}",
            scenario.name,
            now_ms() / 1000
        ));
        let report = run(scenario, args, &seguimi, &claude, &dir);
        let ok = report["passed"] == true;
        passed += u32::from(ok);
        std::fs::write(dir.join("report.json"), format!("{report:#}\n"))?;
        println!(
            "{} run {number}: {} in {} s ({})",
            scenario.name,
            if ok { "pass" } else { "FAIL" },
            report["seconds"],
            dir.display()
        );
        for failure in report["failures"].as_array().into_iter().flatten() {
            println!("  {}", failure.as_str().unwrap_or_default());
        }
    }
    println!("{passed} of {} run(s) passed.", args.runs);
    if passed < args.runs {
        return Err(format!("{} of {} run(s) failed", args.runs - passed, args.runs).into());
    }
    Ok(true)
}

/// One run. Never panics on a failed step: the report says what happened.
fn run(scenario: &Scenario, args: &Args, seguimi: &Path, claude: &Path, dir: &Path) -> Value {
    let started = Instant::now();
    let mut report = json!({
        "scenario": scenario.name,
        "about": scenario.about,
        "model": args.model,
        "reviewer_model": args.reviewer_model,
        "versions": versions(seguimi, claude),
        "steps": [],
        "failures": [],
    });
    let result = (|| -> Result<()> {
        let run = Run::prepare(scenario, args, seguimi, claude, dir)?;
        let outcome = run.drive(scenario, args, &mut report);
        run.finish(&mut report);
        outcome
    })();
    if let Err(error) = result {
        push(&mut report, "failures", json!(error.to_string()));
    }
    report["seconds"] = json!(started.elapsed().as_secs());
    report["passed"] = json!(report["failures"].as_array().is_some_and(Vec::is_empty));
    report
}

struct Run {
    dir: PathBuf,
    ws: PathBuf,
    events: PathBuf,
    db: PathBuf,
    session: String,
    tmux: Server,
}

impl Run {
    fn prepare(
        scenario: &Scenario,
        args: &Args,
        seguimi: &Path,
        claude: &Path,
        dir: &Path,
    ) -> Result<Self> {
        let ws = dir.join("ws");
        for sub in ["bin", "state", "config", "data", "ws"] {
            std::fs::create_dir_all(dir.join(sub))?;
        }
        for (path, content) in scenario.files {
            let path = ws.join(path);
            std::fs::create_dir_all(path.parent().ok_or("fixture path")?)?;
            std::fs::write(path, content)?;
        }
        git(&ws, &["init", "-q", "-b", "main"])?;
        git(&ws, &["add", "-A"])?;
        git(
            &ws,
            &[
                "-c",
                "user.name=harness",
                "-c",
                "user.email=harness@localhost",
                "commit",
                "-qm",
                "seed",
            ],
        )?;

        let bin = dir.join("bin/seguimi");
        std::fs::copy(seguimi, &bin)?;
        let env = scratch_env(dir);
        let out = Command::new(&bin)
            .args(["plugin", "install", "--no-register"])
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()?;
        if !out.status.success() {
            return Err(format!("plugin install: {}", String::from_utf8_lossy(&out.stderr)).into());
        }
        let ws_str = ws.to_str().ok_or("workspace path is not UTF-8")?;
        std::fs::write(
            dir.join("config/config.toml"),
            format!(
                "[follow]\nauto = [{}]\n\n[defaults]\nreviewer = \"claude\"\n\n[reviewer.claude]\nmodel = {}\n",
                json!(ws_str),
                json!(args.reviewer_model)
            ),
        )?;

        let events = dir.join("events.jsonl");
        let harness = std::env::current_exe()?;
        let hook = format!("{} hook --provider claude", quote(&bin));
        let record = format!("{} record {}", quote(&harness), quote(&events));
        let hooks: serde_json::Map<String, Value> =
            ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"]
                .into_iter()
                .map(|event| {
                    (
                        event.to_owned(),
                        json!([{"hooks": [
                            {"type": "command", "command": hook, "timeout": 10},
                            {"type": "command", "command": record, "timeout": 5}
                        ]}]),
                    )
                })
                .collect();
        let settings = json!({
            "hooks": hooks,
            "permissions": {"allow": ["mcp__seguimi", "Bash(seguimi:*)", "Read", "Edit", "Write"]},
        });
        std::fs::write(dir.join("settings.json"), format!("{settings:#}\n"))?;
        let mcp = json!({"mcpServers": {"seguimi": {"command": bin, "args": ["mcp"]}}});
        std::fs::write(dir.join("mcp.json"), format!("{mcp:#}\n"))?;

        let session = uuid::Uuid::new_v4().to_string();
        let mut argv = vec!["env".to_owned(), "-i".to_owned()];
        argv.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
        argv.extend([
            claude.display().to_string(),
            "--session-id".into(),
            session.clone(),
            "--model".into(),
            args.model.clone(),
            "--setting-sources".into(),
            String::new(),
            "--settings".into(),
            dir.join("settings.json").display().to_string(),
            "--strict-mcp-config".into(),
            "--mcp-config".into(),
            dir.join("mcp.json").display().to_string(),
            "--permission-mode".into(),
            "acceptEdits".into(),
        ]);
        let name = format!("sgh{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let tmux = Server::start(&name)?;
        tmux.pipe(&dir.join("pane.log"))?;
        tmux.launch(&ws, &argv)?;
        Ok(Run {
            dir: dir.to_owned(),
            ws,
            events,
            db: dir.join("state/seguimi.db"),
            session,
            tmux,
        })
    }

    fn drive(&self, scenario: &Scenario, args: &Args, report: &mut Value) -> Result<()> {
        let timeout = Duration::from_secs(args.timeout);
        let ready = Instant::now();
        self.wait("the session to start", READY_TIMEOUT, || {
            Ok(events::count(&self.events, "SessionStart") > 0 && self.idle()?.is_some())
        })?;
        report["ready_ms"] = json!(ready.elapsed().as_millis());
        for (index, step) in scenario.steps.iter().enumerate() {
            let record = self.step(step, timeout)?;
            let db = Db::open(&self.db)?;
            let (items, reviews) = (db.items()?, db.reviews()?);
            let mut failures = Vec::new();
            for expect in step.expect {
                if let Err(failure) = scenario::check(expect, &items, &reviews, |path| {
                    std::fs::read_to_string(self.ws.join(path)).unwrap_or_default()
                }) {
                    failures.push(format!("step {}: {failure}", index + 1));
                }
            }
            let mut record = record;
            record["failures"] = json!(failures);
            push(report, "steps", record);
            for failure in failures {
                push(report, "failures", json!(failure));
            }
        }
        Ok(())
    }

    /// Sends one prompt, waits for the turn and, if asked, its review.
    fn step(&self, step: &Step, timeout: Duration) -> Result<Value> {
        let started = Instant::now();
        let since = now_ms();
        match self.idle()? {
            Some(draft) if draft.is_empty() => {}
            Some(draft) => return Err(format!("the composer has a draft: {draft:?}").into()),
            None => return Err(format!("not idle before the prompt: {:?}", self.screen()?).into()),
        }
        let state = self.tmux.state()?;
        if state.in_mode || state.synchronized || self.tmux.writable_clients()? > 0 {
            return Err(
                "the pane is in copy mode, synchronized, or has a client that can type".into(),
            );
        }
        let prompts = events::count(&self.events, "UserPromptSubmit");
        let stops = events::count(&self.events, "Stop");
        self.tmux.paste(step.prompt)?;
        let head: String = step
            .prompt
            .split_whitespace()
            .take(4)
            .collect::<Vec<_>>()
            .join(" ");
        self.wait("the paste to show", Duration::from_secs(5), || {
            Ok(match self.screen()? {
                Screen::Idle { draft } => {
                    draft.contains("[Pasted text") || squash(&draft).contains(&squash(&head))
                }
                _ => false,
            })
        })?;
        self.tmux.key("Enter")?;
        // A timed-out submit is indeterminate: the Enter may have arrived.
        self.wait("the prompt to be submitted", SUBMIT_TIMEOUT, || {
            Ok(events::count(&self.events, "UserPromptSubmit") > prompts)
        })?;
        let submitted = started.elapsed();
        self.wait("the turn to end", timeout, || {
            Ok(events::count(&self.events, "Stop") > stops)
        })?;
        let turn = started.elapsed();
        if step.wait_review {
            self.wait("the review", timeout, || {
                if !self.db.exists() {
                    return Ok(false);
                }
                let (open, all) = Db::open(&self.db)?.requests_since(since)?;
                Ok(all > 0 && open == 0)
            })?;
        }
        Ok(json!({
            "prompt": step.prompt,
            "submit_ms": submitted.as_millis(),
            "turn_ms": turn.as_millis(),
            "review_ms": (started.elapsed() - turn).as_millis(),
        }))
    }

    /// Polls `done` until it holds. Fails at once on a dialog or a dead pane.
    fn wait(
        &self,
        what: &str,
        timeout: Duration,
        mut done: impl FnMut() -> Result<bool>,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if done()? {
                return Ok(());
            }
            if let Screen::Dialog(kind) = self.screen()? {
                return Err(format!("{kind} dialog while waiting for {what}").into());
            }
            if self.tmux.state()?.dead {
                return Err(format!("Claude Code exited while waiting for {what}").into());
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for {what}").into());
            }
            thread::sleep(POLL);
        }
    }

    fn screen(&self) -> Result<Screen> {
        Ok(screen::classify(&self.tmux.capture()?))
    }

    /// The draft when the composer is idle. Idle must hold on the same
    /// screen for two seconds.
    fn idle(&self) -> Result<Option<String>> {
        let first = self.tmux.capture()?;
        let Screen::Idle { draft } = screen::classify(&first) else {
            return Ok(None);
        };
        thread::sleep(Duration::from_secs(2));
        Ok((self.tmux.capture()? == first).then_some(draft))
    }

    /// Quits Claude Code, waits for the workers, and keeps the artifacts.
    fn finish(&self, report: &mut Value) {
        if let Ok(screen) = self.tmux.capture() {
            let plain: String = screen::rows(&screen)
                .into_iter()
                .map(|row| row.text + "\n")
                .collect();
            let _ = std::fs::write(self.dir.join("screen.txt"), plain);
        }
        let quit = match self.screen() {
            Ok(Screen::Idle { draft }) if draft.is_empty() => self
                .tmux
                .paste("/exit")
                .and_then(|()| self.tmux.key("Enter")),
            _ => self.tmux.key("C-c").and_then(|()| self.tmux.key("C-c")),
        };
        let deadline = Instant::now() + EXIT_TIMEOUT;
        while quit.is_ok() && Instant::now() < deadline {
            if self.tmux.state().is_ok_and(|state| state.dead) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        report["exit"] = json!(format!("{:?}", self.tmux.state().ok()));
        self.tmux.stop();
        // A review that is still running finishes on its own; wait a little.
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match Db::open(&self.db).and_then(|db| db.pending()) {
                Ok(0) | Err(_) => break,
                Ok(_) => thread::sleep(POLL),
            }
        }
        if let Ok(db) = Db::open(&self.db) {
            report["items"] = json!(db.items().unwrap_or_default());
            report["reviews"] = json!(db.reviews().unwrap_or_default());
            report["follower"] = json!(db.follower_state().ok().flatten());
        }
        report["session"] = json!(self.session);
        report["events"] = json!(
            events::read(&self.events)
                .iter()
                .map(|event| event["hook_event_name"].clone())
                .collect::<Vec<_>>()
        );
    }
}

/// The environment of the driven session and of the database setup.
fn scratch_env(dir: &Path) -> Vec<(String, String)> {
    let get = |name: &str| std::env::var(name).unwrap_or_default();
    let claude_dir = on_path("claude")
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .map(|path| format!("{}:", path.display()))
        .unwrap_or_default();
    vec![
        ("HOME".into(), get("HOME")),
        ("USER".into(), get("USER")),
        ("LOGNAME".into(), get("USER")),
        ("SHELL".into(), "/bin/sh".into()),
        ("LANG".into(), "en_US.UTF-8".into()),
        ("TERM".into(), "xterm-256color".into()),
        ("TMPDIR".into(), std::env::temp_dir().display().to_string()),
        (
            "PATH".into(),
            format!(
                "{}:{claude_dir}/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                dir.join("bin").display()
            ),
        ),
        (
            "SEGUIMI_STATE_DIR".into(),
            dir.join("state").display().to_string(),
        ),
        (
            "SEGUIMI_CONFIG_DIR".into(),
            dir.join("config").display().to_string(),
        ),
        // plugin install writes its package here, not into the real one.
        (
            "XDG_DATA_HOME".into(),
            dir.join("data").display().to_string(),
        ),
        ("DISABLE_AUTOUPDATER".into(), "1".into()),
        ("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into()),
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()),
        ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".into(), "1".into()),
    ]
}

fn versions(seguimi: &Path, claude: &Path) -> Value {
    let version = |program: &Path, arg: &str| {
        Command::new(program)
            .arg(arg)
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default()
    };
    json!({
        "seguimi": version(seguimi, "--version"),
        "claude": version(claude, "--version"),
        "tmux": version(Path::new("tmux"), "-V"),
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git").current_dir(dir).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

/// Shell single quotes, for hook commands.
fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn push(report: &mut Value, key: &str, value: Value) {
    if let Some(list) = report[key].as_array_mut() {
        list.push(value);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths_for_the_shell() {
        assert_eq!(quote(Path::new("/a b/it's")), r"'/a b/it'\''s'");
    }

    #[test]
    fn the_scratch_environment_points_seguimi_at_the_run() {
        let env = scratch_env(Path::new("/r"));
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("SEGUIMI_STATE_DIR"), Some("/r/state"));
        assert_eq!(get("XDG_DATA_HOME"), Some("/r/data"));
        assert!(get("PATH").unwrap().starts_with("/r/bin:"));
        assert!(env.iter().all(|(k, _)| k != "CLAUDECODE" && k != "TMUX"));
    }
}
