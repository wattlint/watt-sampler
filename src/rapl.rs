use anyhow::{bail, Context, Result};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const DOMAINS: &[&str] = &["pkg", "pp0", "dram", "psys"];

/// One energy counter exposed by the kernel.
#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    pub domain: &'static str,
    pub energy_path: PathBuf,
    /// Value at which the counter wraps. `None` for counters that do not wrap.
    pub max_range_uj: Option<u64>,
}

impl Zone {
    pub fn read_uj(&self) -> Result<u64> {
        let path = self.energy_path.display();
        let text = fs::read_to_string(&self.energy_path).map_err(|e| {
            if e.kind() == ErrorKind::PermissionDenied {
                anyhow::anyhow!(
                    "no permission to read {path}. The kernel makes energy counters \
                     root-only by default: run as root, or grant read access to this file"
                )
            } else {
                anyhow::anyhow!("cannot read {path}: {e}")
            }
        })?;
        text.trim()
            .parse()
            .with_context(|| format!("unexpected value in {path}"))
    }
}

/// The energy counters found on this machine.
pub struct Rapl {
    pub method: &'static str,
    pub zones: Vec<Zone>,
}

impl Rapl {
    /// Find energy counters under `sysfs`, trying powercap and then the amd_energy driver.
    pub fn discover(sysfs: &Path) -> Self {
        for (method, zones) in [
            ("powercap", powercap_zones(sysfs)),
            ("amd_energy", crate::amd_rapl::zones(sysfs)),
        ] {
            if !zones.is_empty() {
                return Self { method, zones };
            }
        }
        Self {
            method: "none",
            zones: Vec::new(),
        }
    }

    /// Domains that have at least one counter, in the order of `DOMAINS`.
    pub fn domains(&self) -> Vec<&'static str> {
        DOMAINS
            .iter()
            .copied()
            .filter(|d| self.zones.iter().any(|z| z.domain == *d))
            .collect()
    }
}

/// Zone numbering differs between machines (`intel-rapl:1` is the second socket on some and
/// psys on others), so zones are identified by their `name` file.
fn powercap_zones(sysfs: &Path) -> Vec<Zone> {
    let Ok(entries) = fs::read_dir(sysfs.join("class/powercap")) else {
        return Vec::new();
    };
    let mut zones: Vec<Zone> = entries
        .filter_map(|e| e.ok())
        // Excludes intel-rapl-mmio:*, a second view of the same package counters.
        .filter(|e| e.file_name().to_string_lossy().starts_with("intel-rapl:"))
        .filter_map(|e| {
            let name = fs::read_to_string(e.path().join("name")).ok()?;
            let domain = match name.trim() {
                n if n.starts_with("package") => "pkg",
                "core" => "pp0",
                "dram" => "dram",
                "psys" => "psys",
                _ => return None,
            };
            Some(Zone {
                domain,
                energy_path: e.path().join("energy_uj"),
                max_range_uj: read_number(&e.path().join("max_energy_range_uj")),
            })
        })
        .collect();
    zones.sort_by(|a, b| a.energy_path.cmp(&b.energy_path));
    zones
}

/// Combined TDP of all CPU packages in watts.
pub fn detect_tdp_watts(rapl: &Rapl) -> Option<f64> {
    let limits: Option<Vec<u64>> = rapl
        .zones
        .iter()
        .filter(|z| z.domain == "pkg")
        .map(|z| {
            let dir = z.energy_path.parent()?;
            // max_power is the rated TDP. power_limit is what firmware or the user configured,
            // so it is only a fallback.
            ["constraint_0_max_power_uw", "constraint_0_power_limit_uw"]
                .iter()
                .filter_map(|f| read_number(&dir.join(f)))
                .find(|&uw| uw > 0)
        })
        .collect();
    limits
        .filter(|l| !l.is_empty())
        .map(|l| l.iter().sum::<u64>() as f64 / 1_000_000.0)
}

fn read_number(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Adds up a counter that may wrap at `max_range_uj`.
struct Accumulator {
    last_raw: u64,
    max_range_uj: Option<u64>,
    total_uj: u64,
}

impl Accumulator {
    fn new(initial_raw: u64, max_range_uj: Option<u64>) -> Self {
        Self {
            last_raw: initial_raw,
            max_range_uj,
            total_uj: 0,
        }
    }

    fn update(&mut self, raw: u64) -> Result<()> {
        self.total_uj += if raw >= self.last_raw {
            raw - self.last_raw
        } else {
            match self.max_range_uj {
                Some(max) if max >= self.last_raw => max - self.last_raw + raw,
                _ => bail!("energy counter went backwards ({} to {raw})", self.last_raw),
            }
        };
        self.last_raw = raw;
        Ok(())
    }
}

/// Measures one domain, summed over all CPU packages.
pub struct DomainReader {
    pub domain: &'static str,
    counters: Vec<(Zone, Accumulator)>,
}

impl DomainReader {
    pub fn new(domain: &'static str, rapl: &Rapl) -> Result<Self> {
        let mut reader = Self {
            domain,
            counters: rapl
                .zones
                .iter()
                .filter(|z| z.domain == domain)
                .map(|z| (z.clone(), Accumulator::new(0, z.max_range_uj)))
                .collect(),
        };
        reader.reset()?;
        Ok(reader)
    }

    /// Start a new measurement at the current counter values.
    pub fn reset(&mut self) -> Result<()> {
        for (zone, acc) in &mut self.counters {
            *acc = Accumulator::new(zone.read_uj()?, zone.max_range_uj);
        }
        Ok(())
    }

    pub fn update(&mut self) -> Result<()> {
        for (zone, acc) in &mut self.counters {
            acc.update(zone.read_uj()?)
                .with_context(|| zone.energy_path.display().to_string())?;
        }
        Ok(())
    }

    pub fn total_joules(&self) -> f64 {
        self.counters.iter().map(|(_, a)| a.total_uj).sum::<u64>() as f64 / 1_000_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // max_energy_range_uj of a typical Intel package zone. It is far above u32::MAX.
    const RANGE: u64 = 262_143_328_850;

    #[test]
    fn test_no_wrap() {
        let mut acc = Accumulator::new(1000, Some(RANGE));
        acc.update(2000).unwrap();
        assert_eq!(acc.total_uj, 1000);
    }

    #[test]
    fn test_wrap_uses_zone_range() {
        let mut acc = Accumulator::new(RANGE - 100, Some(RANGE));
        acc.update(50).unwrap();
        assert_eq!(acc.total_uj, 150);
    }

    #[test]
    fn test_backwards_counter_without_range_is_an_error() {
        assert!(Accumulator::new(100, None).update(50).is_err());
        assert!(Accumulator::new(100, Some(60)).update(50).is_err());
    }
}
