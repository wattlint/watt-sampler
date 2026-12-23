//! Waits for the benchmark in two steps, so that its counters can be read after it exited but
//! before the system forgets about it.

use anyhow::Result;
use std::io::{Error, ErrorKind};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

/// Repeat a system call that a signal interrupted.
fn retry(mut call: impl FnMut() -> libc::c_int) -> Result<()> {
    while call() == -1 {
        let e = Error::last_os_error();
        if e.kind() != ErrorKind::Interrupted {
            return Err(e.into());
        }
    }
    Ok(())
}

/// Block until the process exits, and leave it as a zombie.
pub fn wait_for_exit(pid: u32) -> Result<()> {
    retry(|| {
        // SAFETY: siginfo_t is plain data and outlives the call.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        }
    })
}

/// Collect the exit status of a process, and what it and the children it waited for used.
pub fn reap(pid: u32) -> Result<(ExitStatus, libc::rusage)> {
    let mut status = 0;
    // SAFETY: rusage is plain data for which all zeros is valid.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    retry(|| unsafe { libc::wait4(pid as libc::pid_t, &mut status, 0, &mut usage) })?;
    Ok((ExitStatus::from_raw(status), usage))
}

pub fn seconds(t: libc::timeval) -> f64 {
    t.tv_sec as f64 + t.tv_usec as f64 / 1e6
}
