# watt-sampler

Measure the energy and resources that any command uses, and find out whether a change made it worse.

```bash
watt-sampler run --output human -- ./my-benchmark
watt-sampler compare --baseline ./old-build --current ./new-build
```

It reads the energy counters of the CPU and GPU. It does not estimate: if a machine has no counters,
`watt-sampler` says so, and you can still measure everything else.

## Where it works

| | Energy | Time, CPU time, memory, disk | Instructions |
|---|---|---|---|
| Physical Linux machine, Intel or AMD | whole CPU, GPU | yes | yes |
| Mac with Apple silicon | your command only | yes | yes |
| GitHub-hosted runner, other virtual machines | no | yes | [on Arm](SETUP.md#instruction-counts), otherwise rarely |

- **Linux:** needs an Intel CPU (Sandy Bridge or later) or an AMD Zen CPU, and read access to the
  counters, which are root-only by default. See [SETUP.md](SETUP.md#rapl-permissions). The counters
  cover the whole CPU, so keep the machine otherwise idle.
- **macOS:** needs no special rights. macOS records the CPU energy of each process, which does not
  include the GPU, memory, or the rest of the chip.
- **Virtual machines** usually have no access to energy counters, because those cover the whole CPU
  of a server that several customers share. Use `--domains none` there.

**Status:** tested on an Apple M4, and on Linux with simulated counters. It has not been tested on a
physical Linux machine yet. If you try it, please
[open an issue](https://github.com/wattlint/watt-sampler/issues) with the result, good or bad.

## What it measures

| Metric | Key | What it shows |
|---|---|---|
| Energy | `energy` | The actual cost |
| Duration | `duration` | |
| CPU time | `cpu_time` | Work summed over all cores |
| Busy cores | `busy_cores` | CPU time / duration: how well a program uses several cores |
| Instructions, CPU cycles | `instructions`, `cycles` | Amount of work. Varies much less between runs than time or energy |
| Peak memory | `peak_memory` | Resident memory of the largest process. On Linux never below a few MB, which is the size of `watt-sampler` itself |
| Disk reads and writes | `disk_read`, `disk_written` | Bytes that reached the disk, not the cache |
| Context switches | `context_switches` | Many of them can mean lock contention or polling |
| CPU wakeups | `wakeups` | How often the program woke an idle CPU, for example by polling (macOS only) |

Time alone can mislead. On an Apple M4 the same work took about three times as long on the efficiency
cores and used about a tenth of the CPU energy. Instructions do not replace energy either: they were
the same in both cases.

## Commands

```
watt-sampler run [OPTIONS] -- <COMMAND> [ARGS...]
  --output <FORMAT>      json | human [default: json]
  --force                Exit 0 even if the measurement is not valid
  and the measuring options below

watt-sampler compare --baseline <COMMAND> --current <COMMAND> [OPTIONS]
  --baseline-dir <DIR>   Directory to run the baseline in
  --current-dir <DIR>    Directory to run the current command in
  --output <FORMAT>      human | json | markdown [default: human]
  and the measuring and regression options below

watt-sampler diff --baseline <FILE> --current <FILE> [OPTIONS]
  --output <FORMAT>      human | json | markdown [default: human]
  and the regression options below

watt-sampler carbon --input <FILE> --grid-intensity <gCO2eq/kWh> [OPTIONS]
  --embodied <g>         Embodied emissions of the whole machine, needed for an SCI score
  --lifespan-years <N>   Expected lifespan of the machine [default: 4]
  --resource-share <N>   Share of the machine reserved for the benchmark, 0 to 1 [default: 1]
  --functional-unit <NAME>  What to report the emissions per [default: run]
  --units-per-run <N>    Functional units one run processes [default: 1]
  --output <FORMAT>      human | json | manifest [default: human]

watt-sampler check-hardware
```

Measuring options:

```
  --iterations <N>       Measured runs [default: 7]
  --warmup <N>           Runs before that, which are discarded [default: 2]
  --domains <DOMAINS>    pkg, pp0, dram, psys, gpu, process or none
                         [default: pkg,gpu on Linux, process on macOS]
  --pause <SECONDS>      Wait before each run, so that the CPU cools down [default: 0]
  --no-affinity          Do not pin to one CPU (use for multi-threaded benchmarks on Linux)
```

Regression options:

```
  --threshold <PCT>      Regression threshold in percent [default: 10]
  --metric <KEY>         Metric that decides [default: energy, or cpu_time if not measured]
  --fail                 Exit 1 if regression detected
```

Exit codes: 0 if all is well; 1 for a `run` that is not valid (noise over 15%, no energy used, or
child processes that were missed), or for a regression with `--fail`; 2 if nothing could be measured
or compared, or if the benchmark itself failed.

## Comparing two versions

```
$ watt-sampler compare --baseline './work 1 600' --current './work 4 600 200'

Energy:                1.2 J → 988.3 mJ     -18.8%  95% CI -29.9% to -1.9%
Duration:             1.28 s → 354.8 ms     -72.2%  95% CI -76.9% to -67.4%
CPU time:             1.27 s → 1.35 s        +5.5%  within noise
Busy cores:             1.00 → 3.78        +278.6%  95% CI +274.0% to +281.0%
...
Decided by: Energy, threshold 10%
Status:     IMPROVEMENT
```

`compare` runs the two commands in turns, in random order within each pair. If the machine gets
warmer or busier, that affects both. Two runs of `run` that are compared with `diff` do not have this
protection, so prefer `compare`.

A regression has to be above the threshold and also larger than the noise explains. The second part
is a two-sided Mann-Whitney U test at the 5% level. It does not assume that the values follow a normal
distribution, and one outlier has little effect on it. A change that is above the threshold but within
the noise is reported as `INCONCLUSIVE` and does not fail; use more `--iterations` then. With fewer
than 4 runs of each command the test cannot give a result, and the threshold decides alone.

Commands are split into words like in a shell, but no shell runs them. For pipes and variables use
`--current "sh -c '...'"`.

## How it measures

1. Checks how busy other programs keep the CPU, and warns if that is more than 10%.
2. On Linux, pins your command to one CPU to reduce noise, unless you use `--no-affinity`.
3. Reads the counters right before the command starts and right after it exits. In between it reads
   them every 100 ms on Linux to catch counter wraps, and every 10 ms on macOS to catch child
   processes.
4. Reports the median, and warns about single runs that are far from it.

Energy domains on Linux come from `/sys/class/powercap/` (Intel, and AMD on Linux 5.11+) or the
`amd_energy` hwmon driver, added up over all CPU packages. `total_joules` is `pkg` (or `pp0` if `pkg`
is not measured) plus `dram` and `gpu`. `psys` already covers the CPU and memory, so it only counts
when neither `pkg` nor `pp0` is measured. The counters update about once per millisecond: use a
benchmark that runs for at least 100 ms. GPU energy is integrated from power readings.

On macOS, a child process that ends between two readings is missed. `watt-sampler` compares the CPU
time it saw with the total. If less than 95% is covered, `run` marks the measurement as not valid, and
`compare` and `diff` refuse to compare the energy.

Instructions and cycles count user mode only on Linux, and user and kernel mode on macOS. On Linux
they are left out if the CPU counted them only part of the time, for example on CPUs with two types
of cores.

The Energy Efficiency Score (`ees`) is `package joules / (TDP in watts × duration)`.

## Carbon emissions

`watt-sampler carbon` turns a saved measurement into emissions, following the Green Software
Foundation's [Software Carbon Intensity](https://sci.greensoftware.foundation/) specification:
`SCI = (E × I + M) per R`.

```bash
watt-sampler run -- ./serve-1000-requests > run.json
watt-sampler carbon --input run.json --grid-intensity 400 --embodied 1200000 \
  --functional-unit request --units-per-run 1000
```

- **E** is the median energy of the measured domains. It leaves out the rest of the machine (power
  supply, disks, network, and on macOS everything but the CPU) and data center overhead, so the result
  is a lower bound.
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

## Install

Download from [GitHub Releases](https://github.com/wattlint/watt-sampler/releases) or build from
source:

```bash
cargo install --locked --git https://github.com/wattlint/watt-sampler
watt-sampler check-hardware
```

## Related tools

[hyperfine](https://github.com/sharkdp/hyperfine) and [poop](https://github.com/andrewrk/poop) compare
the speed of commands. [EnergyTrackr](https://github.com/flipflop133/energytrackr) looks for energy
regressions in the commit history of a project; testing for significance and flagging outliers follow
its example.

## License

MIT
