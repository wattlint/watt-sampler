//! Counts the instructions of the benchmark with perf events, where the CPU and the kernel allow it.

use crate::metrics::{ProcessEnergy, Resources};
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::FromRawFd;
use std::time::Duration;

/// How often to read the counters during a run. RAPL counters wrap after minutes at the earliest.
pub const POLL_INTERVAL: Duration = Duration::from_millis(100);

const HW_CPU_CYCLES: u64 = 0;
const HW_INSTRUCTIONS: u64 = 1;

/// The first published version of `struct perf_event_attr`, which every kernel accepts.
#[repr(C)]
#[derive(Default)]
struct PerfEventAttr {
    kind: u32,
    size: u32,
    config: u64,
    sample_period: u64,
    sample_type: u64,
    read_format: u64,
    flags: u64,
    wakeup_events: u32,
    bp_type: u32,
    config1: u64,
}

/// Count an event in every process that this thread starts from now on, beginning at its `exec`.
/// This process itself never calls `exec`, so it is not counted.
fn open(event: u64) -> Option<File> {
    const TOTAL_TIME_ENABLED: u64 = 1 << 0;
    const TOTAL_TIME_RUNNING: u64 = 1 << 1;
    const DISABLED: u64 = 1 << 0;
    const INHERIT: u64 = 1 << 1;
    const EXCLUDE_KERNEL: u64 = 1 << 5;
    const EXCLUDE_HV: u64 = 1 << 6;
    const ENABLE_ON_EXEC: u64 = 1 << 12;
    const CLOEXEC: libc::c_ulong = 1 << 3;

    let attr = PerfEventAttr {
        size: size_of::<PerfEventAttr>() as u32,
        config: event,
        read_format: TOTAL_TIME_ENABLED | TOTAL_TIME_RUNNING,
        flags: DISABLED | INHERIT | EXCLUDE_KERNEL | EXCLUDE_HV | ENABLE_ON_EXEC,
        ..Default::default()
    };
    // SAFETY: `attr` is valid for the call and states its own size; the arguments after it are the
    // process (this thread), the CPU (any), the group (none) and the flags.
    let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, &attr, 0, -1, -1, CLOEXEC) };
    // SAFETY: a result of 0 or more is a new file descriptor that nothing else owns.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd as i32) })
}

fn read(event: Option<File>) -> Option<u64> {
    let mut buffer = [0u8; 24];
    event?.read_exact(&mut buffer).ok()?;
    let field = |i: usize| u64::from_ne_bytes(buffer[i * 8..][..8].try_into().unwrap());
    let (value, enabled, running) = (field(0), field(1), field(2));
    // The counter runs only part of the time if it is shared, or if the benchmark also ran on
    // cores of a type that it does not cover (hybrid CPUs). The value would be too low.
    (value > 0 && running as f64 >= enabled as f64 * 0.99).then_some(value)
}

pub struct Observer {
    pid: Option<u32>,
    instructions: Option<File>,
    cycles: Option<File>,
    threads: u32,
}

impl Observer {
    /// Call this on the thread that starts the benchmark, right before starting it.
    pub fn new() -> Self {
        Self {
            pid: None,
            instructions: open(HW_INSTRUCTIONS),
            cycles: open(HW_CPU_CYCLES),
            threads: 0,
        }
    }

    pub fn attach(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    pub fn sample(&mut self) {
        let threads = self.pid.and_then(|pid| {
            let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let line = status.lines().find_map(|l| l.strip_prefix("Threads:"))?;
            line.trim().parse().ok()
        });
        self.threads = self.threads.max(threads.unwrap_or(0));
    }

    /// The largest number of threads seen in the benchmark process.
    pub fn threads(&self) -> u32 {
        self.threads
    }

    /// Add what the resource usage reported by the system leaves out.
    pub fn finish(self, usage: &libc::rusage, resources: &mut Resources) -> Option<ProcessEnergy> {
        // The kernel counts blocks of 512 bytes, whatever the block size of the disk is.
        resources.disk_read_bytes = Some(usage.ru_inblock as u64 * 512);
        resources.disk_written_bytes = Some(usage.ru_oublock as u64 * 512);
        resources.peak_memory_bytes = usage.ru_maxrss as u64 * 1024;
        resources.instructions = read(self.instructions);
        resources.cycles = read(self.cycles);
        None
    }
}

/// Linux has no energy counter per process.
pub fn measures_energy() -> bool {
    false
}
