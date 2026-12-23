mod amd_rapl;
mod carbon;
mod child;
mod diff;
mod gpu;
mod metrics;
mod normalizer;
#[cfg_attr(target_os = "macos", path = "observer_macos.rs")]
#[cfg_attr(not(target_os = "macos"), path = "observer_linux.rs")]
mod observer;
mod rapl;
mod report;
mod runner;
mod stats;

use anyhow::{bail, Context};
use clap::{Args, Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "watt-sampler",
    version,
    about = "Measure the energy and resources that a command uses"
)]
struct Cli {
    /// Read counters from this directory instead of /sys (for tests)
    #[arg(long, global = true, hide = true, default_value = "/sys")]
    sysfs_root: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

/// How to measure
#[derive(Args)]
struct MeasureArgs {
    /// Number of measured runs
    #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
    iterations: u32,

    /// Runs before that, which are discarded
    #[arg(long, default_value_t = 2)]
    warmup: u32,

    /// Energy to measure: pkg, pp0, dram, psys, gpu (comma-separated), process (macOS), or none
    #[arg(long, default_value = runner::DEFAULT_DOMAINS)]
    domains: String,

    /// Seconds to wait before each run, so that the CPU cools down
    #[arg(long, default_value = "0", value_parser = not_negative)]
    pause: f64,

    /// Do not pin the benchmark to one CPU (use for multi-threaded benchmarks)
    #[arg(long)]
    no_affinity: bool,
}

impl MeasureArgs {
    fn config(self, sysfs: PathBuf) -> anyhow::Result<runner::RunConfig> {
        Ok(runner::RunConfig {
            iterations: self.iterations,
            warmup: self.warmup,
            domains: self.domains.split(',').map(|d| d.trim().into()).collect(),
            no_affinity: self.no_affinity,
            pause: Duration::try_from_secs_f64(self.pause).context("--pause is too long")?,
            sysfs,
        })
    }
}

/// When to report a regression
#[derive(Args)]
struct GateArgs {
    /// Regression threshold in percent
    #[arg(long, default_value_t = 10.0, value_parser = not_negative)]
    threshold: f64,

    /// Metric that decides about a regression [default: energy, or cpu_time if not measured]
    #[arg(long, value_parser = gate_metric)]
    metric: Option<&'static metrics::Metric>,

    /// Exit 1 if regression detected
    #[arg(long)]
    fail: bool,
}

fn gate_metric(key: &str) -> Result<&'static metrics::Metric, String> {
    let gates = || metrics::METRICS.iter().filter(|m| m.less_is_better);
    gates().find(|m| m.key == key).ok_or_else(|| {
        let keys: Vec<_> = gates().map(|m| m.key).collect();
        format!("expected one of {}", keys.join(", "))
    })
}

#[derive(Subcommand)]
enum Commands {
    /// Run a benchmark and measure its energy and resources
    Run {
        #[command(flatten)]
        measure: MeasureArgs,

        /// Output format
        #[arg(long, default_value = "json", value_parser = ["json", "human"])]
        output: String,

        /// Exit 0 even if the measurement is not valid
        #[arg(long)]
        force: bool,

        /// Command to benchmark
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Measure two commands in turns and compare them
    Compare {
        /// Command to compare with, quoted as one argument
        #[arg(long)]
        baseline: String,

        /// Command to check, quoted as one argument
        #[arg(long)]
        current: String,

        /// Directory to run the baseline in
        #[arg(long)]
        baseline_dir: Option<PathBuf>,

        /// Directory to run the current command in
        #[arg(long)]
        current_dir: Option<PathBuf>,

        #[command(flatten)]
        measure: MeasureArgs,

        #[command(flatten)]
        gate: GateArgs,

        /// Output format; "json" also contains all measurements
        #[arg(long, default_value = "human", value_parser = ["human", "json", "markdown"])]
        output: String,
    },

    /// Compare two measurement JSON files
    Diff {
        /// Baseline measurement JSON
        #[arg(long)]
        baseline: String,

        /// Current measurement JSON
        #[arg(long)]
        current: String,

        #[command(flatten)]
        gate: GateArgs,

        /// Output format
        #[arg(long, default_value = "human", value_parser = ["human", "json", "markdown"])]
        output: String,
    },

    /// Convert a measurement to carbon emissions, following the SCI specification
    Carbon {
        /// Measurement JSON written by `run`
        #[arg(long)]
        input: String,

        /// Carbon intensity of the electricity in gCO2eq/kWh
        #[arg(long, value_parser = not_negative)]
        grid_intensity: f64,

        /// Embodied emissions of the whole machine in gCO2eq (needed for an SCI score)
        #[arg(long, value_parser = not_negative)]
        embodied: Option<f64>,

        /// Expected lifespan of the machine in years
        #[arg(long, default_value_t = 4.0, value_parser = positive)]
        lifespan_years: f64,

        /// Share of the machine reserved for the benchmark, from 0 to 1
        #[arg(long, default_value_t = 1.0, value_parser = share)]
        resource_share: f64,

        /// What the emissions are reported per, for example "request"
        #[arg(long, default_value = "run")]
        functional_unit: String,

        /// How many functional units one run of the benchmark processes
        #[arg(long, default_value_t = 1.0, value_parser = positive)]
        units_per_run: f64,

        /// Output format; "manifest" is a manifest for the Impact Framework
        #[arg(long, default_value = "human", value_parser = ["human", "json", "manifest"])]
        output: String,
    },

    /// Detect hardware capabilities
    CheckHardware,
}

fn number(text: &str, ok: fn(f64) -> bool, expected: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(n) if n.is_finite() && ok(n) => Ok(n),
        _ => Err(format!("expected {expected}")),
    }
}

fn not_negative(text: &str) -> Result<f64, String> {
    number(text, |n| n >= 0.0, "a number of 0 or more")
}

fn positive(text: &str) -> Result<f64, String> {
    number(text, |n| n > 0.0, "a number above 0")
}

fn share(text: &str) -> Result<f64, String> {
    number(
        text,
        |n| n > 0.0 && n <= 1.0,
        "a number above 0 and up to 1",
    )
}

fn main() {
    let cli = Cli::parse();

    let sysfs = cli.sysfs_root;
    let result = match cli.command {
        Commands::Run {
            measure,
            output,
            force,
            command,
        } => cmd_run(command, &output, force, measure, sysfs),
        Commands::Compare {
            baseline,
            current,
            baseline_dir,
            current_dir,
            measure,
            gate,
            output,
        } => cmd_compare(
            (&baseline, baseline_dir),
            (&current, current_dir),
            &output,
            measure,
            &gate,
            sysfs,
        ),
        Commands::Diff {
            baseline,
            current,
            gate,
            output,
        } => cmd_diff(&baseline, &current, &output, &gate),
        Commands::Carbon {
            input,
            grid_intensity,
            embodied,
            lifespan_years,
            resource_share,
            functional_unit,
            units_per_run,
            output,
        } => cmd_carbon(
            &input,
            &output,
            carbon::CarbonConfig {
                grid_intensity,
                embodied_total: embodied,
                lifespan_years,
                resource_share,
                functional_unit,
                units_per_run,
            },
        ),
        Commands::CheckHardware => cmd_check_hardware(&sysfs),
    };

    process::exit(result.unwrap_or_else(|e| {
        eprintln!("Error: {e:#}");
        2
    }));
}

fn cmd_run(
    command: Vec<String>,
    output: &str,
    force: bool,
    measure: MeasureArgs,
    sysfs: PathBuf,
) -> anyhow::Result<i32> {
    if command.is_empty() {
        bail!("no command specified. Usage: watt-sampler run -- <COMMAND> [ARGS...]");
    }
    let benchmark = runner::Benchmark { command, dir: None };
    let result = runner::run(&benchmark, &measure.config(sysfs)?)?;
    match output {
        "human" => print!("{}", report::run_to_human(&result)),
        _ => println!("{}", serde_json::to_string_pretty(&result)?),
    }
    for w in &result.summary.warnings {
        eprintln!("Warning: {w}");
    }
    if !result.summary.valid && !force {
        eprintln!("The measurement is not valid. Use --force to accept it.");
        return Ok(1);
    }
    Ok(0)
}

fn cmd_compare(
    baseline: (&str, Option<PathBuf>),
    current: (&str, Option<PathBuf>),
    output: &str,
    measure: MeasureArgs,
    gate: &GateArgs,
    sysfs: PathBuf,
) -> anyhow::Result<i32> {
    let parse = |name: &str, (line, dir): (&str, Option<PathBuf>)| {
        let command = shell_words::split(line).with_context(|| format!("cannot parse --{name}"))?;
        if command.is_empty() {
            bail!("--{name} is empty");
        }
        Ok(runner::Benchmark { command, dir })
    };
    let (baseline, current) = (parse("baseline", baseline)?, parse("current", current)?);
    let (before, after) = runner::compare(&baseline, &current, &measure.config(sysfs)?)?;
    let result = diff::diff(&before, &after, gate.threshold, gate.metric)?;

    if output == "json" {
        let all = serde_json::json!({ "baseline": before, "current": after, "diff": result });
        println!("{}", serde_json::to_string_pretty(&all)?);
    } else {
        print_diff(&result, output)?;
    }
    for (name, run) in [("baseline", &before), ("current", &after)] {
        for w in &run.summary.warnings {
            eprintln!("Warning ({name}): {w}");
        }
    }
    Ok(gate.exit_code(&result))
}

fn cmd_diff(
    baseline_path: &str,
    current_path: &str,
    output: &str,
    gate: &GateArgs,
) -> anyhow::Result<i32> {
    let baseline: runner::RunResult = read_json(baseline_path)?;
    let current: runner::RunResult = read_json(current_path)?;
    let result = diff::diff(&baseline, &current, gate.threshold, gate.metric)?;

    if baseline.host.cpu_model != current.host.cpu_model {
        eprintln!(
            "Warning: the runs used different CPUs ({} and {})",
            baseline.host.cpu_model, current.host.cpu_model
        );
    }
    if !baseline.summary.valid || !current.summary.valid {
        eprintln!("Warning: at least one of the runs is marked as not valid");
    }
    print_diff(&result, output)?;
    Ok(gate.exit_code(&result))
}

fn print_diff(result: &diff::DiffResult, output: &str) -> anyhow::Result<()> {
    match output {
        "json" => println!("{}", serde_json::to_string_pretty(result)?),
        "markdown" => print!("{}", report::diff_to_markdown(result)),
        _ => print!("{}", report::diff_to_human(result)),
    }
    Ok(())
}

impl GateArgs {
    fn exit_code(&self, result: &diff::DiffResult) -> i32 {
        (self.fail && result.regression).into()
    }
}

fn cmd_carbon(input: &str, output: &str, config: carbon::CarbonConfig) -> anyhow::Result<i32> {
    let run: runner::RunResult = read_json(input)?;
    let result = carbon::carbon(&run, &config)?;
    if !run.summary.valid {
        eprintln!("Warning: the run is marked as not valid");
    }

    match output {
        "json" => println!("{}", serde_json::to_string_pretty(&result)?),
        "manifest" => print!("{}", carbon::to_manifest(&run, &result, &config)),
        _ => print!("{}", carbon::to_human(&result)),
    }
    Ok(0)
}

fn cmd_check_hardware(sysfs: &Path) -> anyhow::Result<i32> {
    let rapl = rapl::Rapl::discover(sysfs);
    let gpus = gpu::detect_gpus(sysfs);

    let mut readable = true;
    for zone in &rapl.zones {
        if let Err(e) = zone.read_uj() {
            eprintln!("Error: {e:#}");
            readable = false;
            break;
        }
    }
    let process_energy = observer::measures_energy();
    let available = (!rapl.zones.is_empty() && readable) || !gpus.is_empty() || process_energy;

    let info = serde_json::json!({
        "rapl_method": rapl.method,
        "rapl_domains": rapl.domains(),
        "rapl_readable": !rapl.zones.is_empty() && readable,
        "gpu": gpus,
        "process_energy": process_energy,
        "available": available,
    });

    println!("{}", serde_json::to_string_pretty(&info)?);
    Ok(if available { 0 } else { 2 })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &str) -> anyhow::Result<T> {
    let data = std::fs::read_to_string(path).with_context(|| format!("cannot read {path}"))?;
    serde_json::from_str(&data).with_context(|| format!("{path} is not a measurement"))
}
