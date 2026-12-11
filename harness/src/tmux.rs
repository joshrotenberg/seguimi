//! A private tmux server per run, driven by the tmux CLI. The rules follow
//! the TUI driving notes: no user config, a fixed size, the pane id with the
//! server identity, bracketed paste from a named buffer, one key per call.

use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

use crate::Result;

/// The time between two keys, so that Escape and the next key stay apart.
const KEY_GAP: Duration = Duration::from_millis(100);

pub struct Server {
    name: String,
    /// `#{pid}:#{start_time}` of the server, checked before a kill.
    identity: String,
    socket: PathBuf,
    pub pane: String,
}

/// What tmux says about the pane.
#[derive(Debug, PartialEq, Eq)]
pub struct PaneState {
    pub dead: bool,
    pub status: Option<i32>,
    pub in_mode: bool,
    pub synchronized: bool,
}

impl Server {
    /// Starts a server named `name` with one placeholder pane of 200x50.
    pub fn start(name: &str) -> Result<Self> {
        if name.contains(['.', ':', '/']) || name.len() > 24 {
            return Err(format!("bad tmux server name {name:?}").into());
        }
        let out = tmux(
            name,
            &[
                "new-session",
                "-d",
                "-s",
                "run",
                "-x",
                "200",
                "-y",
                "50",
                "-P",
                "-F",
                "#{pane_id} #{pid}:#{start_time} #{socket_path}",
                "cat",
            ],
            None,
        )?;
        let mut parts = out.trim().splitn(3, ' ');
        let (Some(pane), Some(identity), Some(socket)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("tmux new-session printed {out:?}").into());
        };
        let server = Server {
            name: name.to_owned(),
            identity: identity.to_owned(),
            socket: PathBuf::from(socket),
            pane: pane.to_owned(),
        };
        server.run(&["set-option", "-g", "window-size", "manual"])?;
        server.run(&["set-option", "-p", "-t", pane, "remain-on-exit", "on"])?;
        server.run(&["set-option", "-p", "-t", pane, "remain-on-exit-format", ""])?;
        Ok(server)
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        tmux(&self.name, args, None)
    }

    /// Logs everything the pane prints, from the first byte.
    pub fn pipe(&self, log: &Path) -> Result<()> {
        let command = format!(
            "cat >> '{}'",
            log.display().to_string().replace('\'', r"'\''")
        );
        self.run(&["pipe-pane", "-o", "-t", &self.pane, &command])?;
        Ok(())
    }

    /// Replaces the placeholder with `argv`, run in `cwd`.
    pub fn launch(&self, cwd: &Path, argv: &[String]) -> Result<()> {
        if let Some(arg) = argv.iter().find(|arg| arg.ends_with(';')) {
            return Err(format!("tmux reads a trailing ; as a separator: {arg:?}").into());
        }
        let cwd = cwd.to_str().ok_or("workspace path is not UTF-8")?;
        let mut args = vec!["respawn-pane", "-k", "-t", &self.pane, "-c", cwd, "--"];
        args.extend(argv.iter().map(String::as_str));
        self.run(&args)?;
        Ok(())
    }

    /// The visible screen with attributes (`-e`), one row per screen row.
    pub fn capture(&self) -> Result<String> {
        self.run(&["capture-pane", "-p", "-e", "-N", "-T", "-t", &self.pane])
    }

    pub fn state(&self) -> Result<PaneState> {
        let out = self.run(&[
            "display-message",
            "-p",
            "-t",
            &self.pane,
            "#{pane_dead} #{pane_dead_status} #{pane_in_mode} #{pane_synchronized}",
        ])?;
        Ok(parse_state(&out))
    }

    /// Clients that can type, which means a person holds the keyboard.
    pub fn writable_clients(&self) -> Result<usize> {
        let out = self.run(&["list-clients", "-F", "#{client_readonly}"])?;
        Ok(out.lines().filter(|line| line.trim() == "0").count())
    }

    /// Pastes `text` as one bracketed paste. The caller checks the screen
    /// before and presses Enter after.
    pub fn paste(&self, text: &str) -> Result<()> {
        check_text(text)?;
        let buffer = format!("sgh-{}", uuid::Uuid::new_v4().simple());
        tmux(&self.name, &["load-buffer", "-b", &buffer, "-"], Some(text))?;
        let pasted = self.run(&[
            "paste-buffer",
            "-p",
            "-r",
            "-d",
            "-b",
            &buffer,
            "-t",
            &self.pane,
        ]);
        if pasted.is_err() {
            let _ = self.run(&["delete-buffer", "-b", &buffer]);
        }
        pasted.map(|_| ())
    }

    /// Sends one named key, such as `Enter`, `Down` or `C-c`.
    pub fn key(&self, key: &str) -> Result<()> {
        self.run(&["send-keys", "-t", &self.pane, key])?;
        thread::sleep(KEY_GAP);
        Ok(())
    }

    /// Kills the server if it is still the one this run started, and removes
    /// its socket file.
    pub fn stop(&self) {
        let guard = format!("#{{==:#{{pid}}:#{{start_time}},{}}}", self.identity);
        let _ = self.run(&["if-shell", "-F", &guard, "kill-server"]);
        let named = self
            .socket
            .file_name()
            .is_some_and(|name| name == self.name.as_str());
        if named {
            let _ = std::fs::remove_file(&self.socket);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn tmux(name: &str, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut command = Command::new("tmux");
    command
        .args(["-L", name, "-f", "/dev/null"])
        .args(args)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    if let Some(text) = stdin {
        let mut pipe = child.stdin.take().ok_or("tmux stdin")?;
        let text = text.to_owned();
        // Written from a thread, so a full pipe cannot block the read below.
        thread::spawn(move || pipe.write_all(text.as_bytes()));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "tmux {}: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_state(out: &str) -> PaneState {
    let mut parts = out.split_whitespace();
    let dead = parts.next() == Some("1");
    let status = if dead {
        parts.next().and_then(|status| status.parse().ok())
    } else {
        // A live pane prints an empty status, so the next field moves up.
        None
    };
    let rest: Vec<&str> = parts.collect();
    let (in_mode, synchronized) = match rest.as_slice() {
        [mode, sync] => (*mode == "1", *sync == "1"),
        [_, mode, sync] => (*mode == "1", *sync == "1"),
        _ => (false, false),
    };
    PaneState {
        dead,
        status,
        in_mode,
        synchronized,
    }
}

/// Text for a paste: no control bytes but newline and tab, no paste end.
fn check_text(text: &str) -> Result<()> {
    if text
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{7f}')
    {
        return Err("prompt text has control characters".into());
    }
    if text.contains("[201~") {
        return Err("prompt text contains a paste end sequence".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pane_state() {
        assert_eq!(
            parse_state("0  0 0\n"),
            PaneState {
                dead: false,
                status: None,
                in_mode: false,
                synchronized: false
            }
        );
        assert_eq!(
            parse_state("1 130 0 1\n"),
            PaneState {
                dead: true,
                status: Some(130),
                in_mode: false,
                synchronized: true
            }
        );
        assert!(parse_state("0  1 0").in_mode);
    }

    #[test]
    fn refuses_control_characters_in_text() {
        assert!(check_text("Rename it.\nThen stop.").is_ok());
        assert!(check_text("a\rb").is_err());
        assert!(check_text("a\u{1b}[201~b").is_err());
    }
}
