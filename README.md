# watt-sampler

Measure CPU and GPU energy consumption of any command using hardware performance counters.

## What it does

`watt-sampler` runs your benchmark, reads the CPU's RAPL energy counters and the GPU's power sensor, and outputs a JSON report with per-domain energy, power stats, and an Energy Efficiency Score.

```bash
watt-sampler run -- ./my-benchmark
```

```json
{
  "schema_version": "1",
  "host": { "cpu_vendor": "GenuineIntel", "rapl_method": "powercap" },
  "summary": {
    "median_total_joules": 2281.4,
    "ees": 0.87,
    "noise_pct": 1.4,
    "valid": true
  }
}
```

## Commands

```
watt-sampler run [OPTIONS] -- <COMMAND> [ARGS...]
  --iterations <N>       Measurement iterations [default: 7]
  --warmup <N>           Warmup iterations to discard [default: 2]
  --domains <DOMAINS>    pkg,pp0,dram,psys,gpu [default: pkg,gpu]
  --output <FORMAT>      json | human [default: json]
  --no-affinity          Do not pin to one CPU (use for multi-threaded benchmarks)
  --force                Exit 0 even if the measurement is not valid

watt-sampler diff --baseline <FILE> --current <FILE> [OPTIONS]
  --threshold <PCT>      Regression threshold percent [default: 10]
  --output <FORMAT>      human | json | markdown [default: human]
  --fail                 Exit 1 if regression detected

watt-sampler carbon --input <FILE> --grid-intensity <gCO2eq/kWh> [OPTIONS]
  --embodied <g>         Embodied emissions of the whole machine, needed for an SCI score
  --lifespan-years <N>   Expected lifespan of the machine [default: 4]
  --resource-share <N>   Share of the machine reserved for the benchmark, 0 to 1 [default: 1]
  --functional-unit <NAME>  What to report the emissions per [default: run]
  --units-per-run <N>    Functional units one run processes [default: 1]
  --output <FORMAT>      human | json | manifest [default: human]

watt-sampler check-hardware
```

Exit codes of `run`: 0 for a valid measurement, 1 for one that is too noisy (over 15%) or shows no
energy use, 2 if nothing could be measured or the benchmark itself failed. `diff` exits 2 if the two
runs measured different domains.

## How it works

1. Finds energy counters in `/sys/class/powercap/` (Intel, and AMD on Linux 5.11+) or from the `amd_energy` hwmon driver. Counters of all CPU packages are added up.
2. Runs your command pinned to one CPU to reduce OS jitter.
3. Reads the counters right before the command starts and right after it exits, and every 100 ms in between to catch counter wraps.
4. Runs 2 warmup and 7 measured iterations and reports the median.
5. Computes the Energy Efficiency Score: `package joules / (TDP_watts × duration_s)`.

`total_joules` is `pkg` (or `pp0` if `pkg` is not measured) plus `dram` and `gpu`. `psys` already
covers the CPU and memory, so it only counts when neither `pkg` nor `pp0` is measured.

RAPL covers the whole CPU package, not only your command, so keep the machine otherwise idle. The
counters update about once per millisecond: use a benchmark that runs for at least 100 ms.

## Carbon emissions

`watt-sampler carbon` turns a saved measurement into emissions, following the Green Software
Foundation's [Software Carbon Intensity](https://sci.greensoftware.foundation/) specification:
`SCI = (E × I + M) per R`. It is not in release 0.1.0; build from source to use it.

```bash
watt-sampler run -- ./serve-1000-requests > run.json
watt-sampler carbon --input run.json --grid-intensity 400 --embodied 1200000 \
  --functional-unit request --units-per-run 1000
```

- **E** is the median energy of the measured domains. It leaves out the rest of the machine (power
  supply, disks, network) and data center overhead, so the result is a lower bound.
- **I** has no default, because it depends on where and when the electricity is used. Take it from
  your grid operator or a service such as Electricity Maps.
- **M** is `embodied × duration / lifespan × resource share`. Manufacturers publish the embodied
  emissions of many machines. Without `--embodied` you get the emissions of the electricity only and
  no SCI score, because the specification requires both.

`--output manifest` writes a manifest for the
[Impact Framework](https://github.com/Green-Software-Foundation/if), which then computes the same
figures: `if-run --manifest manifest.yml`. CI checks that the two agree.

To check energy on every pull request, use the
[energy-gate](https://github.com/wattlint/energy-gate) Action.

## Requirements

- A physical Linux machine (x86_64) with an Intel CPU (Sandy Bridge or later) or an AMD Zen CPU. Virtual machines, including GitHub-hosted runners, usually have no energy counters. `watt-sampler` then stops with an error; it does not estimate.
- Read access to the counters, which are root-only by default. See [SETUP.md](SETUP.md#rapl-permissions).
- Optional: an NVIDIA GPU with its driver, or an AMD GPU using `amdgpu`. GPU energy is integrated from power readings taken every 100 ms.

## Install

Download from [GitHub Releases](https://github.com/wattlint/watt-sampler/releases) or build from source:

```bash
cargo build --release
./target/release/watt-sampler check-hardware
```

## License

MIT
