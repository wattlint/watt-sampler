//! Reads the energy, instructions and disk use that macOS records for each process.

use crate::metrics::{ProcessEnergy, Resources};
use std::collections::HashMap;
use std::time::Duration;

/// The usage of a child process is lost when it ends, so it has to be read often.
pub const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// `struct rusage_info_v6` from `sys/resource.h`, which the libc crate does not have.
#[repr(C)]
#[derive(Clone, Copy)]
struct UsageInfo {
    uuid: [u8; 16],
    user_time: u64,
    system_time: u64,
    pkg_idle_wkups: u64,
    interrupt_wkups: u64,
    _pageins_to_footprint: [u64; 4],
    proc_start_abstime: u64,
    _exit_abstime: u64,
    _child_times: [u64; 2],
    child_pkg_idle_wkups: u64,
    child_interrupt_wkups: u64,
    _child_pageins_and_elapsed: [u64; 2],
    diskio_bytesread: u64,
    diskio_byteswritten: u64,
    _qos_to_max_footprint: [u64; 11],
    instructions: u64,
    cycles: u64,
    _billed_energy_to_flags: [u64; 5],
    _performance_cores: [u64; 4],
    energy_nj: u64,
    _penergy_nj: u64,
    _reserved: [u64; 14],
}

const RUSAGE_INFO_V6: libc::c_int = 6;
const PROC_PPID_ONLY: u32 = 6;

fn usage_of(pid: libc::pid_t) -> Option<UsageInfo> {
    // SAFETY: the kernel fills a rusage_info_v6, which UsageInfo mirrors (its size is tested).
    unsafe {
        let mut info: UsageInfo = std::mem::zeroed();
        let result = libc::proc_pid_rusage(pid, RUSAGE_INFO_V6, (&raw mut info).cast());
        (result == 0).then_some(info)
    }
}

fn children_of(pid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut pids = vec![0 as libc::pid_t; 1024];
    let size = size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: the buffer is valid for `size` bytes.
    let bytes =
        unsafe { libc::proc_listpids(PROC_PPID_ONLY, pid as u32, pids.as_mut_ptr().cast(), size) };
    pids.truncate(bytes.max(0) as usize / size_of::<libc::pid_t>());
    pids.retain(|&p| p > 0);
    pids
}

fn seconds_per_tick() -> f64 {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }
    let mut base = Timebase { numer: 1, denom: 1 };
    // SAFETY: the pointer is valid, and the call only writes the two fields.
    unsafe { mach_timebase_info(&mut base) };
    base.numer as f64 / base.denom as f64 / 1e9
}

pub struct Observer {
    root: Option<libc::pid_t>,
    /// The last reading of every process of the benchmark, including those that have ended.
    seen: HashMap<libc::pid_t, UsageInfo>,
}

impl Observer {
    pub fn new() -> Self {
        Self {
            root: None,
            seen: HashMap::new(),
        }
    }

    pub fn attach(&mut self, pid: u32) {
        self.root = Some(pid as libc::pid_t);
    }

    pub fn sample(&mut self) {
        // Processes seen before are visited as well: they stay part of the benchmark when their
        // parent ends and they get a new one.
        let mut queue: Vec<_> = self.seen.keys().copied().chain(self.root).collect();
        let mut visited = std::collections::HashSet::new();
        while let Some(pid) = queue.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let Some(usage) = usage_of(pid) else { continue };
            let reused = self
                .seen
                .get(&pid)
                .is_some_and(|old| old.proc_start_abstime != usage.proc_start_abstime);
            if !reused {
                self.seen.insert(pid, usage);
                queue.extend(children_of(pid));
            }
        }
    }

    /// Threads are not pinned on macOS, so their number does not matter.
    pub fn threads(&self) -> u32 {
        0
    }

    /// Add what the resource usage reported by the system leaves out.
    pub fn finish(self, usage: &libc::rusage, resources: &mut Resources) -> Option<ProcessEnergy> {
        resources.peak_memory_bytes = usage.ru_maxrss as u64;
        let root = self.seen.get(&self.root?)?;
        // Includes the children that the benchmark waited for.
        resources.wakeups = Some(
            root.pkg_idle_wkups
                + root.interrupt_wkups
                + root.child_pkg_idle_wkups
                + root.child_interrupt_wkups,
        );

        let sum = |field: fn(&UsageInfo) -> u64| self.seen.values().map(field).sum::<u64>();
        let cpu_s = sum(|u| u.user_time + u.system_time) as f64 * seconds_per_tick();
        let coverage = if resources.cpu_s() > 0.0 {
            (cpu_s / resources.cpu_s()).min(1.0)
        } else {
            1.0
        };
        if coverage >= ProcessEnergy::MIN_COVERAGE {
            resources.disk_read_bytes = Some(sum(|u| u.diskio_bytesread));
            resources.disk_written_bytes = Some(sum(|u| u.diskio_byteswritten));
            // Zero means that the system does not count them.
            resources.instructions = Some(sum(|u| u.instructions)).filter(|&n| n > 0);
            resources.cycles = Some(sum(|u| u.cycles)).filter(|&n| n > 0);
        }
        Some(ProcessEnergy {
            joules: sum(|u| u.energy_nj) as f64 / 1e9,
            coverage,
        })
    }
}

/// Whether macOS records energy on this machine. It does on Apple silicon.
pub fn measures_energy() -> bool {
    usage_of(std::process::id() as libc::pid_t).is_some_and(|u| u.energy_nj > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_matches_the_system_header() {
        // Printed by a C program that includes sys/resource.h.
        assert_eq!(std::mem::offset_of!(UsageInfo, proc_start_abstime), 80);
        assert_eq!(std::mem::offset_of!(UsageInfo, child_pkg_idle_wkups), 112);
        assert_eq!(std::mem::offset_of!(UsageInfo, diskio_bytesread), 144);
        assert_eq!(std::mem::offset_of!(UsageInfo, instructions), 248);
        assert_eq!(std::mem::offset_of!(UsageInfo, energy_nj), 336);
        assert_eq!(size_of::<UsageInfo>(), 464);
    }
}
