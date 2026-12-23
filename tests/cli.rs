//! Runs the binary against a fake sysfs tree whose counters advance at a known, constant power.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// max_energy_range_uj of a typical Intel package zone.
const RANGE_UJ: u64 = 262_143_328_850;

/// Timing is only accurate if the tests do not compete for the CPU.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

struct FakeSysfs {
    root: PathBuf,
    stop: Arc<AtomicBool>,
    writers: Vec<JoinHandle<()>>,
}

impl FakeSysfs {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        // In memory, because a stalled disk would stop the counters.
        let shm = Path::new("/dev/shm");
        let base = if shm.is_dir() {
            shm.to_path_buf()
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("watt-sampler-{}-{id}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            stop: Arc::default(),
            writers: Vec::new(),
        }
    }

    fn write(&self, path: &str, content: &str) -> PathBuf {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn zone(self, id: &str, name: &str, watts: u64) -> Self {
        self.zone_from(id, name, watts, 1_000_000)
    }

    fn zone_from(self, id: &str, name: &str, watts: u64, start_uj: u64) -> Self {
        let dir = format!("class/powercap/intel-rapl:{id}");
        self.write(&format!("{dir}/name"), name);
        self.write(&format!("{dir}/max_energy_range_uj"), &RANGE_UJ.to_string());
        self.counter(&format!("{dir}/energy_uj"), watts, start_uj)
    }

    fn counter(mut self, path: &str, watts: u64, start_uj: u64) -> Self {
        let path = self.write(path, &start_uj.to_string());
        let stop = self.stop.clone();
        self.writers.push(thread::spawn(move || {
            let start = Instant::now();
            let tmp = path.with_extension("tmp");
            while !stop.load(Ordering::Relaxed) {
                let uj = start_uj + start.elapsed().as_micros() as u64 * watts;
                // Rename so that a reader never sees a half-written value.
                fs::write(&tmp, (uj % RANGE_UJ).to_string()).unwrap();
                fs::rename(&tmp, &path).unwrap();
                thread::sleep(Duration::from_millis(1));
            }
        }));
        self
    }

    fn sampler(&self, args: &[&str]) -> Output {
        sampler(&self.root, args)
    }

    fn measure(&self, domains: &str, seconds: &str) -> Value {
        let out = self.sampler(&[
            "run",
            "--iterations",
            "3",
            "--warmup",
            "0",
            "--force",
            "--domains",
            domains,
            "--",
            "sleep",
            seconds,
        ]);
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for FakeSysfs {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for w in self.writers.drain(..) {
            let _ = w.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sampler(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_watt-sampler"))
        .arg("--sysfs-root")
        .arg(root)
        .args(args)
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Average power over the run, from the median total energy and median duration.
fn watts(result: &Value) -> f64 {
    let mut durations: Vec<f64> = result["measurements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["duration_s"].as_f64().unwrap())
        .collect();
    durations.sort_by(f64::total_cmp);
    result["summary"]["median_total_joules"].as_f64().unwrap() / durations[durations.len() / 2]
}

fn assert_watts(result: &Value, expected: f64) {
    let got = watts(result);
    assert!(
        (got - expected).abs() < expected * 0.15,
        "expected about {expected} W, got {got:.2} W"
    );
}

#[test]
fn measures_known_power_for_short_and_long_commands() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    for seconds in ["0.05", "0.15", "0.35"] {
        assert_watts(&sys.measure("pkg", seconds), 10.0);
    }
}

#[test]
fn handles_counter_wrap() {
    let _guard = serial();
    // Wraps about 0.2 s after the counter starts.
    let sys = FakeSysfs::new().zone_from("0", "package-0", 10, RANGE_UJ - 2_000_000);
    let out = sys.measure("pkg", "0.4");
    assert_watts(&out, 10.0);
    for m in out["measurements"].as_array().unwrap() {
        assert!(m["energy"]["total_joules"].as_f64().unwrap() < 10.0);
    }
}

#[test]
fn sums_sockets_and_identifies_zones_by_name() {
    let _guard = serial();
    let sys = FakeSysfs::new()
        .zone("0", "package-0", 10)
        .zone("0:0", "dram", 3)
        .zone("1", "package-1", 20)
        .zone("2", "psys", 100);
    assert_watts(&sys.measure("pkg", "0.2"), 30.0);
    assert_watts(&sys.measure("pkg,dram", "0.2"), 33.0);
    assert_watts(&sys.measure("psys", "0.2"), 100.0);
}

#[test]
fn amd_package_energy_comes_from_the_socket_counter() {
    let _guard = serial();
    let sys = FakeSysfs::new();
    sys.write("class/hwmon/hwmon3/name", "amd_energy\n");
    sys.write("class/hwmon/hwmon3/energy1_label", "Ecore000\n");
    sys.write("class/hwmon/hwmon3/energy2_label", "Esocket0\n");
    let sys = sys
        .counter("class/hwmon/hwmon3/energy1_input", 2, 0)
        .counter("class/hwmon/hwmon3/energy2_input", 40, 0);
    let out = sys.measure("pkg", "0.2");
    assert_eq!(out["host"]["rapl_method"], "amd_energy");
    assert_watts(&out, 40.0);
}

#[test]
fn tdp_prefers_rated_power_over_configured_limit() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    let dir = "class/powercap/intel-rapl:0";
    sys.write(&format!("{dir}/constraint_0_power_limit_uw"), "4095000000");
    sys.write(&format!("{dir}/constraint_0_max_power_uw"), "125000000");
    let out = sys.measure("pkg", "0.1");
    assert_eq!(out["host"]["cpu_tdp_watts"], 125.0);
}

#[test]
fn missing_counters_are_an_error_not_zero_joules() {
    let _guard = serial();
    let sys = FakeSysfs::new();
    let out = sys.sampler(&["run", "--domains", "pkg", "--", "true"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(stderr(&out).contains("no energy counters available"));

    let out = sys.sampler(&["check-hardware"]);
    let info: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["rapl_method"], "none");
}

#[test]
fn stuck_counter_is_not_valid() {
    let _guard = serial();
    let sys = FakeSysfs::new();
    sys.write("class/powercap/intel-rapl:0/name", "package-0");
    sys.write("class/powercap/intel-rapl:0/energy_uj", "5");
    let out = sys.sampler(&["run", "--domains", "pkg", "--", "true"]);
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["summary"]["valid"], false);
}

#[test]
fn failing_benchmark_is_an_error() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    let out = sys.sampler(&["run", "--domains", "pkg", "--", "false"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(stderr(&out).contains("benchmark command failed"));
}

#[test]
fn rejects_bad_arguments() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    for args in [
        &["run", "--domains", "pgk", "--", "true"][..],
        &["run", "--iterations", "0", "--", "true"][..],
        &["run", "--output", "xml", "--", "true"][..],
        &["run"][..],
    ] {
        assert_eq!(sys.sampler(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn stdout_holds_only_json() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    let out = sys.sampler(&[
        "run",
        "--force",
        "--iterations",
        "1",
        "--domains",
        "pkg",
        "--",
        "echo",
        "from-child",
    ]);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["schema_version"], "1");
    assert_eq!(result["benchmark"]["command"], "echo from-child");
    assert_eq!(result["benchmark"]["domains_measured"][0], "pkg");
    assert!(stderr(&out).contains("from-child"));
}

#[test]
fn pins_by_default_only() {
    let _guard = serial();
    let sys = FakeSysfs::new().zone("0", "package-0", 10);
    let nproc = |extra: &[&str]| {
        let mut args = vec!["run", "--force", "--iterations", "1", "--warmup", "0"];
        args.extend(["--domains", "pkg"]);
        args.extend(extra);
        args.extend(["--", "nproc"]);
        stderr(&sys.sampler(&args))
            .lines()
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(nproc(&[]), "1");
    assert_eq!(
        nproc(&["--no-affinity"]),
        thread::available_parallelism().unwrap().to_string()
    );
}

#[test]
fn diff_detects_regressions_and_refuses_unlike_runs() {
    let _guard = serial();
    let low = FakeSysfs::new()
        .zone("0", "package-0", 10)
        .zone("0:0", "dram", 3);
    let high = FakeSysfs::new().zone("0", "package-0", 20);
    let save = |sys: &FakeSysfs, name: &str, domains: &str| {
        let json = sys.measure(domains, "0.2").to_string();
        sys.write(name, &json).to_str().unwrap().to_string()
    };
    let base = save(&low, "base.json", "pkg");
    let with_dram = save(&low, "dram.json", "pkg,dram");
    let worse = save(&high, "worse.json", "pkg");
    let diff = |current: &str, threshold: &str| {
        low.sampler(&[
            "diff",
            "--baseline",
            &base,
            "--current",
            current,
            "--threshold",
            threshold,
            "--fail",
            "--output",
            "json",
        ])
    };

    let out = diff(&worse, "10");
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["regression"], true);
    assert!((result["delta_pct"].as_f64().unwrap() - 100.0).abs() < 30.0);

    assert_eq!(diff(&worse, "200").status.code(), Some(0));
    assert_eq!(diff(&base, "10").status.code(), Some(0));

    let out = diff(&with_dram, "10");
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("different domains"));
}

/// `tests/data/run.json` is a run of `sleep 2` against a simulated 10 W counter.
const SAVED_RUN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/run.json");

fn carbon(args: &[&str]) -> Output {
    let mut all = vec!["carbon", "--input", SAVED_RUN];
    all.extend(args);
    sampler(Path::new("/nonexistent"), &all)
}

#[test]
fn carbon_follows_the_sci_formula() {
    let run: Value = serde_json::from_str(&fs::read_to_string(SAVED_RUN).unwrap()).unwrap();
    let kwh = run["summary"]["median_total_joules"].as_f64().unwrap() / 3.6e6;

    let out = carbon(&[
        "--grid-intensity",
        "400",
        "--embodied",
        "1000000",
        "--lifespan-years",
        "5",
        "--resource-share",
        "0.5",
        "--functional-unit",
        "request",
        "--units-per-run",
        "100",
        "--output",
        "json",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    let close = |key: &str, expected: f64| {
        let got = r[key].as_f64().unwrap();
        assert!(
            (got / expected - 1.0).abs() < 1e-9,
            "{key}: {got} {expected}"
        );
    };
    let operational = kwh * 400.0;
    let duration = r["duration_s"].as_f64().unwrap();
    assert!((duration - 2.0).abs() < 0.1);
    let embodied = 1e6 * duration / (5.0 * 365.0 * 86400.0) * 0.5;
    close("operational_gco2eq", operational);
    close("embodied_gco2eq", embodied);
    close("sci_gco2eq_per_unit", (operational + embodied) / 100.0);
}

#[test]
fn carbon_gives_no_sci_score_without_embodied_emissions() {
    let out = carbon(&["--grid-intensity", "400", "--output", "json"]);
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(r["operational_gco2eq"].as_f64().unwrap() > 0.0);
    assert!(r["embodied_gco2eq"].is_null() && r["sci_gco2eq_per_unit"].is_null());

    let human = carbon(&["--grid-intensity", "400"]);
    assert!(String::from_utf8_lossy(&human.stdout).contains("No SCI score"));
}

#[test]
fn carbon_rejects_missing_or_impossible_inputs() {
    for args in [
        &[][..],
        &["--grid-intensity", "-1"],
        &["--grid-intensity", "NaN"],
        &["--grid-intensity", "400", "--lifespan-years", "0"],
        &["--grid-intensity", "400", "--resource-share", "1.5"],
        &["--grid-intensity", "400", "--units-per-run", "0"],
        &["--grid-intensity", "400", "--functional-unit", "a: b"],
    ] {
        let out = carbon(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty());
    }
}
