use crate::metrics::{Metric, ProcessEnergy, METRICS};
use crate::runner::{Measurement, RunResult};
use crate::{metrics, normalizer, stats};
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
pub struct DiffResult {
    /// The metric that decides about a regression.
    pub metric: &'static str,
    #[serde(flatten)]
    pub change: Delta,
    pub threshold_pct: f64,
    pub verdict: Verdict,
    pub regression: bool,
    /// `None` if energy was not measured.
    pub baseline_joules: Option<f64>,
    pub current_joules: Option<f64>,
    pub delta_joules: Option<f64>,
    pub domains: BTreeMap<&'static str, Delta>,
    pub metrics: BTreeMap<&'static str, Delta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Above the threshold, and not explained by noise.
    Regression,
    /// Above the threshold, but the runs scatter too much to tell.
    Inconclusive,
    WithinThreshold,
    /// Lower, and not explained by noise.
    Improvement,
}

/// Change between two medians.
#[derive(Debug, Clone, Serialize)]
pub struct Delta {
    pub baseline: f64,
    pub current: f64,
    pub delta: f64,
    /// `None` if the baseline is 0.
    pub delta_pct: Option<f64>,
    /// 95% confidence interval of `delta_pct`.
    pub ci95_pct: Option<[f64; 2]>,
    /// Mann-Whitney U test. `None` with fewer than 4 runs each.
    pub p_value: Option<f64>,
}

impl Delta {
    fn new(before: &[f64], after: &[f64]) -> Option<Self> {
        let (baseline, current) = (median(before)?, median(after)?);
        Some(Self {
            baseline,
            current,
            delta: current - baseline,
            delta_pct: (baseline != 0.0).then_some((current - baseline) / baseline * 100.0),
            ci95_pct: stats::change_interval_pct(before, after),
            p_value: stats::p_value(before, after),
        })
    }

    /// Whether the change is larger than noise explains, or `None` if there are too few runs.
    pub fn significant(&self) -> Option<bool> {
        self.p_value.map(|p| p < stats::ALPHA)
    }
}

/// Compare baseline and current measurements. Fails if they are not comparable.
///
/// `metric` decides about a regression. By default it is energy, or CPU time if energy was not
/// measured.
pub fn diff(
    baseline: &RunResult,
    current: &RunResult,
    threshold_pct: f64,
    metric: Option<&'static Metric>,
) -> Result<DiffResult> {
    let (b, c) = (&baseline.benchmark, &current.benchmark);
    if b.domains_measured != c.domains_measured {
        let list = |domains: &[String]| match domains {
            [] => "none".to_string(),
            some => some.join(","),
        };
        bail!(
            "the runs measured different domains ({} and {}), so their totals cannot be compared",
            list(&b.domains_measured),
            list(&c.domains_measured)
        );
    }
    let (before, after) = (&baseline.measurements, &current.measurements);
    let metric = metric.unwrap_or_else(|| metrics::primary(before));

    for (name, runs) in [("baseline", before), ("current", after)] {
        let values = metric.values(runs);
        if values.len() != runs.len() || !median(&values).is_some_and(|m| m > 0.0) {
            bail!("the {name} run contains no {} reading", metric.key);
        }
        let covered = |m: &Measurement| m.process_coverage.unwrap_or(1.0);
        if metric.key == "energy"
            && runs
                .iter()
                .any(|m| covered(m) < ProcessEnergy::MIN_COVERAGE)
        {
            bail!(
                "the energy of the {name} run is incomplete, because macOS does not report the \
                 energy of child processes that end within milliseconds; measure the program itself, \
                 or use --metric cpu_time"
            );
        }
    }

    type Extractor = fn(&Measurement) -> Option<f64>;
    let domain_extractors: [(&str, Extractor); 6] = [
        ("pkg", |m| m.energy.pkg_joules),
        ("pp0", |m| m.energy.pp0_joules),
        ("dram", |m| m.energy.dram_joules),
        ("psys", |m| m.energy.psys_joules),
        ("gpu", |m| m.energy.gpu_joules),
        ("process", |m| m.energy.process_joules),
    ];
    let delta = |get: Extractor| {
        let values = |runs: &[Measurement]| runs.iter().filter_map(get).collect::<Vec<_>>();
        Delta::new(&values(before), &values(after))
    };
    let domains = domain_extractors
        .into_iter()
        .filter_map(|(name, get)| Some((name, delta(get)?)))
        .collect();
    let metrics: BTreeMap<_, _> = METRICS
        .iter()
        .filter_map(|m| Some((m.key, delta(m.get)?)))
        .collect();

    let change = metrics[metric.key].clone();
    let delta_pct = change.delta_pct.unwrap_or(0.0);
    let verdict = match change.significant() {
        // Too few runs to judge the noise: only the threshold decides.
        None | Some(true) if delta_pct > threshold_pct => Verdict::Regression,
        Some(false) if delta_pct > threshold_pct => Verdict::Inconclusive,
        Some(true) if delta_pct < 0.0 => Verdict::Improvement,
        _ => Verdict::WithinThreshold,
    };
    let energy = metrics.get("energy");
    Ok(DiffResult {
        metric: metric.key,
        threshold_pct,
        verdict,
        regression: verdict == Verdict::Regression,
        baseline_joules: energy.map(|e| e.baseline),
        current_joules: energy.map(|e| e.current),
        delta_joules: energy.map(|e| e.delta),
        change,
        domains,
        metrics,
    })
}

fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    (!sorted.is_empty()).then(|| normalizer::median(&sorted))
}
