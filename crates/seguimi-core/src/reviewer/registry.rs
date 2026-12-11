//! Which reviewer process belongs to which request, kept on disk so that a
//! reviewer whose worker died can be found and stopped.

use std::{
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use crate::{
    Result,
    process::{self, Identity},
    session,
};

fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("reviewers")
}

fn path(state_dir: &Path, key: &str) -> Result<PathBuf> {
    if !session::valid_id(key) {
        return Err("Invalid reviewer process key.".into());
    }
    Ok(dir(state_dir).join(key))
}

/// Records this process as the reviewer of `key`. It must lead its own
/// process group, so the group can be stopped as a whole.
pub fn register(state_dir: &Path, key: &str) -> Result<()> {
    let path = path(state_dir, key)?;
    let me = process::group_leader().ok_or("Cannot identify reviewer process.")?;
    fs::create_dir_all(dir(state_dir))?;
    fs::write(path, format!("{} {}\n", me.pid, me.start))?;
    Ok(())
}

fn read(path: &Path) -> Option<Identity> {
    let text = fs::read_to_string(path).ok()?;
    let (pid, start) = text.trim().split_once(' ')?;
    Some(Identity {
        pid: pid.parse().ok()?,
        start: start.parse().ok()?,
    })
}

fn stop(path: &Path) -> Result<()> {
    if let Some(leader) = read(path) {
        stop_group(leader)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Stops the reviewer of `key` if it still runs, and removes its record.
pub fn finish(state_dir: &Path, key: &str) -> Result<()> {
    stop(&path(state_dir, key)?)
}

/// Stops every recorded reviewer. Only the worker calls it, at its start,
/// when no review of its own runs.
pub fn stop_all(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(dir(state_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = stop(&entry.path());
    }
}

fn stop_group(leader: Identity) -> Result<()> {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(leader.pid)
        && process::leads_running_group(leader)
    {
        // SAFETY: the positive group ID was just verified against its leader.
        if unsafe { libc::kill(-group, libc::SIGKILL) } != 0 {
            let error = io::Error::last_os_error();
            if process::leads_running_group(leader) {
                return Err(error.into());
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while process::leads_running_group(leader) {
            if Instant::now() >= deadline {
                return Err("Previous reviewer process group did not stop.".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(not(unix))]
    let _ = leader;
    Ok(())
}
