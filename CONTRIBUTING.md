# Contributing

## Getting started

1. Clone the repo
2. Build with `cargo build`
3. Run tests with `cargo test`
4. Lint with `cargo clippy`

## Testing

`tests/cli.rs` runs the binary with the hidden `--sysfs-root` option against simulated counters that advance at a known power, so the tests need no special hardware. On macOS, `cargo test` covers the macOS code. Run the Linux tests in Docker:

```bash
docker run --rm -v $(pwd):/app -w /app -e CARGO_TARGET_DIR=/tmp/target rust:latest cargo test
```

For real energy measurements, test on a physical Linux machine or an Apple silicon Mac.

## Code style

- No comments unless explaining non-obvious domain logic
- `cargo clippy` must pass with zero warnings
- All public functions need doc comments
- Unit tests for any new computation logic

## Pull requests

- One logical change per PR
- Include test output showing `cargo test` and `cargo clippy` pass
- If adding a RAPL method or GPU backend, include benchmark output showing it works on real hardware
