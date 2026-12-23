# Security

## Reporting vulnerabilities

Email security@wattlint.com. Do not open a public issue.

## Supply chain

- Exact dependency versions are recorded in `Cargo.lock`, and releases are built with `--locked`
- The GitHub Action that uses this binary verifies SHA256 checksums before execution
- No network calls are made by the sampler itself — it only reads local sysfs and NVML

## Permissions

`watt-sampler` requires read access to:
- `/sys/class/powercap/` (RAPL energy counters)
- `/sys/class/hwmon/` (AMD `amd_energy` driver)
- `/dev/nvidia*` (NVML, only if GPU measurement is requested)

It does not write to any system files. The RAPL counters are root-only by default; see [SETUP.md](SETUP.md#rapl-permissions).
