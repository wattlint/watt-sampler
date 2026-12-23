use crate::gpu::{GpuInfo, GpuTracker};
use crate::normalizer;
use crate::rapl::{DomainReader, Rapl, DOMAINS};
use anyhow::{bail, Context, Result};
use nix::sched::{sched_getaffinity, sched_setaffinity, CpuSet};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The kernel refreshes RAPL counters about once per millisecond, so shorter runs carry an error
/// of more than about 1%.
const MIN_RELIABLE_DURATION_S: f64 = 0.1;

const MAX_NOISE_PCT: f64 = 15.0;

// ── Output Types ──────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
pub struct RunResult {
    pub schema_version: String,
    pub timestamp_utc: String,
    pub host: HostInfo,
    pub benchmark: BenchmarkInfo,
    pub measurements: Vec<Measurement>,
    pub summary: Summary,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostInfo {
    pub cpu_vendor: String,
    pub cpu_model: String,
    pub cpu_tdp_watts: Option<f64>,
    pub cpu_sockets: u32,
    pub rapl_method: String,
    pub gpu: Vec<GpuInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BenchmarkInfo {
    pub command: String,
    pub iterations_requested: u32,
    pub warmup_iters: u32,
    pub domains_measured: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Measurement {
    pub iteration: u32,
    pub duration_s: f64,
    pub energy: Energy,
    pub power: Power,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Energy {
    pub pkg_joules: Option<f64>,
    pub pp0_joules: Option<f64>,
    pub dram_joules: Option<f64>,
    pub psys_joules: Option<f64>,
    pub gpu_joules: Option<f64>,
    pub total_joules: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Power {
    pub pkg_avg_watts: Option<f64>,
    pub gpu_avg_watts: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Summary {
    pub median_total_joules: f64,
    pub p5_total_joules: f64,
    pub p95_total_joules: f64,
    pub median_pkg_watts: Option<f64>,
    pub ees: Option<f64>,
    pub noise_pct: f64,
    pub valid: bool,
    pub warnings: Vec<String>,
}

pub struct RunConfig {
    pub iterations: u32,
    pub warmup: u32,
    pub domains: Vec<String>,
    pub no_affinity: bool,
    pub sysfs: PathBuf,
}

// ── Entry Point ───────────────────────────────────────────────

pub fn run(command: &[String], config: &RunConfig) -> Result<RunResult> {
    for d in &config.domains {
        if d != "gpu" && !DOMAINS.contains(&d.as_str()) {
            bail!("unknown domain '{d}' (expected pkg, pp0, dram, psys or gpu)");
        }
    }
    let requested = |name: &str| config.domains.iter().any(|d| d == name);

    let rapl = Rapl::discover(&config.sysfs);
    let mut meter = Meter {
        readers: rapl
            .domains()
            .into_iter()
            .filter(|d| requested(d))
            .map(|d| DomainReader::new(d, &rapl))
            .collect::<Result<_>>()?,
        gpu: if requested("gpu") {
            GpuTracker::new(&config.sysfs)
        } else {
            None
        },
    };
    let measured = meter.domains();
    if measured.is_empty() {
        bail!(
            "no energy counters available for '{}'. Virtual machines, including GitHub-hosted \
             runners, usually do not expose them; run on a physical Linux machine",
            config.domains.join(",")
        );
    }

    let mut warnings = Vec::new();
    for d in DOMAINS {
        if requested(d) && !measured.iter().any(|m| m == d) {
            warnings.push(format!("Domain '{d}' is not available on this machine"));
        }
    }
    if let Ok(gov) = std::fs::read_to_string(
        config
            .sysfs
            .join("devices/system/cpu/cpu0/cpufreq/scaling_governor"),
    ) {
        if gov.trim() != "performance" {
            warnings.push(format!(
                "CPU governor is '{}', expected 'performance'",
                gov.trim()
            ));
        }
    }

    let host = build_host_info(&rapl, &meter, config);
    let mut measurements = Vec::with_capacity(config.iterations as usize);
    for i in 0..config.warmup + config.iterations {
        let m = run_single(command, &mut meter, config)?;
        if i >= config.warmup {
            measurements.push(Measurement {
                iteration: i - config.warmup + 1,
                ..m
            });
        }
    }

    let summary = build_summary(&measurements, &host, warnings);

    Ok(RunResult {
        schema_version: "1".into(),
        timestamp_utc: iso8601_now(),
        host,
        benchmark: BenchmarkInfo {
            command: command.join(" "),
            iterations_requested: config.iterations,
            warmup_iters: config.warmup,
            domains_measured: measured,
        },
        measurements,
        summary,
    })
}

// ── Meter ─────────────────────────────────────────────────────

struct Meter {
    readers: Vec<DomainReader>,
    gpu: Option<GpuTracker>,
}

impl Meter {
    fn domains(&self) -> Vec<String> {
        let gpu = self.gpu.iter().map(|_| "gpu");
        self.readers
            .iter()
            .map(|r| r.domain)
            .chain(gpu)
            .map(String::from)
            .collect()
    }

    fn reset(&mut self) -> Result<()> {
        if let Some(gpu) = &mut self.gpu {
            gpu.reset()?;
        }
        self.readers.iter_mut().try_for_each(|r| r.reset())
    }

    fn update(&mut self) -> Result<()> {
        self.readers.iter_mut().try_for_each(|r| r.update())?;
        self.gpu.as_mut().map_or(Ok(()), |gpu| gpu.sample())
    }

    fn energy(&self) -> Energy {
        let rapl = |domain: &str| {
            let reader = self.readers.iter().find(|r| r.domain == domain)?;
            Some(reader.total_joules())
        };
        let mut energy = Energy {
            pkg_joules: rapl("pkg"),
            pp0_joules: rapl("pp0"),
            dram_joules: rapl("dram"),
            psys_joules: rapl("psys"),
            gpu_joules: self.gpu.as_ref().map(|g| g.total_joules()),
            total_joules: 0.0,
        };
        energy.total_joules = total_joules(&energy);
        energy
    }
}

/// Add up the domains without counting any energy twice: pp0 is part of pkg, and psys covers
/// the whole platform including pkg and dram.
fn total_joules(e: &Energy) -> f64 {
    let cpu_and_memory = match e.pkg_joules.or(e.pp0_joules) {
        Some(cpu) => cpu + e.dram_joules.unwrap_or(0.0),
        None => e.psys_joules.or(e.dram_joules).unwrap_or(0.0),
    };
    cpu_and_memory + e.gpu_joules.unwrap_or(0.0)
}

// ── Single Iteration ──────────────────────────────────────────

fn run_single(command: &[String], meter: &mut Meter, config: &RunConfig) -> Result<Measurement> {
    meter.reset()?;
    let start = Instant::now();
    let mut child = spawn(command, !config.no_affinity)?;

    let (stop, stopped) = mpsc::channel::<()>();
    let (status, duration) = thread::scope(|scope| -> Result<_> {
        let meter = &mut *meter;
        // Polling catches counter wraps. The update after the loop covers the time since the
        // last poll.
        let poller = scope.spawn(move || {
            while stopped.recv_timeout(POLL_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                meter.update()?;
            }
            meter.update()
        });
        let status = child.wait();
        let duration = start.elapsed().as_secs_f64();
        drop(stop);
        poller.join().expect("polling thread panicked")?;
        Ok((status?, duration))
    })?;

    if !status.success() {
        bail!("benchmark command failed ({status}), so its energy was not recorded");
    }

    let energy = meter.energy();
    Ok(Measurement {
        iteration: 0,
        duration_s: duration,
        power: Power {
            pkg_avg_watts: energy.pkg_joules.map(|j| j / duration),
            gpu_avg_watts: energy.gpu_joules.map(|j| j / duration),
        },
        energy,
    })
}

/// Start the benchmark with its stdout sent to our stderr, which keeps our stdout clean for JSON.
fn spawn(command: &[String], pin: bool) -> Result<Child> {
    // The child inherits this thread's affinity, so it is pinned from its first instruction.
    let original = if pin { pin_to_one_cpu() } else { None };
    let child = Command::new(&command[0])
        .args(&command[1..])
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("cannot run '{}'", command[0]));
    if let Some(set) = original {
        sched_setaffinity(Pid::from_raw(0), &set)?;
    }
    child
}

/// Pin this thread to the middle CPU it may use, and return the previous affinity.
fn pin_to_one_cpu() -> Option<CpuSet> {
    let this_thread = Pid::from_raw(0);
    let original = sched_getaffinity(this_thread).ok()?;
    let allowed: Vec<usize> = (0..CpuSet::count())
        .filter(|&cpu| original.is_set(cpu).unwrap_or(false))
        .collect();
    let mut one = CpuSet::new();
    one.set(*allowed.get(allowed.len() / 2)?).ok()?;
    sched_setaffinity(this_thread, &one).ok()?;
    Some(original)
}

// ── Summary ───────────────────────────────────────────────────

fn sorted(values: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut v: Vec<f64> = values.collect();
    v.sort_by(f64::total_cmp);
    v
}

fn median(values: impl Iterator<Item = f64>) -> Option<f64> {
    let v = sorted(values);
    (!v.is_empty()).then(|| normalizer::median(&v))
}

fn build_summary(
    measurements: &[Measurement],
    host: &HostInfo,
    mut warnings: Vec<String>,
) -> Summary {
    let totals = sorted(measurements.iter().map(|m| m.energy.total_joules));
    let median_total = normalizer::median(&totals);
    let p5 = normalizer::percentile(&totals, 5);
    let p95 = normalizer::percentile(&totals, 95);
    let noise = normalizer::noise_pct(median_total, p5, p95);

    let median_pkg_watts = median(measurements.iter().filter_map(|m| m.power.pkg_avg_watts));
    let median_pkg_joules = median(measurements.iter().filter_map(|m| m.energy.pkg_joules));
    let median_duration = median(measurements.iter().map(|m| m.duration_s)).unwrap_or(0.0);

    let ees = match (median_pkg_joules, host.cpu_tdp_watts) {
        (Some(joules), Some(tdp)) => normalizer::compute_ees(joules, tdp, median_duration),
        _ => None,
    };

    if let (Some(watts), Some(tdp)) = (median_pkg_watts, host.cpu_tdp_watts) {
        if watts > tdp * 0.95 {
            warnings.push("Thermal throttling likely (avg power > 95% TDP)".into());
        }
    }
    if median_duration < MIN_RELIABLE_DURATION_S {
        warnings.push(format!(
            "Benchmark takes only {:.0} ms; make it run for at least 100 ms for a reliable reading",
            median_duration * 1000.0
        ));
    }
    if median_total <= 0.0 {
        warnings.push("The energy counters did not advance during the benchmark".into());
    }
    if noise > MAX_NOISE_PCT {
        warnings.push(format!(
            "High measurement noise: {noise:.1}% (threshold: {MAX_NOISE_PCT}%)"
        ));
    }

    Summary {
        median_total_joules: median_total,
        p5_total_joules: p5,
        p95_total_joules: p95,
        median_pkg_watts,
        ees,
        noise_pct: noise,
        valid: noise <= MAX_NOISE_PCT && median_total > 0.0,
        warnings,
    }
}

// ── Host Info ─────────────────────────────────────────────────

fn build_host_info(rapl: &Rapl, meter: &Meter, config: &RunConfig) -> HostInfo {
    let sys = sysinfo::System::new_with_specifics(
        sysinfo::RefreshKind::new().with_cpu(sysinfo::CpuRefreshKind::new()),
    );
    let cpu_text = |f: fn(&sysinfo::Cpu) -> &str| {
        let text = sys.cpus().first().map(f).unwrap_or("").trim();
        if text.is_empty() { "Unknown" } else { text }.to_string()
    };

    HostInfo {
        cpu_vendor: cpu_text(|c| c.vendor_id()),
        cpu_model: cpu_text(|c| c.brand()),
        cpu_tdp_watts: crate::rapl::detect_tdp_watts(rapl),
        cpu_sockets: count_sockets(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default()),
        rapl_method: rapl.method.into(),
        gpu: if meter.gpu.is_some() {
            crate::gpu::detect_gpus(&config.sysfs)
        } else {
            Vec::new()
        },
    }
}

fn count_sockets(cpuinfo: &str) -> u32 {
    let ids: std::collections::HashSet<&str> = cpuinfo
        .lines()
        .filter(|l| l.starts_with("physical id"))
        .collect();
    ids.len().max(1) as u32
}

// ── Timestamp ─────────────────────────────────────────────────

fn iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let total_days = (secs / 86400) as i64;
    let seconds_in_day = secs % 86400;
    let hour = seconds_in_day / 3600;
    let minute = (seconds_in_day % 3600) / 60;
    let second = seconds_in_day % 60;

    let mut year = 1970i64;
    let mut remaining = total_days;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if remaining < days_in_year {
            break;
        }
        remaining -= days_in_year;
        year += 1;
    }

    let leap = is_leap(year);
    let month_days = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };

    let mut month = 0usize;
    let mut day_of_year = remaining;
    for &d in &month_days {
        if day_of_year < d as i64 {
            break;
        }
        day_of_year -= d as i64;
        month += 1;
    }

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month + 1,
        day_of_year + 1,
        hour,
        minute,
        second,
    )
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn energy(pkg: Option<f64>, pp0: Option<f64>, dram: Option<f64>, psys: Option<f64>) -> Energy {
        Energy {
            pkg_joules: pkg,
            pp0_joules: pp0,
            dram_joules: dram,
            psys_joules: psys,
            gpu_joules: Some(1.0),
            total_joules: 0.0,
        }
    }

    #[test]
    fn test_total_counts_no_energy_twice() {
        let (a, b, c, d) = (Some(100.0), Some(60.0), Some(10.0), Some(150.0));
        assert_eq!(total_joules(&energy(a, b, c, d)), 111.0);
        assert_eq!(total_joules(&energy(None, b, None, None)), 61.0);
        assert_eq!(total_joules(&energy(None, None, c, d)), 151.0);
        assert_eq!(total_joules(&energy(None, None, c, None)), 11.0);
    }

    #[test]
    fn test_count_sockets() {
        let two = "physical id\t: 0\nphysical id\t: 0\nphysical id\t: 1\n";
        assert_eq!(count_sockets(two), 2);
        assert_eq!(count_sockets(""), 1);
    }
}
