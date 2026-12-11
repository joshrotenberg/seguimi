//! The Codex reviewer launch. The options are the fixed policy of the
//! previous build, moved unchanged.

use std::{
    future::Future,
    io::Read,
    path::{Path, PathBuf},
};

use codex_wrapper::{Codex, CodexBuilder, CodexCommand, ExecCommand, ExecResumeCommand, exec};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    OUTPUT_LIMIT, Plan, REVIEW_EXEC, Reply, ReviewCommand, STOP_GRACE, Turn, command_failure,
    denied_calls,
    policy::{Environment, codex_permissions, sign_in_variables},
};
use crate::{Result, session::Provider};

pub(super) async fn review(
    state_dir: &Path,
    plan: &Plan,
    cwd: &Path,
    program: &ReviewCommand,
    env: &Environment,
    turn: Turn<'_>,
    stop: impl Future<Output = ()> + Send,
) -> Result<Reply> {
    let (permissions, default_permissions) = codex_permissions(cwd, state_dir, None)?;
    let (home, relinked) = scratch_home(state_dir, &user_home(env)?)?;
    let mut env = env.clone();
    env.insert(
        "CODEX_HOME".into(),
        home.to_str()
            .ok_or("Codex requires a UTF-8 state directory.")?
            .to_owned(),
    );
    let env = &env;
    let temporary = tempfile::Builder::new()
        .prefix("seguimi-review-")
        .tempdir()?;
    let schema_path = temporary.path().join("schema.json");
    let output_path = temporary.path().join("reply.json");
    std::fs::write(&schema_path, turn.schema)?;
    let schema = schema_path
        .to_str()
        .ok_or("Codex requires a UTF-8 schema path.")?;
    let output = output_path
        .to_str()
        .ok_or("Codex requires a UTF-8 reply path.")?;
    let config = codex_client(cwd, &program.binary, env);
    let config = match &program.registration {
        Some(registration) => config.arg(REVIEW_EXEC).arg(registration),
        None => config,
    };
    let config = config
        .disable("plugins")
        .disable("apps")
        .disable("hooks")
        .disable("multi_agent")
        .disable("image_generation")
        .disable("browser_use")
        .disable("browser_use_external")
        .disable("computer_use")
        .disable("in_app_browser")
        .disable("goals")
        .config(r#"web_search="disabled""#)
        .config("agents.enabled=false")
        .config("project_doc_max_bytes=0")
        .config("skills.include_instructions=false")
        .config(format!(
            "shell_environment_policy.exclude={}",
            json!(sign_in_variables(Provider::Codex))
        ))
        .config(r#"approval_policy="never""#)
        .config(permissions)
        .config(default_permissions);
    let config = if let Some(effort) = plan.effort {
        config.config(format!("model_reasoning_effort={}", effort.name()))
    } else {
        config
    };

    let args = if let Some(id) = turn.resume {
        let mut command = ExecResumeCommand::from_stdin(turn.prompt)
            .session_id(id)
            .ignore_user_config()
            .ignore_rules()
            .skip_git_repo_check()
            .json()
            .output_last_message(output)
            .output_schema(schema);
        if let Some(model) = &plan.model {
            command = command.model(model);
        }
        command.args()
    } else {
        let mut command = ExecCommand::from_stdin(turn.prompt)
            .ignore_user_config()
            .ignore_rules()
            .skip_git_repo_check()
            .json()
            .output_last_message(output)
            .output_schema(schema);
        if let Some(model) = &plan.model {
            command = command.model(model);
        }
        command.args()
    };
    let timeout = turn.deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Ok(Reply {
            timed_out: true,
            error: Some("Codex review deadline elapsed before launch.".into()),
            ..Reply::default()
        });
    }
    let client = config.timeout(timeout).output_limit(OUTPUT_LIMIT).build()?;
    let output =
        exec::run_codex_with_stdin_prompt_cancellable(&client, args, turn.prompt, stop).await;

    let mut reply = Reply::default();
    reply.warnings.extend(relinked);
    let stdout = match output {
        Ok(output) => output.stdout,
        Err(error) => {
            reply.timed_out = codex_timed_out(&error);
            if let codex_wrapper::Error::CleanupFailed { cleanup, .. } = &error {
                reply.warnings.push(format!(
                    "Stopping Codex failed, so it may still be running: {cleanup}"
                ));
            }
            if let codex_wrapper::Error::CommandFailed {
                exit_code,
                stdout,
                stderr,
                ..
            } = error
            {
                reply.error = Some(command_failure("codex", exit_code, &stdout, &stderr));
                stdout
            } else {
                reply.error = Some(error.to_string());
                return Ok(reply);
            }
        }
    };
    let mut completed = false;
    let mut diagnostic = None;
    let mut declined = Vec::new();
    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match event["type"].as_str() {
            Some("thread.started") => {
                if let Some(id) = event["thread_id"].as_str() {
                    if reply
                        .session_id
                        .as_deref()
                        .is_some_and(|previous| previous != id)
                    {
                        return Err("Codex reported conflicting reviewer session IDs.".into());
                    }
                    reply.session_id = Some(id.to_owned());
                }
                reply.model = event["model"].as_str().map(str::to_owned);
            }
            Some("turn.completed") => completed = true,
            Some("item.completed") if event["item"]["status"] == "declined" => {
                let kind = event["item"]["type"].as_str().unwrap_or("call");
                declined.push(kind.to_owned());
            }
            Some("turn.failed") => {
                reply.error = Some(
                    event["error"]["message"]
                        .as_str()
                        .unwrap_or("Codex review failed.")
                        .to_owned(),
                );
            }
            Some("error") => diagnostic = event["message"].as_str().map(str::to_owned),
            _ => {}
        }
    }
    reply.warnings.extend(denied_calls(&declined));
    if reply.error.is_some() {
        return Ok(reply);
    }
    if !completed || reply.session_id.is_none() {
        return Err(diagnostic
            .unwrap_or_else(|| {
                "Codex did not report a completed review and native session ID.".into()
            })
            .into());
    }
    reply.text = read_reply(&output_path)?;
    Ok(reply)
}

/// The user's Codex home: `CODEX_HOME`, else `~/.codex`.
fn user_home(env: &Environment) -> Result<PathBuf> {
    if let Some(home) = env.get("CODEX_HOME").filter(|home| !home.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or("Codex reviewer requires an absolute home directory.")?;
    Ok(home.join(".codex"))
}

/// The reviewer's own Codex home, `codex-home` in the state directory. It holds
/// a link to the user's `auth.json` and nothing else of theirs, so the user's
/// `AGENTS.md`, config and rules do not reach a review, and reviewer
/// conversations stay out of the user's Codex history. Codex writes its
/// sessions, logs and caches there.
///
/// The second value is a warning when the link had been replaced by a file
/// and was made again.
pub(super) fn scratch_home(
    state_dir: &Path,
    user_home: &Path,
) -> Result<(PathBuf, Option<String>)> {
    let home = state_dir.join("codex-home");
    std::fs::create_dir_all(&home)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
    }
    let link = home.join("auth.json");
    let target = user_home.join("auth.json");
    let mut warning = None;
    match std::fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(&link)? == target {
                return Ok((home, None));
            }
            std::fs::remove_file(&link)?;
        }
        Ok(_) => {
            // Codex replaced the link with a file of its own. The user's file
            // is the one to keep using.
            std::fs::remove_file(&link)?;
            warning = Some(format!(
                "The reviewer's Codex home had its own auth.json. It links to {} again.",
                target.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link)?;
    #[cfg(not(unix))]
    return Err("The Codex reviewer needs a Unix system.".into());
    Ok((home, warning))
}

fn codex_client(cwd: &Path, binary: &Path, env: &Environment) -> CodexBuilder {
    Codex::builder()
        .binary(binary)
        .working_dir(cwd)
        .clear_env()
        .envs(env)
        .process_group(true)
        .die_with_parent(true)
        .termination_signal(codex_wrapper::TerminationSignal::Interrupt)
        .termination_grace(STOP_GRACE)
}

fn codex_timed_out(error: &codex_wrapper::Error) -> bool {
    match error {
        codex_wrapper::Error::Timeout { .. } => true,
        codex_wrapper::Error::CleanupFailed { reason, .. } => codex_timed_out(reason),
        _ => false,
    }
}

fn read_reply(path: &Path) -> Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("Codex final reply was not a regular file.".into());
    }
    let mut text = String::new();
    file.take(OUTPUT_LIMIT as u64 + 1)
        .read_to_string(&mut text)?;
    if text.len() > OUTPUT_LIMIT {
        return Err("Codex final reply exceeded the output limit.".into());
    }
    Ok(text)
}

#[cfg(all(test, unix))]
mod tests {
    use super::scratch_home;

    #[test]
    fn the_scratch_home_links_only_the_login() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user-codex");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("AGENTS.md"), "global rules").unwrap();
        let state = dir.path().join("state");

        let (home, warning) = scratch_home(&state, &user).unwrap();
        assert_eq!(home, state.join("codex-home"));
        assert!(warning.is_none());
        assert_eq!(
            std::fs::read_link(home.join("auth.json")).unwrap(),
            user.join("auth.json")
        );
        let names: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["auth.json"]);
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&home).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // Again: nothing changes.
        assert!(scratch_home(&state, &user).unwrap().1.is_none());

        // A file in place of the link is replaced, with a warning.
        std::fs::remove_file(home.join("auth.json")).unwrap();
        std::fs::write(home.join("auth.json"), "{}").unwrap();
        let (_, warning) = scratch_home(&state, &user).unwrap();
        assert!(warning.unwrap().contains("links to"));
        assert!(
            std::fs::symlink_metadata(home.join("auth.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // Another user home moves the link.
        let other = dir.path().join("other-codex");
        assert!(scratch_home(&state, &other).unwrap().1.is_none());
        assert_eq!(
            std::fs::read_link(home.join("auth.json")).unwrap(),
            other.join("auth.json")
        );
    }
}
