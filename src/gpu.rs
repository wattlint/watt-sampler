use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuInfo {
    pub index: u32,
    pub name: String,
    pub tdp_watts: Option<u32>,
}

/// Samples GPU power and integrates it over time.
pub struct GpuTracker {
    source: GpuSource,
    samples: Vec<(Instant, f64)>, // milliwatts
}

enum GpuSource {
    Nvidia {
        nvml: Box<nvml_wrapper::Nvml>,
        device_count: u32,
    },
    Amd {
        hwmon_paths: Vec<String>,
    },
}

impl GpuTracker {
    /// Returns `None` if there is no GPU whose power can be read.
    pub fn new(sysfs: &Path) -> Option<Self> {
        let mut tracker = Self::try_nvidia().or_else(|| Self::try_amd(sysfs))?;
        tracker.sample().ok()?;
        Some(tracker)
    }

    /// Start a new measurement.
    pub fn reset(&mut self) -> Result<()> {
        self.samples.clear();
        self.sample()
    }

    fn try_nvidia() -> Option<Self> {
        let nvml = nvml_wrapper::Nvml::init().ok()?;
        let device_count = nvml.device_count().ok()?;
        if device_count == 0 {
            return None;
        }
        Some(Self {
            source: GpuSource::Nvidia {
                nvml: Box::new(nvml),
                device_count,
            },
            samples: Vec::new(),
        })
    }

    fn try_amd(sysfs: &Path) -> Option<Self> {
        let paths = find_amd_hwmon_power_paths(sysfs);
        if paths.is_empty() {
            return None;
        }
        Some(Self {
            source: GpuSource::Amd { hwmon_paths: paths },
            samples: Vec::new(),
        })
    }

    /// Record the current power draw, summed over all GPUs.
    pub fn sample(&mut self) -> Result<()> {
        let mut total_mw = 0.0;
        match &self.source {
            GpuSource::Nvidia { nvml, device_count } => {
                for i in 0..*device_count {
                    total_mw += nvml.device_by_index(i)?.power_usage()? as f64;
                }
            }
            GpuSource::Amd { hwmon_paths } => {
                for path in hwmon_paths {
                    let uw: f64 = fs::read_to_string(path)?.trim().parse()?;
                    total_mw += uw / 1000.0;
                }
            }
        }
        self.samples.push((Instant::now(), total_mw));
        Ok(())
    }

    /// Energy in joules between the first and the last sample.
    pub fn total_joules(&self) -> f64 {
        integrate_joules(&self.samples)
    }
}

/// Trapezoidal integration, so uneven gaps between samples are weighted correctly.
fn integrate_joules(samples: &[(Instant, f64)]) -> f64 {
    samples
        .windows(2)
        .map(|w| (w[0].1 + w[1].1) / 2.0 / 1000.0 * (w[1].0 - w[0].0).as_secs_f64())
        .sum()
}

/// Detect available GPUs and return their info.
pub fn detect_gpus(sysfs: &Path) -> Vec<GpuInfo> {
    let mut gpus = Vec::new();

    if let Ok(nvml) = nvml_wrapper::Nvml::init() {
        if let Ok(count) = nvml.device_count() {
            for i in 0..count {
                if let Ok(device) = nvml.device_by_index(i) {
                    let name = device
                        .name()
                        .unwrap_or_else(|_| format!("NVIDIA GPU {}", i));
                    gpus.push(GpuInfo {
                        index: i,
                        name,
                        tdp_watts: None,
                    });
                }
            }
        }
    }

    if gpus.is_empty() {
        let hwmon_paths = find_amd_hwmon_power_paths(sysfs);
        if !hwmon_paths.is_empty() {
            gpus.push(GpuInfo {
                index: 0,
                name: "AMD GPU".to_string(),
                tdp_watts: None,
            });
        }
    }

    gpus
}

fn find_amd_hwmon_power_paths(sysfs: &Path) -> Vec<String> {
    let drm = sysfs.join("class/drm");
    let mut paths = Vec::new();

    if let Ok(entries) = fs::read_dir(drm) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.starts_with("card") || name_str.contains('-') {
                continue;
            }

            let hwmon_dir = entry.path().join("device/hwmon");
            if let Ok(hwmon_entries) = fs::read_dir(&hwmon_dir) {
                for hwmon in hwmon_entries.filter_map(|e| e.ok()) {
                    // Some amdgpu devices provide only one of the two.
                    let power = ["power1_average", "power1_input"]
                        .iter()
                        .map(|f| hwmon.path().join(f))
                        .find(|p| p.exists());
                    if let Some(power) = power {
                        // Verify it's AMD (vendor check)
                        let vendor_path = entry.path().join("device/vendor");
                        let is_amd = fs::read_to_string(&vendor_path)
                            .map(|v| v.trim() == "0x1002")
                            .unwrap_or(false);
                        if is_amd {
                            paths.push(power.to_string_lossy().to_string());
                        }
                    }
                }
            }
        }
    }
    paths.sort();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_integration_weights_uneven_gaps() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        // 10 W for 100 ms, then 30 W for 900 ms, joined by an instant step.
        let samples = [
            (at(0), 10_000.0),
            (at(100), 10_000.0),
            (at(100), 30_000.0),
            (at(1000), 30_000.0),
        ];
        assert!((integrate_joules(&samples) - 28.0).abs() < 1e-9);
        assert_eq!(integrate_joules(&samples[..1]), 0.0);
    }
}
