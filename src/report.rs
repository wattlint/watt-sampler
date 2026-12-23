use crate::diff::{Delta, DiffResult, Verdict};
use crate::metrics::{self, METRICS};
use crate::runner::RunResult;

/// Human-readable measurement.
pub fn run_to_human(result: &RunResult) -> String {
    let (s, b) = (&result.summary, &result.benchmark);
    let mut out = format!(
        "\nWattLint Sampler Results\n\
         ────────────────────────\n\
         Command:          {}\n\
         Runs:             {} (+ {} warmup)\n",
        b.command, b.iterations_requested, b.warmup_iters
    );
    let mut line = |title: &str, value: String| {
        out.push_str(&format!("{:<17} {value}\n", format!("{title}:")));
    };

    if b.domains_measured.is_empty() {
        line("Energy", "not measured".into());
    } else {
        line("Energy domains", b.domains_measured.join(", "));
    }
    for m in METRICS {
        if let Some(&value) = s.medians.get(m.key) {
            line(m.title, m.format(value));
        }
    }
    if let (Some(p5), Some(p95)) = (s.p5_total_joules, s.p95_total_joules) {
        let range = format!("{} to {}", metrics::joules(p5), metrics::joules(p95));
        line("Energy P5-P95", range);
    }
    if let Some(watts) = s.median_pkg_watts {
        line("CPU power", format!("{watts:.1} W"));
    }
    if let Some(ees) = s.ees {
        line("EES", format!("{ees:.2}"));
    }
    line("Noise", format!("{:.1}%", s.noise_pct));
    line("Valid", s.valid.to_string());
    out
}

/// Human-readable diff output.
pub fn diff_to_human(result: &DiffResult) -> String {
    let mut out = String::from("\nWattLint Diff\n─────────────\n");
    if result.baseline_joules.is_none() {
        out.push_str("Energy was not measured.\n");
    }
    for row in rows(result) {
        out.push_str(&format!(
            "{:<17} {:>10} → {:<10} {:>8}  {}\n",
            format!("{}:", row.title),
            row.before,
            row.after,
            row.change,
            row.note
        ));
    }
    out.push_str(&format!(
        "\nDecided by: {}, threshold {}%\nStatus:     {}\n",
        title(result.metric),
        result.threshold_pct,
        status(result)
    ));
    out
}

/// Markdown diff output for PR comments.
pub fn diff_to_markdown(result: &DiffResult) -> String {
    let mut out = String::from("<!-- wattlint-report -->\n## ⚡ WattLint Energy Report\n\n");
    if result.baseline_joules.is_none() {
        out.push_str("Energy was not measured, because this machine has no energy counters.\n\n");
    }
    out.push_str("| Median | Baseline | This PR | Δ | |\n|---|---|---|---|---|\n");
    for row in rows(result) {
        let bold = if row.decides { "**" } else { "" };
        out.push_str(&format!(
            "| {bold}{}{bold} | {} | {} | {bold}{}{bold} | {} |\n",
            row.title, row.before, row.after, row.change, row.note
        ));
    }
    let emoji = match result.verdict {
        Verdict::Regression => "🔴",
        Verdict::Inconclusive => "⚠️",
        Verdict::WithinThreshold => "✅",
        Verdict::Improvement => "🟢",
    };
    out.push_str(&format!(
        "\n**Decided by:** {} · **Threshold:** {}% · **Status:** {emoji} {}\n",
        title(result.metric),
        result.threshold_pct,
        status(result)
    ));
    out
}

struct Row {
    title: &'static str,
    before: String,
    after: String,
    change: String,
    note: String,
    decides: bool,
}

fn rows(result: &DiffResult) -> Vec<Row> {
    let row = |title, delta: &Delta, format: &dyn Fn(f64) -> String, decides| Row {
        title,
        before: format(delta.baseline),
        after: format(delta.current),
        change: delta
            .delta_pct
            .map_or("n/a".into(), |pct| format!("{pct:+.1}%")),
        note: match (delta.significant(), delta.ci95_pct) {
            (Some(false), _) => "within noise".into(),
            (Some(true), Some([low, high])) => format!("95% CI {low:+.1}% to {high:+.1}%"),
            _ => String::new(),
        },
        decides,
    };
    let mut rows = Vec::new();
    for m in METRICS {
        let Some(delta) = result.metrics.get(m.key) else {
            continue;
        };
        // The energy of a single domain is the total.
        if m.key == "energy" && result.domains.len() > 1 {
            for (&domain, delta) in &result.domains {
                rows.push(row(domain_title(domain), delta, &metrics::joules, false));
            }
        }
        if delta.baseline == 0.0 && delta.current == 0.0 {
            continue;
        }
        let decides = m.key == result.metric;
        rows.push(row(m.title, delta, &|v| m.format(v), decides));
    }
    rows
}

fn status(result: &DiffResult) -> &'static str {
    match (result.verdict, result.change.significant()) {
        (Verdict::Regression, Some(_)) => "REGRESSION DETECTED",
        (Verdict::Regression, None) => "REGRESSION DETECTED (too few runs to rule out noise)",
        (Verdict::Inconclusive, _) => "INCONCLUSIVE (above the threshold, but within noise)",
        (Verdict::WithinThreshold, _) => "WITHIN THRESHOLD",
        (Verdict::Improvement, _) => "IMPROVEMENT",
    }
}

fn title(metric: &str) -> &'static str {
    metrics::find(metric).map_or("", |m| m.title)
}

fn domain_title(domain: &str) -> &'static str {
    match domain {
        "pkg" => "CPU package",
        "pp0" => "CPU cores",
        "dram" => "DRAM",
        "psys" => "Platform",
        "gpu" => "GPU",
        _ => "Processes",
    }
}
