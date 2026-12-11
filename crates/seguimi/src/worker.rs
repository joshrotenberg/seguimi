//! The worker. For now it only proves it is the only one: it takes the lock,
//! records itself and exits. The review loop comes with the reviewer.

use std::fs;

use seguimi_core::{process, queue};

use crate::Result;

pub fn run() -> Result<()> {
    let state_dir = crate::state_dir()?;
    let Some(_lock) = queue::try_worker_lock(&state_dir)? else {
        return Ok(());
    };
    if let Some(me) = process::identity() {
        fs::write(
            state_dir.join("worker.pid"),
            format!("{} {}\n", me.pid, me.start),
        )?;
    }
    Ok(())
}
