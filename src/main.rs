mod amd_rapl;
mod diff;
mod gpu;
mod normalizer;
mod rapl;
mod report;
mod runner;

use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process;

#[derive(Parser)]
#[command(
    name = "watt-sampler",
    version,
    about = "Energy measurement CLI using hardware performance counters"
)]
struct Cli {
    /// Read counters from this directory instead of /sys (for tests)
    #[arg(long, global = true, hide = true, default_value = "/sys")]
    sysfs_root: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a benchmark and measure energy consumption
    Run {
        /// Number of measurement iterations
        #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..))]
        iterations: u32,

        /// Warmup iterations to discard
        #[arg(long, default_value_t = 2)]
        warmup: u32,

        /// Domains to measure: pkg, pp0, dram, psys, gpu (comma-separated)
        #[arg(long, default_value = "pkg,gpu")]
        domains: String,

        /// Output format
        #[arg(long, default_value = "json", value_parser = ["json", "human"])]
        output: String,

        /// Do not pin the benchmark to one CPU (use for multi-threaded benchmarks)
        #[arg(long)]
        no_affinity: bool,

        /// Exit 0 even if the measurement is not valid
        #[arg(long)]
        force: bool,

        /// Command to benchmark
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Compare two measurement JSON files
    Diff {
        /// Baseline measurement JSON
        #[arg(long)]
        baseline: String,

        /// Current measurement JSON
        #[arg(long)]
        current: String,

        /// Regression threshold percentage
        #[arg(long, default_value_t = 10.0)]
        threshold: f64,

        /// Output format: human, json, markdown
        #[arg(long, default_value = "human", value_parser = ["human", "json", "markdown"])]
        output: String,

        /// Exit 1 if regression detected
        #[arg(long)]
        fail: bool,
    },

    /// Detect hardware capabilities
    CheckHardware,
}

fn main() {
    let cli = Cli::parse();

    let sysfs = cli.sysfs_root;
    let exit_code = match cli.command {
        Commands::Run {
            iterations,
            warmup,
            domains,
            output,
            no_affinity,
            force,
            command,
        } => cmd_run(
            &command,
            &output,
            force,
            runner::RunConfig {
                iterations,
                warmup,
                domains: domains.split(',').map(|d| d.trim().to_string()).collect(),
                no_affinity,
                sysfs,
            },
        ),
        Commands::Diff {
            baseline,
            current,
            threshold,
            output,
            fail,
        } => cmd_diff(&baseline, &current, threshold, &output, fail),
        Commands::CheckHardware => cmd_check_hardware(&sysfs),
    };

    process::exit(exit_code);
}

fn cmd_run(command: &[String], output: &str, force: bool, config: runner::RunConfig) -> i32 {
    if command.is_empty() {
        eprintln!("Error: no command specified. Usage: watt-sampler run -- <COMMAND> [ARGS...]");
        return 2;
    }

    match runner::run(command, &config) {
        Ok(result) => {
            let valid = result.summary.valid;

            match output {
                "human" => print_human(&result),
                _ => {
                    let json = report::to_json(&result);
                    if !json.is_empty() {
                        println!("{}", json);
                    }
                }
            }

            for w in &result.summary.warnings {
                eprintln!("Warning: {w}");
            }

            if !valid && !force {
                eprintln!("The measurement is not valid. Use --force to accept it.");
                1
            } else {
                0
            }
        }
        Err(e) => {
            eprintln!("Error: {e:#}");
            2
        }
    }
}

fn cmd_diff(
    baseline_path: &str,
    current_path: &str,
    threshold: f64,
    output: &str,
    fail: bool,
) -> i32 {
    let baseline: runner::RunResult = match read_json(baseline_path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error reading baseline: {}", e);
            return 2;
        }
    };

    let current: runner::RunResult = match read_json(current_path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error reading current: {}", e);
            return 2;
        }
    };

    let result = match diff::diff(&baseline, &current, threshold) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Error: {e:#}");
            return 2;
        }
    };
    if baseline.host.cpu_model != current.host.cpu_model {
        eprintln!(
            "Warning: the runs used different CPUs ({} and {})",
            baseline.host.cpu_model, current.host.cpu_model
        );
    }
    if !baseline.summary.valid || !current.summary.valid {
        eprintln!("Warning: at least one of the runs is marked as not valid");
    }

    match output {
        "json" => println!("{}", report::diff_to_json(&result)),
        "markdown" => print!("{}", report::diff_to_markdown(&result)),
        _ => print!("{}", report::diff_to_human(&result)),
    }

    if fail && result.regression {
        1
    } else {
        0
    }
}

fn cmd_check_hardware(sysfs: &Path) -> i32 {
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
    let available = (!rapl.zones.is_empty() && readable) || !gpus.is_empty();

    let info = serde_json::json!({
        "rapl_method": rapl.method,
        "rapl_domains": rapl.domains(),
        "rapl_readable": !rapl.zones.is_empty() && readable,
        "gpu": gpus,
        "available": available,
    });

    println!("{}", serde_json::to_string_pretty(&info).unwrap());

    if available {
        0
    } else {
        2
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &str) -> anyhow::Result<T> {
    let data = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

fn print_human(result: &runner::RunResult) {
    let s = &result.summary;
    println!("\nWattLint Sampler Results");
    println!("───────────────────────");
    println!("Command:   {}", result.benchmark.command);
    println!(
        "Iterations: {} (+ {} warmup)",
        result.benchmark.iterations_requested, result.benchmark.warmup_iters
    );
    println!("RAPL:      {}", result.host.rapl_method);
    println!();
    println!("Median total energy: {:.1} J", s.median_total_joules);
    println!(
        "P5–P95 range:        {:.1}–{:.1} J",
        s.p5_total_joules, s.p95_total_joules
    );
    if let Some(pkg) = s.median_pkg_watts {
        println!("Median CPU power:    {:.1} W", pkg);
    }
    if let Some(ees) = s.ees {
        println!("EES:                 {:.2}", ees);
    }
    println!("Noise:               {:.1}%", s.noise_pct);
    println!("Valid:               {}", s.valid);

    if !s.warnings.is_empty() {
        println!("\nWarnings:");
        for w in &s.warnings {
            println!("  ⚠ {}", w);
        }
    }
}
