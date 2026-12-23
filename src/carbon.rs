use crate::normalizer::median;
use crate::runner::RunResult;
use anyhow::{bail, Result};
use serde::Serialize;

const JOULES_PER_KWH: f64 = 3_600_000.0;
const SECONDS_PER_YEAR: f64 = 365.0 * 86_400.0;

/// Inputs that `watt-sampler` cannot measure. There are no defaults for the emission figures,
/// because they depend on where the machine is and what it is.
pub struct CarbonConfig {
    pub grid_intensity: f64,
    /// Embodied emissions of the whole machine in gCO2eq.
    pub embodied_total: Option<f64>,
    pub lifespan_years: f64,
    pub resource_share: f64,
    pub functional_unit: String,
    pub units_per_run: f64,
}

/// Terms of the Software Carbon Intensity specification (ISO/IEC 21031): SCI = (E * I + M) per R.
#[derive(Debug, Serialize)]
pub struct CarbonResult {
    pub energy_kwh: f64,
    pub domains_measured: Vec<String>,
    pub duration_s: f64,
    pub grid_intensity_gco2eq_per_kwh: f64,
    pub operational_gco2eq: f64,
    pub embodied_gco2eq: Option<f64>,
    pub functional_unit: String,
    pub units_per_run: f64,
    pub operational_gco2eq_per_unit: f64,
    /// Only set if embodied emissions are known, because the specification requires them.
    pub sci_gco2eq_per_unit: Option<f64>,
}

pub fn carbon(run: &RunResult, config: &CarbonConfig) -> Result<CarbonResult> {
    let Some(joules) = run.summary.median_total_joules.filter(|j| *j > 0.0) else {
        bail!("the run contains no energy reading");
    };
    let unit = &config.functional_unit;
    if unit.is_empty()
        || !unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("the functional unit '{unit}' may only contain letters, digits, '-' and '_'");
    }

    let mut durations: Vec<f64> = run.measurements.iter().map(|m| m.duration_s).collect();
    durations.sort_by(f64::total_cmp);
    let duration_s = median(&durations);

    let energy_kwh = joules / JOULES_PER_KWH;
    let operational = energy_kwh * config.grid_intensity;
    let embodied = config.embodied_total.map(|total| {
        total * duration_s / (config.lifespan_years * SECONDS_PER_YEAR) * config.resource_share
    });

    Ok(CarbonResult {
        energy_kwh,
        domains_measured: run.benchmark.domains_measured.clone(),
        duration_s,
        grid_intensity_gco2eq_per_kwh: config.grid_intensity,
        operational_gco2eq: operational,
        embodied_gco2eq: embodied,
        functional_unit: unit.clone(),
        units_per_run: config.units_per_run,
        operational_gco2eq_per_unit: operational / config.units_per_run,
        sci_gco2eq_per_unit: embodied.map(|m| (operational + m) / config.units_per_run),
    })
}

pub fn to_human(r: &CarbonResult) -> String {
    let mut out = format!(
        "\nWattLint Carbon\n\
         ───────────────\n\
         Energy:       {} ({})\n\
         Electricity:  {} at {} gCO2eq/kWh\n",
        crate::metrics::joules(r.energy_kwh * JOULES_PER_KWH),
        r.domains_measured.join(", "),
        grams(r.operational_gco2eq),
        r.grid_intensity_gco2eq_per_kwh,
    );
    let unit = &r.functional_unit;
    match (r.embodied_gco2eq, r.sci_gco2eq_per_unit) {
        (Some(embodied), Some(sci)) => out.push_str(&format!(
            "Embodied:     {}\nSCI:          {} per {unit}\n",
            grams(embodied),
            grams(sci)
        )),
        _ => out.push_str(&format!(
            "Per {unit}:{:pad$}{}\n\
             No SCI score: it needs the embodied emissions of the machine (--embodied)\n",
            "",
            grams(r.operational_gco2eq_per_unit),
            pad = 9usize.saturating_sub(unit.len()).max(1),
        )),
    }
    out
}

fn grams(g: f64) -> String {
    let (value, unit) = match g {
        g if g >= 1.0 => (g, "g"),
        g if g >= 1e-3 => (g * 1e3, "mg"),
        g => (g * 1e6, "µg"),
    };
    format!("{value:.3} {unit} CO2eq")
}

/// A manifest for the Green Software Foundation's Impact Framework (`if-run`) that computes the
/// same figures from the measured energy.
pub fn to_manifest(run: &RunResult, r: &CarbonResult, config: &CarbonConfig) -> String {
    let unit = &r.functional_unit;
    let mut plugins = String::from(
        "    operational-carbon:
      method: Multiply
      path: builtin
      config:
        input-parameters: [energy, grid/carbon-intensity]
        output-parameter: carbon-operational
",
    );
    let mut steps = String::from("          - operational-carbon\n");
    let mut inputs = format!(
        "        - timestamp: \"{}\"
          duration: {}
          energy: {} # kWh
          grid/carbon-intensity: {} # gCO2eq/kWh
          \"{unit}\": {}
",
        run.timestamp_utc,
        r.duration_s,
        r.energy_kwh,
        r.grid_intensity_gco2eq_per_kwh,
        r.units_per_run,
    );
    if let Some(total) = config.embodied_total {
        plugins.push_str(&format!(
            "    embodied-carbon:
      method: SciEmbodied
      path: builtin
      config:
        baseline-emissions: {total} # gCO2eq, whole machine
        lifespan: {} # seconds
    carbon:
      method: Sum
      path: builtin
      config:
        input-parameters: [carbon-operational, embodied-carbon]
        output-parameter: carbon
    sci:
      method: Sci
      path: builtin
      config:
        functional-unit: \"{unit}\"
",
            config.lifespan_years * SECONDS_PER_YEAR
        ));
        steps.push_str("          - embodied-carbon\n          - carbon\n          - sci\n");
        inputs.push_str(&format!(
            "          usage-ratio: {}\n",
            config.resource_share
        ));
    }
    format!(
        "name: watt-sampler
description: Energy measured by watt-sampler ({})
tags:
initialize:
  plugins:
{plugins}tree:
  children:
    benchmark:
      pipeline:
        compute:
{steps}      inputs:
{inputs}",
        r.domains_measured.join(" and ")
    )
}
