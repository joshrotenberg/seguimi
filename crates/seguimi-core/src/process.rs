//! Process identity: a PID with its start time, so a reused PID is not taken
//! for the process that had it before.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub pid: u32,
    /// Start time in the unit the platform reports. Only compared for equality.
    pub start: u64,
}

struct Process {
    identity: Identity,
    parent: u32,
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
        name: String::from_utf8_lossy(name.split(|c| *c == 0).next()?).into_owned(),
    })
}

#[cfg(target_os = "linux")]
fn inspect(pid: u32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.split_once('(')?;
    let (name, rest) = rest.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    fields.next()?; // State.
    let parent = fields.next()?.parse().ok()?;
    let start = fields.nth(17)?.parse().ok()?; // Start time, field 22.
    Some(Process {
        identity: Identity { pid, start },
        parent,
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

/// This process.
pub fn identity() -> Option<Identity> {
    inspect(std::process::id()).map(|process| process.identity)
}

/// Every ancestor of this process, nearest first.
pub fn ancestor_identities() -> impl Iterator<Item = Identity> {
    ancestors().map(|process| process.identity)
}

/// The host that started this process: the nearest ancestor that is not a
/// shell. Hosts run hooks and commands through a shell.
pub fn host() -> Option<Identity> {
    ancestors()
        .find(|process| {
            let name = process.name.trim_start_matches('-');
            !matches!(name, "sh" | "bash" | "dash" | "zsh" | "fish")
        })
        .map(|process| process.identity)
}

/// True while the process with this identity exists.
pub fn live(identity: Identity) -> bool {
    inspect(identity.pid).is_some_and(|process| process.identity == identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_live_and_has_a_host() {
        let me = identity().unwrap();
        assert!(live(me));
        assert!(!live(Identity {
            start: me.start + 1,
            ..me
        }));
        let host = host().unwrap();
        assert!(ancestor_identities().any(|ancestor| ancestor == host));
    }
}
