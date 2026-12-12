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

/// This process.
pub fn identity() -> Option<Identity> {
    inspect(std::process::id()).map(|process| process.identity)
}

/// The start time of a process, as [`Identity::start`] has it.
pub fn start_of(pid: u32) -> Option<u64> {
    inspect(pid).map(|process| process.identity.start)
}

/// This process, if it leads its own process group.
pub fn group_leader() -> Option<Identity> {
    let pid = std::process::id();
    let process = inspect(pid)?;
    (process.group == pid).then_some(process.identity)
}

/// True while this process exists, has not exited and leads its group.
pub fn leads_running_group(identity: Identity) -> bool {
    identity.pid > 1
        && inspect(identity.pid).is_some_and(|process| {
            process.identity == identity && process.group == identity.pid && !process.zombie
        })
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
/// The command line of a process, when the system shows it.
#[cfg(target_os = "macos")]
pub fn args(pid: u32) -> Option<Vec<String>> {
    let mut size: libc::size_t = 0;
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid.try_into().ok()?];
    // SAFETY: a null buffer asks for the size only.
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer has the size the kernel asked for.
    if unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return None;
    }
    buffer.truncate(size);
    // argc, the executable path, padding, then argc strings.
    let count = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    let mut rest = &buffer[4..];
    let path_end = rest.iter().position(|byte| *byte == 0)?;
    rest = &rest[path_end..];
    let start = rest.iter().position(|byte| *byte != 0)?;
    rest = &rest[start..];
    Some(
        rest.split(|byte| *byte == 0)
            .take(usize::try_from(count).ok()?)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(target_os = "linux")]
pub fn args(pid: u32) -> Option<Vec<String>> {
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        line.split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn args(_: u32) -> Option<Vec<String>> {
    None
}

/// Codex options that take a value as the next argument.
const CODEX_VALUE_OPTIONS: &[&str] = &[
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-C",
    "--cd",
    "-i",
    "--image",
    "--enable",
    "--disable",
    "--add-dir",
    "--local-provider",
];

/// Whether a host command line runs without a person: `claude -p` or
/// `codex exec`. `codex` is the host when `codex` is true.
pub fn headless(codex: bool, args: &[String]) -> bool {
    let mut rest = args.iter().skip(1);
    if !codex {
        return rest.any(|arg| arg == "-p" || arg == "--print");
    }
    while let Some(arg) = rest.next() {
        if CODEX_VALUE_OPTIONS.contains(&arg.as_str()) {
            rest.next();
        } else if !arg.starts_with('-') {
            return arg == "exec" || arg == "e";
        }
    }
    false
}

pub fn live(identity: Identity) -> bool {
    inspect(identity.pid).is_some_and(|process| process.identity == identity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_of_this_process_and_headless_command_lines() {
        let args = args(std::process::id()).unwrap();
        assert_eq!(args, std::env::args().collect::<Vec<_>>());
        let line = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(headless(false, &line("claude -p hello")));
        assert!(headless(false, &line("claude --model haiku --print hi")));
        assert!(!headless(false, &line("claude")));
        assert!(!headless(false, &line("claude --resume x")));
        assert!(headless(true, &line("codex exec do-it")));
        assert!(headless(
            true,
            &line("codex -c a=b --no-alt-screen exec do-it")
        ));
        assert!(!headless(true, &line("node /opt/codex e hi")));
        assert!(!headless(true, &line("codex -p work")));
        assert!(!headless(true, &line("codex resume")));
        assert!(!headless(true, &line("codex")));
    }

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
