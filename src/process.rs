use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Identity {
    pub pid: u32,
    pub start: u64,
}

struct Process {
    identity: Identity,
    parent: u32,
    group: u32,
    zombie: bool,
    name: String,
}

#[cfg(target_os = "macos")]
fn inspect(pid: u32) -> Option<Process> {
    use std::mem::MaybeUninit;

    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let mut data = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: proc_pidinfo writes into a buffer of the supplied size.
    let count = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            data.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return None;
    }
    // SAFETY: a full-size result initializes the struct.
    let data = unsafe { data.assume_init() };
    let name = data.pbi_comm.map(|c| c as u8);
    Some(Process {
        identity: Identity {
            pid,
            start: data.pbi_start_tvsec * 1_000_000 + data.pbi_start_tvusec,
        },
        parent: data.pbi_ppid,
        group: data.pbi_pgid,
        zombie: data.pbi_status == libc::SZOMB,
        name: String::from_utf8_lossy(name.split(|c| *c == 0).next()?).into_owned(),
    })
}

#[cfg(target_os = "linux")]
fn inspect(pid: u32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.split_once('(')?;
    let (name, rest) = rest.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let zombie = fields.next()? == "Z";
    let parent = fields.next()?.parse().ok()?;
    let group = fields.next()?.parse().ok()?;
    let start = fields.nth(16)?.parse().ok()?; // Start time, field 22.
    Some(Process {
        identity: Identity { pid, start },
        parent,
        group,
        zombie,
        name: name.to_owned(),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn inspect(_: u32) -> Option<Process> {
    None
}

fn ancestors() -> impl Iterator<Item = Process> {
    let mut pid = inspect(std::process::id()).map_or(0, |process| process.parent);
    std::iter::from_fn(move || {
        let parent = (pid > 1).then(|| inspect(pid)).flatten()?;
        pid = parent.parent;
        Some(parent)
    })
    .take(64)
}

pub fn identity() -> Option<Identity> {
    inspect(std::process::id()).map(|process| process.identity)
}

pub fn review_leader(parent: u32) -> Option<Identity> {
    let pid = std::process::id();
    let process = inspect(pid)?;
    (process.parent == parent && process.group == pid).then_some(process.identity)
}

fn running_leader(identity: Identity) -> bool {
    identity.pid > 1
        && inspect(identity.pid).is_some_and(|process| {
            process.identity == identity && process.group == identity.pid && !process.zombie
        })
}

pub async fn stop_review_group(identity: Identity) -> crate::Result<()> {
    #[cfg(unix)]
    if let Ok(group) = i32::try_from(identity.pid)
        && running_leader(identity)
    {
        // SAFETY: the positive group ID was just verified against its leader.
        if unsafe { libc::kill(-group, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if running_leader(identity) {
                return Err(error.into());
            }
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while running_leader(identity) {
            if tokio::time::Instant::now() >= deadline {
                return Err("Previous reviewer process group did not stop.".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
    #[cfg(not(unix))]
    let _ = running_leader(identity);
    Ok(())
}

pub fn ancestor_identities() -> impl Iterator<Item = Identity> {
    ancestors().map(|process| process.identity)
}

pub fn host() -> Option<Identity> {
    ancestors()
        .find(|process| {
            let name = process.name.trim_start_matches('-');
            !matches!(name, "sh" | "bash" | "dash" | "zsh" | "fish")
        })
        .map(|process| process.identity)
}

pub fn live(identity: Identity) -> bool {
    if let Some(process) = inspect(identity.pid) {
        return process.identity == identity;
    }
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(identity.pid)
        && pid > 1
    {
        // SAFETY: signal zero checks existence without signaling the process.
        return unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    false
}
