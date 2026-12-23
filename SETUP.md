# Setup

## Build from source

```bash
# Install Rust (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Clone and build
git clone https://github.com/wattlint/watt-sampler.git
cd watt-sampler
cargo build --release

# Verify
./target/release/watt-sampler check-hardware
```

## Docker (for macOS development)

```bash
# Build in Linux container
docker run --rm -v $(pwd):/app -w /app rust:latest cargo build --release

# Run tests
docker run --rm -v $(pwd):/app -w /app rust:latest cargo test

# There are no energy counters in Docker on macOS. The tests use simulated ones.
```

## RAPL permissions

Since Linux 5.10 the counters are readable only by root, because precise energy readings can leak
secrets from other processes (CVE-2020-8694). `perf_event_paranoid` does not affect them. Either run
`watt-sampler` as root, or on a machine you do not share with untrusted users allow reading them
until the next reboot:

```bash
sudo chmod a+r /sys/class/powercap/intel-rapl:*/energy_uj
watt-sampler check-hardware
```

## GPU support

NVIDIA GPUs require the NVML library (`libnvidia-ml.so`) which is installed with the NVIDIA driver. No additional install needed.

AMD GPU power is read from `/sys/class/drm/card*/device/hwmon/hwmon*/power1_average` (or `power1_input`).
