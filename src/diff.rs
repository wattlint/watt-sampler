use crate::runner::{Measurement, RunResult};
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct DiffResult {
    pub baseline_joules: f64,
    pub current_joules: f64,
    pub delta_joules: f64,
    pub delta_pct: f64,
    pub threshold_pct: f64,
    pub regression: bool,
    pub domains: BTreeMap<String, DomainDelta>,
}

#[derive(Debug, Serialize)]
pub struct DomainDelta {
    pub baseline: f64,
    pub current: f64,
    pub delta: f64,
    pub delta_pct: f64,
}

/// Compare baseline and current measurements. Fails if they are not comparable.
pub fn diff(baseline: &RunResult, current: &RunResult, threshold_pct: f64) -> Result<DiffResult> {
    let (b, c) = (&baseline.benchmark, &current.benchmark);
    if b.domains_measured != c.domains_measured {
        bail!(
            "the runs measured different domains ({} and {}), so their totals cannot be compared",
            b.domains_measured.join(","),
            c.domains_measured.join(",")
        );
    }
    for (name, run) in [("baseline", baseline), ("current", current)] {
        if run.summary.median_total_joules <= 0.0 {
            bail!("the {name} run contains no energy reading");
        }
    }

    let baseline_j = baseline.summary.median_total_joules;
    let current_j = current.summary.median_total_joules;
    let delta_j = current_j - baseline_j;
    let delta_pct = safe_pct(delta_j, baseline_j);

    let mut domains = BTreeMap::new();

    type Extractor = fn(&Measurement) -> Option<f64>;
    let domain_extractors: &[(&str, Extractor)] = &[
        ("pkg", |m| m.energy.pkg_joules),
        ("pp0", |m| m.energy.pp0_joules),
        ("dram", |m| m.energy.dram_joules),
        ("psys", |m| m.energy.psys_joules),
        ("gpu", |m| m.energy.gpu_joules),
    ];

    for &(name, extractor) in domain_extractors {
        let b_val = median_of(&baseline.measurements, extractor);
        let c_val = median_of(&current.measurements, extractor);
        if let (Some(bv), Some(cv)) = (b_val, c_val) {
            domains.insert(
                name.to_string(),
                DomainDelta {
                    baseline: bv,
                    current: cv,
                    delta: cv - bv,
                    delta_pct: safe_pct(cv - bv, bv),
                },
            );
        }
    }

    Ok(DiffResult {
        baseline_joules: baseline_j,
        current_joules: current_j,
        delta_joules: delta_j,
        delta_pct,
        threshold_pct,
        regression: delta_pct > threshold_pct,
        domains,
    })
}

fn median_of(measurements: &[Measurement], f: fn(&Measurement) -> Option<f64>) -> Option<f64> {
    let mut vals: Vec<f64> = measurements.iter().filter_map(f).collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    Some(crate::normalizer::median(&vals))
}

fn safe_pct(delta: f64, base: f64) -> f64 {
    if base == 0.0 {
        0.0
    } else {
        delta / base * 100.0
    }
}
