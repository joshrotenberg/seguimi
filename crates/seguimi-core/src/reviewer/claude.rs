//! The Claude reviewer launch of the previous build, moved here unchanged.
//! It is not compiled until the Claude reviewer is wired in.

async fn claude(
    plan: &ReviewerPlan,
    cwd: &Path,
    program: &ReviewCommand,
    env: &Environment,
    turn: Turn<'_>,
    settings: &str,
    stop: impl Future<Output = ()> + Send,
) -> Result<Reply> {
    let mut command = QueryCommand::new(turn.prompt)
        .prompt_via_stdin(true)
        .output_format(OutputFormat::Json)
        .json_schema(turn.schema)
        .extra_args([
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--setting-sources",
            "",
            "--settings",
            settings,
            "--permission-mode",
            "dontAsk",
            "--disable-slash-commands",
            "--no-chrome",
            "--tools",
            "Read,Glob,Grep,Bash",
            "--allowedTools",
            "Bash",
            "Read",
        ]);
    if let Some(model) = &plan.model {
        command = command.model(model);
    }
    if let Some(effort) = plan.effort {
        command = command.effort(match effort {
            Effort::Low => claude_wrapper::Effort::Low,
            Effort::Medium => claude_wrapper::Effort::Medium,
            Effort::High => claude_wrapper::Effort::High,
        });
    }
    if let Some(id) = turn.resume {
        command = command.resume(id);
    }
    let client = claude_client(cwd, &program.binary, env);
    let client = match &program.registration {
        Some(registration) => client.arg(REVIEW_EXEC).arg(registration),
        None => client,
    };
    let client = client
        .output_limit(OUTPUT_LIMIT)
        .timeout(turn.deadline.saturating_duration_since(Instant::now()))
        .build()?;
    let output = match command.execute_cancellable(&client, stop).await {
        Ok(output) => output,
        Err(error) => {
            let (text, stdout) = match &error {
                claude_wrapper::Error::CommandFailed {
                    exit_code,
                    stdout,
                    stderr,
                    ..
                } => (
                    command_failure("claude", *exit_code, stdout, stderr),
                    stdout.as_str(),
                ),
                // The wrapper's own text starts with the command line.
                claude_wrapper::Error::Auth {
                    kind,
                    exit_code,
                    message,
                    ..
                } => {
                    let mut text = command_failure("claude", *exit_code, "", message);
                    // With text on stderr it leaves out stdout, which can hold
                    // this reason.
                    if *kind == claude_wrapper::auth::AuthErrorKind::NotAuthenticated
                        && serde_json::from_str::<Value>(message).is_err()
                    {
                        text = format!("Claude is not logged in. {text}");
                    }
                    (text, message.as_str())
                }
                _ => (error.to_string(), ""),
            };
            return Ok(Reply {
                timed_out: matches!(error, claude_wrapper::Error::Timeout { .. }),
                error: Some(text),
                warnings: serde_json::from_str(stdout)
                    .ok()
                    .and_then(|result| claude_denials(&result).1)
                    .into_iter()
                    .collect(),
                ..Reply::default()
            });
        }
    };
    let mut reply = Reply::default();
    let value: Value = match serde_json::from_str(&output.stdout) {
        Ok(value) => value,
        Err(error) => {
            reply.error = Some(format!("Invalid Claude result JSON: {error}"));
            return Ok(reply);
        }
    };
    let (denied, warning) = claude_denials(&value);
    reply.denied = denied;
    reply.warnings.extend(warning);
    for record in claude_records(&value) {
        match (record["type"].as_str(), record["subtype"].as_str()) {
            (Some("system"), Some("init")) if record["parent_tool_use_id"].is_null() => {
                reply.model = record["model"].as_str().map(str::to_owned);
                reply.version = record["claude_code_version"].as_str().map(str::to_owned);
            }
            (Some("result"), _) => {
                reply.session_id = record["session_id"].as_str().map(str::to_owned);
                let usage = &record["usage"];
                reply.input_tokens = usage["iterations"]
                    .as_array()
                    .and_then(|iterations| iterations.last())
                    .and_then(|last| {
                        last["input_tokens"]
                            .as_u64()?
                            .checked_add(last["cache_read_input_tokens"].as_u64()?)?
                            .checked_add(last["cache_creation_input_tokens"].as_u64()?)
                    });
                reply.output_tokens = usage["output_tokens"].as_u64();
                if let Some(models) = record["modelUsage"]
                    .as_object()
                    .filter(|models| models.len() == 1)
                {
                    reply.model = models.keys().next().cloned();
                    reply.model_from_usage = true;
                }
                if record["is_error"] == true {
                    reply.error = Some(
                        record["result"]
                            .as_str()
                            .or_else(|| record["errors"][0].as_str())
                            .unwrap_or("Claude review failed.")
                            .to_owned(),
                    );
                } else {
                    let structured = &record["structured_output"];
                    reply.structured = structured.is_object().then(|| structured.clone());
                    reply.text = structured
                        .as_str()
                        .or_else(|| record["result"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                }
            }
            _ => {}
        }
    }
    if reply.error.is_none() && reply.session_id.is_none() {
        reply.error =
            Some("Claude did not report a completed review and native session ID.".into());
    }
    Ok(reply)
}

fn claude_records(output: &Value) -> &[Value] {
    output
        .as_array()
        .map_or(std::slice::from_ref(output), Vec::as_slice)
}

fn claude_denials(output: &Value) -> (Vec<PathBuf>, Option<String>) {
    let mut paths = Vec::new();
    let calls: Vec<_> = claude_records(output)
        .iter()
        .filter_map(|record| record["permission_denials"].as_array())
        .flatten()
        .map(|call| {
            let tool = call["tool_name"].as_str().unwrap_or("call");
            let input = &call["tool_input"];
            match input["file_path"].as_str().or(input["path"].as_str()) {
                Some(path) => {
                    paths.push(path.into());
                    format!("{tool} {path}")
                }
                None => tool.to_owned(),
            }
        })
        .collect();
    (paths, denied_calls(&calls))
}

/// One review warning for the tool calls that the reviewer's CLI denied.

fn claude_client(cwd: &Path, binary: &Path, env: &Environment) -> claude_wrapper::ClaudeBuilder {
    Claude::builder()
        .binary(binary)
        .working_dir(cwd)
        .clear_env()
        .envs(env)
        .process_group(true)
        .die_with_parent(true)
        .termination_signal(claude_wrapper::TerminationSignal::Interrupt)
        .kill_grace(STOP_GRACE)
}


fn claude_settings(
    cwd: &Path,
    started_in: &Path,
    state_dir: &Path,
    config_path: Option<&Path>,
    env: &Environment,
) -> Result<(String, Vec<String>)> {
    #[cfg(unix)]
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid: u32 = return Err("The Claude reviewer sandbox requires Unix.".into());

    let PrivatePaths { claude_home, paths } = private_paths(
        "Claude",
        cwd,
        state_dir,
        config_path,
        env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
    )?;
    let mut read = Vec::new();
    let mut fixed_deny = Vec::new();
    for (path, directory) in paths {
        for path in literal_and_canonical(&path) {
            let path = claude_path_pattern(&path)?;
            if !read.contains(&path) {
                fixed_deny.push(if directory {
                    let separator = if path == "//" { "" } else { "/" };
                    format!("Read({path}{separator}**)")
                } else {
                    format!("Read({path})")
                });
                read.push(path);
            }
        }
    }
    // Only the form with two slashes covers files outside the working directory.
    // Searches and the sandbox on Linux may need the other one.
    for pattern in PRIVATE_PATTERNS {
        for pattern in [pattern.to_owned(), format!("//{pattern}")] {
            fixed_deny.push(format!("Read({pattern})"));
            read.push(pattern);
        }
    }
    fixed_deny.extend(
        [
            "Bash(security:*)",
            "Bash(gh auth:*)",
            "Bash(git credential:*)",
        ]
        .map(str::to_owned),
    );
    let ImportedRules {
        rules: mut deny,
        warnings,
    } = ImportedRules::read(cwd, started_in, &claude_home)?;
    deny.extend(fixed_deny);

    let mut write = vec!["//**".to_owned()];
    for directory in literal_and_canonical(cwd) {
        let path = claude_path_pattern(&directory)?;
        if path != "//" {
            write.push(format!("{path}/**"));
        }
    }
    write.extend([
        format!("//tmp/claude-{uid}/-*"),
        format!("//private/tmp/claude-{uid}/-*"),
    ]);

    let hidden: Vec<_> = sign_in_variables(Provider::Claude)
        .into_iter()
        .map(|name| json!({"name": name, "mode": "deny"}))
        .collect();
    let settings = json!({
        "permissions": {"deny": deny},
        "disableAllHooks": true,
        "crossSessionInbound": "refuse",
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "autoAllowBashIfSandboxed": true,
            "credentials": {"envVars": hidden},
            "filesystem": {"denyRead": read, "denyWrite": write},
            "network": {"allowedDomains": [], "allowUnixSockets": [], "allowLocalBinding": false}
        }
    })
    .to_string();
    if settings.len() >= 128 * 1024 {
        return Err("Claude reviewer settings exceed the launch argument limit.".into());
    }
    Ok((settings, warnings))
}


pub fn claude_path_pattern(path: &Path) -> Result<String> {
    let error = |reason: &str| path_error("Claude", path, reason);
    let absolute = path
        .to_str()
        .ok_or_else(|| error("Path must be valid UTF-8"))?
        .strip_prefix('/')
        .ok_or_else(|| error("Path must be absolute"))?;
    let mut depth = 0;
    for character in absolute.chars() {
        match character {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => return Err(error("Path contains an unbalanced ')'").into()),
            character if GLOB_CHARACTERS.contains(&character) => {
                return Err(error(&format!(
                    "Path contains unsupported character {character:?}"
                ))
                .into());
            }
            character if character.is_control() => {
                return Err(
                    error(&format!("Path contains control character {character:?}")).into(),
                );
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(error("Path contains an unbalanced '('").into());
    }
    Ok(format!("//{}", absolute.trim_end_matches('/')))
}

