# Building from source

Use a recent stable Rust/Cargo toolchain and Linux with a native linker.
The locked dependency graph is committed. Runtime capture requires Linux
KMS/DRM or fbdev; input requires uinput access.

```sh
cargo test --locked
cargo build --release --locked
./target/release/kmsvnc --help
```

The binary is `target/release/kmsvnc`. The local build and tests do not
require changing display modes or accessing a GPU. Live DRM capture
requires a separate privileged test on suitable Linux hardware.

Optional checks (install rustfmt and clippy if needed):

```sh
cargo fmt --check
cargo clippy --locked --all-targets
```

Existing downstream formatting debt may be reported; avoid unrelated
formatting churn. CI tests and builds on Linux x86_64. Other architectures
are not claimed as validated by this downstream.


## Automated release builds

The downstream-tag workflow builds locked release archives for
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`armv7-unknown-linux-gnueabihf` and `riscv64gc-unknown-linux-gnu`.
The native job runs tests; the other jobs use cross. Only after all
jobs succeed does the workflow create a GitHub prerelease with archives
and SHA-256 checksums. Cross-built binaries still require target-hardware
validation. No crates.io publishing is enabled.
