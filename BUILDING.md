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
