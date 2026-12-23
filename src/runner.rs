use crate::child;
use crate::gpu::{GpuInfo, GpuTracker};
use crate::metrics::{self, ProcessEnergy, Resources, METRICS};
use crate::normalizer;
use crate::observer::{self, Observer, POLL_INTERVAL};
use crate::rapl::{DomainReader, Rapl, DOMAINS};
use crate::stats;
use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use nix::{
    sched::{sched_getaffinity, sched_setaffinity, CpuSet},
    unistd::Pid,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The kernel refreshes RAPL counters about once per millisecond, so shorter runs carry an error
/// of more than about 1%.
const MIN_RELIABLE_DURATION_S: f64 = 0.1;

const MAX_NOISE_PCT: f64 = 15.0;

/// Above this CPU use by other programs, the results are likely to be disturbed.
const MAX_BACKGROUND_CPU_PCT: f64 = 10.0;

/// Measures the energy of the benchmark's own processes, which only macOS records.
const PROCESS: &str = "process";

/// Measures no energy, only the other metrics.
const NONE: &str = "none";

pub const DEFAULT_DOMAINS: &str = if cfg!(target_os = "macos") {
    PROCESS
} else {
    "pkg,gpu"
};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    pub cpu_vendor: String,
    pub cpu_model: String,
    pub cpu_tdp_watts: Option<f64>,
    pub cpu_sockets: u32,
    pub rapl_method: String,
    pub gpu: Vec<GpuInfo>,
    /// How busy other programs kept the CPUs right before the first run.
    #[serde(default)]
    pub background_cpu_pct: Option<f64>,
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
    /// Missing in files written by version 0.1.0.
    #[serde(default)]
    pub resources: Option<Resources>,
    /// Share of the benchmark's CPU time that `process_joules` covers, from 0 to 1.
    #[serde(default)]
    pub process_coverage: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Energy {
    pub pkg_joules: Option<f64>,
    pub pp0_joules: Option<f64>,
    pub dram_joules: Option<f64>,
    pub psys_joules: Option<f64>,
    pub gpu_joules: Option<f64>,
    #[serde(default)]
    pub process_joules: Option<f64>,
    /// `None` if energy was not measured (`--domains none`).
    pub total_joules: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Power {
    pub pkg_avg_watts: Option<f64>,
    pub gpu_avg_watts: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Summary {
    pub median_total_joules: Option<f64>,
    pub p5_total_joules: Option<f64>,
    pub p95_total_joules: Option<f64>,
    pub median_pkg_watts: Option<f64>,
    pub ees: Option<f64>,
    /// Median of every metric in `METRICS` that was measured.
    #[serde(default)]
    pub medians: BTreeMap<String, f64>,
    /// Spread of the energy, or of the CPU time if energy was not measured.
    pub noise_pct: f64,
    pub valid: bool,
    pub warnings: Vec<String>,
}

pub struct RunConfig {
    pub iterations: u32,
    pub warmup: u32,
    pub domains: Vec<String>,
    pub no_affinity: bool,
    /// Time to wait before each run, so that the CPU cools down.
    pub pause: Duration,
    pub sysfs: PathBuf,
}

pub struct Benchmark {
    pub command: Vec<String>,
    pub dir: Option<PathBuf>,
}

// ── Entry Points ──────────────────────────────────────────────

/// Measure one benchmark.
pub fn run(benchmark: &Benchmark, config: &RunConfig) -> Result<RunResult> {
    let mut session = Session::new(config)?;
    let mut measurements = Vec::new();
    for i in 0..config.warmup + config.iterations {
        let m = session.run_single(benchmark)?;
        if i >= config.warmup {
            measurements.push(m);
        }
    }
    Ok(session.result(benchmark, measurements))
}

/// Measure two benchmarks in turns, so that a machine that gets warmer or busier affects both.
pub fn compare(
    baseline: &Benchmark,
    current: &Benchmark,
    config: &RunConfig,
) -> Result<(RunResult, RunResult)> {
    let mut session = Session::new(config)?;
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for i in 0..config.warmup + config.iterations {
        // A fixed order would favor one side if a run affects the one after it.
        let baseline_first = RandomState::new().build_hasher().finish() % 2 == 0;
        for is_baseline in [baseline_first, !baseline_first] {
            let (benchmark, measurements) = if is_baseline {
                (baseline, &mut before)
            } else {
                (current, &mut after)
            };
            let m = session.run_single(benchmark)?;
            if i >= config.warmup {
                measurements.push(m);
            }
        }
    }
    Ok((
        session.result(baseline, before),
        session.result(current, after),
    ))
}

// ── Session ───────────────────────────────────────────────────

/// A machine that is ready to measure.
struct Session<'a> {
    config: &'a RunConfig,
    meter: Meter,
    domains: Vec<String>,
    host: HostInfo,
    warnings: Vec<String>,
}

impl<'a> Session<'a> {
    fn new(config: &'a RunConfig) -> Result<Self> {
        let requested = |name: &str| config.domains.iter().any(|d| d == name);
        for d in &config.domains {
            if ![PROCESS, NONE, "gpu"].contains(&d.as_str()) && !DOMAINS.contains(&d.as_str()) {
                bail!("unknown domain '{d}' (expected pkg, pp0, dram, psys, gpu, process or none)");
            }
        }
        if requested(NONE) && config.domains.len() > 1 {
            bail!("the domain 'none' cannot be combined with others");
        }
        if requested(PROCESS) && config.domains.len() > 1 {
            bail!(
                "the domain 'process' cannot be combined with others, because they include its energy"
            );
        }

        let rapl = Rapl::discover(&config.sysfs);
        let meter = Meter {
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
            process: requested(PROCESS) && observer::measures_energy(),
        };
        let domains = meter.domains();
        if domains.is_empty() && !requested(NONE) {
            bail!(
                "no energy counters available for '{}'. Virtual machines, including GitHub-hosted \
                 runners, usually do not expose them; run on a physical Linux machine or an Apple \
                 silicon Mac. To measure time, memory and other resources without energy, use \
                 --domains none",
                config.domains.join(",")
            );
        }

        let mut warnings = Vec::new();
        for d in config.domains.iter().filter(|d| *d != NONE && *d != "gpu") {
            if !domains.contains(d) {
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
        if let Some(busy) = host
            .background_cpu_pct
            .filter(|b| *b > MAX_BACKGROUND_CPU_PCT)
        {
            warnings.push(format!(
                "Other programs kept the CPU {busy:.0}% busy before the first run; close them for a \
                 steady result"
            ));
        }
        Ok(Self {
            config,
            meter,
            domains,
            host,
            warnings,
        })
    }

    fn result(&self, benchmark: &Benchmark, mut measurements: Vec<Measurement>) -> RunResult {
        for (i, m) in measurements.iter_mut().enumerate() {
            m.iteration = i as u32 + 1;
        }
        RunResult {
            schema_version: "1".into(),
            timestamp_utc: iso8601_now(),
            host: self.host.clone(),
            benchmark: BenchmarkInfo {
                command: benchmark.command.join(" "),
                iterations_requested: self.config.iterations,
                warmup_iters: self.config.warmup,
                domains_measured: self.domains.clone(),
            },
            summary: build_summary(&measurements, &self.host, self.warnings.clone()),
            measurements,
        }
    }

    fn run_single(&mut self, benchmark: &Benchmark) -> Result<Measurement> {
        thread::sleep(self.config.pause);
        let pin = !self.config.no_affinity;
        let mut observer = Observer::new();
        let meter = &mut self.meter;
        meter.reset()?;
        let start = Instant::now();
        let pid = spawn(benchmark, pin)?.id();
        observer.attach(pid);

        let (stop, stopped) = mpsc::channel::<()>();
        let duration = thread::scope(|scope| -> Result<f64> {
            let (meter, observer) = (&mut *meter, &mut observer);
            // Polling catches counter wraps and child processes that end early. The update after
            // the loop covers the time since the last poll.
            let poller = scope.spawn(move || {
                while stopped.recv_timeout(POLL_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                    observer.sample();
                    meter.update()?;
                }
                meter.update()?;
                observer.sample();
                Ok(())
            });
            let exited = child::wait_for_exit(pid);
            let duration = start.elapsed().as_secs_f64();
            drop(stop);
            let polled: Result<()> = poller.join().expect("polling thread panicked");
            exited.and(polled).map(|()| duration)
        })?;

        let (status, usage) = child::reap(pid)?;
        if !status.success() {
            bail!("benchmark command failed ({status}), so its energy was not recorded");
        }

        let threads = observer.threads();
        if pin && threads > 1 {
            let warning = "The benchmark has several threads but is pinned to one CPU, so they \
                           cannot run in parallel; use --no-affinity if they should";
            if !self.warnings.iter().any(|w| w == warning) {
                self.warnings.push(warning.into());
            }
        }

        let mut resources = Resources {
            user_s: child::seconds(usage.ru_utime),
            system_s: child::seconds(usage.ru_stime),
            context_switches: (usage.ru_nvcsw + usage.ru_nivcsw) as u64,
            ..Default::default()
        };
        let process = observer
            .finish(&usage, &mut resources)
            .filter(|_| self.meter.process);
        let energy = self.meter.energy(process.as_ref());
        Ok(Measurement {
            iteration: 0,
            duration_s: duration,
            power: Power {
                pkg_avg_watts: energy.pkg_joules.map(|j| j / duration),
                gpu_avg_watts: energy.gpu_joules.map(|j| j / duration),
            },
            energy,
            resources: Some(resources),
            process_coverage: process.map(|p| p.coverage),
        })
    }
}

// ── Meter ─────────────────────────────────────────────────────

struct Meter {
    readers: Vec<DomainReader>,
    gpu: Option<GpuTracker>,
    process: bool,
}

impl Meter {
    fn domains(&self) -> Vec<String> {
        let gpu = self.gpu.iter().map(|_| "gpu");
        self.readers
            .iter()
            .map(|r| r.domain)
            .chain(gpu)
            .chain(self.process.then_some(PROCESS))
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

    fn energy(&self, process: Option<&ProcessEnergy>) -> Energy {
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
            process_joules: process.map(|p| p.joules),
            total_joules: None,
        };
        energy.total_joules = total_joules(&energy);
        energy
    }
}

/// Add up the domains without counting any energy twice: pp0 is part of pkg, and psys covers
/// the whole platform including pkg and dram. `None` if no energy was measured.
fn total_joules(e: &Energy) -> Option<f64> {
    let cpu_and_memory = match e.pkg_joules.or(e.pp0_joules) {
        Some(cpu) => Some(cpu + e.dram_joules.unwrap_or(0.0)),
        None => e.psys_joules.or(e.dram_joules).or(e.process_joules),
    };
    match (cpu_and_memory, e.gpu_joules) {
        (None, None) => None,
        (rest, gpu) => Some(rest.unwrap_or(0.0) + gpu.unwrap_or(0.0)),
    }
}

// ── Starting the Benchmark ────────────────────────────────────

/// Start the benchmark with its stdout sent to our stderr, which keeps our stdout clean for JSON.
fn spawn(benchmark: &Benchmark, pin: bool) -> Result<Child> {
    let (program, args) = benchmark
        .command
        .split_first()
        .context("no command given")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::inherit());
    if let Some(dir) = &benchmark.dir {
        command.current_dir(dir);
    }
    spawn_on_cpu(&mut command, pin).with_context(|| match &benchmark.dir {
        Some(dir) => format!("cannot run '{program}' in {}", dir.display()),
        None => format!("cannot run '{program}'"),
    })
}

/// macOS does not let programs choose a CPU.
#[cfg(not(target_os = "linux"))]
fn spawn_on_cpu(command: &mut Command, _pin: bool) -> Result<Child> {
    Ok(command.spawn()?)
}

#[cfg(target_os = "linux")]
fn spawn_on_cpu(command: &mut Command, pin: bool) -> Result<Child> {
    // The child inherits this thread's affinity, so it is pinned from its first instruction.
    let original = if pin { pin_to_one_cpu() } else { None };
    let child = command.spawn();
    if let Some(set) = original {
        sched_setaffinity(Pid::from_raw(0), &set)?;
    }
    Ok(child?)
}

/// Pin this thread to the middle CPU it may use, and return the previous affinity.
#[cfg(target_os = "linux")]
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
    let primary = metrics::primary(measurements);
    let values = primary.values(measurements);
    let ordered = sorted(values.iter().copied());
    let middle = normalizer::median(&ordered);
    let p5 = normalizer::percentile(&ordered, 5);
    let p95 = normalizer::percentile(&ordered, 95);
    let noise = normalizer::noise_pct(middle, p5, p95);
    let has_energy = primary.key == "energy";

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
    if has_energy && middle <= 0.0 {
        warnings.push("The energy counters did not advance during the benchmark".into());
    }
    let coverage = measurements
        .iter()
        .filter_map(|m| m.process_coverage)
        .fold(1.0, f64::min);
    let complete = coverage >= ProcessEnergy::MIN_COVERAGE;
    if !complete {
        warnings.push(format!(
            "Only {:.0}% of the CPU time is covered by the energy reading, because macOS does not \
             report the energy of child processes that end within milliseconds; measure the \
             program itself instead of a script that starts it",
            coverage * 100.0
        ));
    }
    if noise > MAX_NOISE_PCT {
        warnings.push(format!(
            "High measurement noise: {noise:.1}% (threshold: {MAX_NOISE_PCT}%)"
        ));
    }
    for i in stats::outliers(&values) {
        warnings.push(format!(
            "Run {} is an outlier: {} instead of about {}",
            i + 1,
            primary.format(values[i]),
            primary.format(middle)
        ));
    }

    Summary {
        median_total_joules: has_energy.then_some(middle),
        p5_total_joules: has_energy.then_some(p5),
        p95_total_joules: has_energy.then_some(p95),
        median_pkg_watts,
        ees,
        medians: METRICS
            .iter()
            .filter_map(|m| {
                let value = median(m.values(measurements).into_iter())?;
                Some((m.key.to_string(), value))
            })
            .collect(),
        noise_pct: noise,
        valid: noise <= MAX_NOISE_PCT && complete && (middle > 0.0 || !has_energy),
        warnings,
    }
}

// ── Host Info ─────────────────────────────────────────────────

fn build_host_info(rapl: &Rapl, meter: &Meter, config: &RunConfig) -> HostInfo {
    let mut sys = sysinfo::System::new_with_specifics(
        sysinfo::RefreshKind::nothing()
            .with_cpu(sysinfo::CpuRefreshKind::nothing().with_cpu_usage()),
    );
    // CPU use is the difference between two readings.
    thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(300)));
    sys.refresh_cpu_usage();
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
        background_cpu_pct: Some(sys.global_cpu_usage() as f64),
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
            process_joules: None,
            total_joules: None,
        }
    }

    #[test]
    fn test_total_counts_no_energy_twice() {
        let (a, b, c, d) = (Some(100.0), Some(60.0), Some(10.0), Some(150.0));
        assert_eq!(total_joules(&energy(a, b, c, d)), Some(111.0));
        assert_eq!(total_joules(&energy(None, b, None, None)), Some(61.0));
        assert_eq!(total_joules(&energy(None, None, c, d)), Some(151.0));
        assert_eq!(total_joules(&energy(None, None, c, None)), Some(11.0));
    }

    #[test]
    fn test_count_sockets() {
        let two = "physical id\t: 0\nphysical id\t: 0\nphysical id\t: 1\n";
        assert_eq!(count_sockets(two), 2);
        assert_eq!(count_sockets(""), 1);
    }
}
