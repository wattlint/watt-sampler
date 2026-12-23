//! What is recorded about a run besides its energy, and how to print it.

use crate::runner::Measurement;
use serde::{Deserialize, Serialize};

/// Resources used by the benchmark and the child processes it waited for. `None` means that the
/// system does not report the value.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Resources {
    pub user_s: f64,
    pub system_s: f64,
    /// Resident memory of the largest single process.
    pub peak_memory_bytes: u64,
    pub disk_read_bytes: Option<u64>,
    pub disk_written_bytes: Option<u64>,
    pub context_switches: u64,
    /// How often the benchmark woke up an idle CPU (macOS only).
    pub wakeups: Option<u64>,
    /// Instructions and cycles: user mode only on Linux, user and kernel mode on macOS.
    pub instructions: Option<u64>,
    pub cycles: Option<u64>,
}

impl Resources {
    pub fn cpu_s(&self) -> f64 {
        self.user_s + self.system_s
    }
}

/// Energy of the benchmark's processes, and the share of their CPU time that it covers.
pub struct ProcessEnergy {
    pub joules: f64,
    pub coverage: f64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl ProcessEnergy {
    /// Below this share of the CPU time, the per-process values are too incomplete to use.
    pub const MIN_COVERAGE: f64 = 0.95;
}

pub struct Metric {
    pub key: &'static str,
    pub title: &'static str,
    unit: Unit,
    /// Whether less is better, which is what `diff --metric` needs.
    pub less_is_better: bool,
    pub get: fn(&Measurement) -> Option<f64>,
}

enum Unit {
    Joules,
    Seconds,
    Bytes,
    Cores,
    Count,
}

const fn metric(
    key: &'static str,
    title: &'static str,
    unit: Unit,
    get: fn(&Measurement) -> Option<f64>,
) -> Metric {
    Metric {
        key,
        title,
        less_is_better: !matches!(unit, Unit::Cores),
        unit,
        get,
    }
}

pub const METRICS: &[Metric] = &[
    metric("energy", "Energy", Unit::Joules, |m| m.energy.total_joules),
    metric("duration", "Duration", Unit::Seconds, |m| {
        Some(m.duration_s)
    }),
    metric("cpu_time", "CPU time", Unit::Seconds, |m| {
        m.resources.as_ref().map(Resources::cpu_s)
    }),
    metric("busy_cores", "Busy cores", Unit::Cores, |m| {
        let r = m.resources.as_ref()?;
        (m.duration_s > 0.0).then(|| r.cpu_s() / m.duration_s)
    }),
    metric("instructions", "Instructions", Unit::Count, |m| {
        count(m, |r| r.instructions)
    }),
    metric("cycles", "CPU cycles", Unit::Count, |m| {
        count(m, |r| r.cycles)
    }),
    metric("peak_memory", "Peak memory", Unit::Bytes, |m| {
        count(m, |r| Some(r.peak_memory_bytes))
    }),
    metric("disk_read", "Disk reads", Unit::Bytes, |m| {
        count(m, |r| r.disk_read_bytes)
    }),
    metric("disk_written", "Disk writes", Unit::Bytes, |m| {
        count(m, |r| r.disk_written_bytes)
    }),
    metric("context_switches", "Context switches", Unit::Count, |m| {
        count(m, |r| Some(r.context_switches))
    }),
    metric("wakeups", "CPU wakeups", Unit::Count, |m| {
        count(m, |r| r.wakeups)
    }),
];

fn count(m: &Measurement, get: fn(&Resources) -> Option<u64>) -> Option<f64> {
    m.resources.as_ref().and_then(get).map(|n| n as f64)
}

pub fn find(key: &str) -> Option<&'static Metric> {
    METRICS.iter().find(|m| m.key == key)
}

/// The metric that decides whether a run is steady: energy, or CPU time if energy was not measured.
pub fn primary(measurements: &[Measurement]) -> &'static Metric {
    let key = if measurements.iter().all(|m| m.energy.total_joules.is_some()) {
        "energy"
    } else {
        "cpu_time"
    };
    find(key).expect("the metric is in the table")
}

impl Metric {
    pub fn values(&self, measurements: &[Measurement]) -> Vec<f64> {
        measurements.iter().filter_map(self.get).collect()
    }

    pub fn format(&self, value: f64) -> String {
        const PREFIXES: [(f64, &str); 4] = [(1e9, "G"), (1e6, "M"), (1e3, "k"), (1.0, "")];
        let scaled = |unit: &str| {
            let (scale, prefix) = PREFIXES
                .into_iter()
                .find(|(scale, _)| value.abs() >= *scale)
                .unwrap_or((1.0, ""));
            let digits = if scale == 1.0 { 0 } else { 1 };
            format!("{:.digits$} {prefix}{unit}", value / scale)
                .trim_end()
                .to_string()
        };
        match self.unit {
            Unit::Joules => joules(value),
            Unit::Seconds if value < 1.0 => format!("{:.1} ms", value * 1e3),
            Unit::Seconds => format!("{value:.2} s"),
            Unit::Cores => format!("{value:.2}"),
            Unit::Bytes => scaled("B"),
            Unit::Count => scaled(""),
        }
    }
}

pub fn joules(value: f64) -> String {
    if value.abs() >= 1.0 {
        format!("{value:.1} J")
    } else {
        format!("{:.1} mJ", value * 1e3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format() {
        let show = |key, value| find(key).unwrap().format(value);
        assert_eq!(show("energy", 12.34), "12.3 J");
        assert_eq!(show("energy", 0.0042), "4.2 mJ");
        assert_eq!(show("duration", 0.25), "250.0 ms");
        assert_eq!(show("peak_memory", 25_300_000.0), "25.3 MB");
        assert_eq!(show("instructions", 7_512_000_000.0), "7.5 G");
        assert_eq!(show("context_switches", 12.0), "12");
        assert_eq!(show("busy_cores", 3.456), "3.46");
    }
}
