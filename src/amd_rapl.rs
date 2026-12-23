use crate::rapl::Zone;
use std::fs;
use std::path::Path;

/// Counters of the amd_energy hwmon driver (Linux 5.8 to 5.12, or out of tree).
///
/// It exposes one `Ecore` counter per core followed by one `Esocket` counter per socket, so the
/// label is needed to tell them apart. The driver extends them to 64 bits, so they do not wrap.
pub fn zones(sysfs: &Path) -> Vec<Zone> {
    let Ok(devices) = fs::read_dir(sysfs.join("class/hwmon")) else {
        return Vec::new();
    };
    let mut zones: Vec<Zone> = devices
        .filter_map(|d| d.ok())
        .filter(|d| {
            fs::read_to_string(d.path().join("name")).is_ok_and(|n| n.trim() == "amd_energy")
        })
        .filter_map(|d| fs::read_dir(d.path()).ok())
        .flatten()
        .filter_map(|f| f.ok())
        .filter_map(|f| {
            let file = f.file_name().to_string_lossy().to_string();
            let sensor = file.strip_prefix("energy")?.strip_suffix("_label")?;
            let label = fs::read_to_string(f.path()).ok()?;
            let domain = if label.starts_with("Esocket") {
                "pkg"
            } else if label.starts_with("Ecore") {
                "pp0"
            } else {
                return None;
            };
            Some(Zone {
                domain,
                energy_path: f.path().with_file_name(format!("energy{sensor}_input")),
                max_range_uj: None,
            })
        })
        .collect();
    zones.sort_by(|a, b| a.energy_path.cmp(&b.energy_path));
    zones
}
