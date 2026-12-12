# kmsvnc — downstream edition

A lightweight, lossless-capable VNC server for Linux. It captures the active
KMS/DRM scanout directly and injects keyboard and pointer events through
uinput, without relying on an X11 or Wayland screen-sharing API.

This is an independent MIT-licensed downstream of
[signal-slot/kmsvnc](https://github.com/signal-slot/kmsvnc), based on upstream
v0.2.10 plus commit
[`e2bd05c`](https://github.com/signal-slot/kmsvnc/commit/e2bd05c8f0422357782ee4a0f069946ae11d3012).
It is not an official upstream release. The focus is desktop input,
lossless compression, reliable DRM capture and high-resolution operation.

## What has changed compared with upstream?

The following changes are maintained in this downstream patch stack.
The original KMS capture, DRM/PRIME and fbdev fallbacks, RFB protocol,
pixel-format negotiation and optional VNC authentication remain available.

| Area | Downstream customization |
| --- | --- |
| Pointer | Replaces multitouch emulation with a USB-tablet-style absolute uinput pointer. RFB coordinates map to desktop coordinates; left, middle and right buttons and vertical/horizontal wheel events are supported. |
| Keyboard | Expands advertised Linux key capabilities for right-side modifiers, Super/Meta, keypad, navigation and editing keys; writes complete uinput event buffers for keyboard and pointer. |
| DRM compatibility | Retains upstream DRM master release and supports Intel X-tiled XR30 with correctly aligned partial tile bands. The CPU path also supports linear 10-bit RGB/BGR and selected uncompressed Nouveau block-linear layouts. |
| GPU readback | Optional `--gpu-readback` copies supported scanout buffers on the selected GPU before reading the snapshot into system memory. Off by default. |
| Framebuffer lifetime | Uses a bounded four-entry mmap cache keyed by retained DMA-BUF identity and layout, closes transient GETFB/GETFB2 GEM handles, and unmaps evicted buffers. Unsupported layouts are rejected instead of guessed. |
| CRTC transitions | Reads the current scanout rather than falling back to the startup framebuffer; validates scanout at CPU-copy or GPU-snapshot completion, with up to three capture attempts. A transient failure retains the last good frame. |
| Resolution changes | Detects DRM mode-size changes and exits with status 75 so a supervisor can restart the server and renegotiate dimensions; the virtual pointer is recreated for the new size. |
| Independent clients | Each connection keeps its own previous framebuffer for 64×64 dirty-tile comparisons. One client's update does not consume another's changes. A queued full refresh is not discarded during request coalescing. |
| RFB update delivery | Merges adjacent dirty tiles without filling gaps, batches socket writes with `TCP_NODELAY`, and flushes each complete update immediately. No option is required. |
| Idle capture | Suspends periodic capture when there are no clients. The first update after reconnect waits for a fresh capture; initial probing still occurs at startup. |
| ZRLE | Adds RFB encoding 16 with lossless solid, packed-palette and raw CPIXEL tiles, a persistent zlib stream per connection and a configurable fixed compression level. Clients without ZRLE receive RAW. |
| Capture-only mode | Adds `--no-input` to disable virtual input device creation and injection. |
| Safer default | Binds to `127.0.0.1` instead of all interfaces; includes a generic loopback-only systemd example. |

No proprietary GPU driver modifications or compositor-specific patches are
required by this project. An active, readable display is required; this
program does not create a virtual monitor or force an EDID.

## Prebuilt release archives

Downstream version tags (for example, `v0.2.10-downstream.1`) trigger a
GitHub Actions release build. When all four target builds succeed, a
prerelease provides archives for Linux x86_64, AArch64, ARMv7 hard-float
and RISC-V 64-bit, together with `SHA256SUMS`. Each archive contains the
executable and MIT license. Cross-compilation does not establish runtime
compatibility; check your architecture and glibc version.

Download the appropriate archive and `SHA256SUMS` from the repository's
Releases page. For example, on an x86_64 machine:

```sh
sha256sum --ignore-missing -c SHA256SUMS
tar -xzf kmsvnc-x86_64-unknown-linux-gnu.tar.gz
./kmsvnc --help
sudo install -m 0755 kmsvnc /usr/local/bin/kmsvnc
```

Only install an archive after its checksum passes. If no compatible
release is available, build from source as described below.

## Build from source

Requirements:

- Linux with a suitable KMS/DRM primary card or fbdev device.
- A recent stable Rust and Cargo toolchain, and a native linker.
- Appropriate DRM access at runtime; privileged framebuffer queries may
  require `CAP_SYS_ADMIN`. Input injection also requires access to `/dev/uinput`.

Install Rust using [rustup](https://rustup.rs/) or your distribution's packages.
For a source checkout of this repository:

```sh
cargo test --locked
cargo build --release --locked
./target/release/kmsvnc --help
```

The output executable is `target/release/kmsvnc`. The build and unit tests
do not require an active GPU. Optionally install the binary system-wide:

```sh
sudo install -m 0755 target/release/kmsvnc /usr/local/bin/kmsvnc
```

Do not use `cargo install kmsvnc` to obtain this downstream: that name
refers to the upstream crates.io package. This checkout is not published
to crates.io. A source checkout can also be installed with
`cargo install --path . --locked`.

See [BUILDING.md](BUILDING.md) for additional development checks.

## Usage

### 1. Local desktop capture

From the source checkout (or use the installed executable):

```sh
sudo ./target/release/kmsvnc
```

Connect a VNC viewer to `127.0.0.1:5900` on the same machine.
The server defaults to loopback, 30 FPS maximum and ZRLE level 3.
On a machine that supports it, the server can capture an active
X11 or Wayland desktop, including accessible login/lock screens.

### 2. Remote desktop over SSH

Run the server as above. On the remote viewer machine:

```sh
ssh -N -L 5901:127.0.0.1:5900 user@linux-host.example
```

Replace `user@linux-host.example` with your own SSH login and host.
Connect the VNC viewer to local TCP port 5901 (for TigerVNC, use
`127.0.0.1::5901`). Keep the SSH session open.
An authenticated, encrypted remote-desktop gateway is another option.

### 3. Choose a GPU or framebuffer

```sh
ls -l /dev/dri/by-path
ls -l /dev/dri/card*
```

By default kmsvnc probes DRM primary cards for an active output and
falls back to fbdev when DRM detection fails. To choose a device explicitly:

```sh
sudo ./target/release/kmsvnc --device /dev/dri/card0 --fps 15
```

Replace `card0` with your actual primary card; preferably use its persistent
`/dev/dri/by-path/` card symlink if available. Render-only nodes
(`renderD*`) are not scanout devices. Alternatively, select a readable
fbdev device with `--device /dev/fb0` where supported.

#### Optional GPU readback

Start with the default CPU path. If capture is slow, compare the same desktop
and device with `--gpu-readback` enabled:

```sh
sudo ./target/release/kmsvnc --device /dev/dri/card0 --gpu-readback --log-level debug
```

This option is off by default and applies to DRM capture only. It loads the
system EGL, OpenGL ES and GBM libraries at runtime, copies a supported
single-plane RGB scanout on the selected GPU, then reads the snapshot into
system memory. It is not tied to a GPU vendor; support and performance depend
on the driver and framebuffer format. If the GPU backend is unavailable,
kmsvnc tries CPU capture, which still needs a supported framebuffer layout.
This option does not enable GPU video encoding or change VNC compression.
See [Troubleshooting](TROUBLESHOOTING.md#gpu-readback-falls-back-or-does-not-help)
for log checks.

### 4. Compression and performance

```sh
# Fixed lossless ZRLE, moderate CPU/bandwidth trade-off
sudo ./target/release/kmsvnc --fps 15 --compression-level 3

# Force RAW encoding for debugging or a fast trusted local connection
sudo ./target/release/kmsvnc --compression-level=-1
```

| Compression level | Meaning |
| --- | --- |
| -1 | Always RAW (uncompressed RFB pixels) |
| 0 | ZRLE tile encoding with DEFLATE level 0 |
| 1–9 | Fixed ZRLE DEFLATE level; higher levels generally cost more CPU |
| 3 (default) | Balanced starting point |

ZRLE is used only when advertised by the viewer. It is lossless at the
negotiated RFB pixel format; converting a 10-bit framebuffer to 8-bit
channels or requesting a lower-depth pixel format can reduce precision.
The compression level is fixed, not an adaptive bitrate policy.
Dirty-tile merging, batched writes and `TCP_NODELAY` are always enabled,
with or without `--gpu-readback`. Each framebuffer update is flushed as soon
as it is complete; no server or viewer setting is needed.
For large desktops, try 15 FPS before raising the capture rate.
A 5120×2160 32-bit frame occupies 42.19 MiB before compression; dynamic
content may cost substantially more CPU and bandwidth than a static desktop.

### 5. Capture without remote input

```sh
sudo ./target/release/kmsvnc --no-input --port 5901
```

This prevents uinput device creation and input injection. It still exposes
the captured screen to connected viewers and requires secure access control.

### 6. Run as a systemd service

After building, review the example unit before installing it:

```sh
sudo install -m 0755 target/release/kmsvnc /usr/local/bin/kmsvnc
sudo install -m 0644 deploy/kmsvnc.service /etc/systemd/system/kmsvnc.service
sudo systemctl daemon-reload
sudo systemctl enable --now kmsvnc.service
systemctl status kmsvnc.service
```

The example binds to loopback and restarts on failure, including the
intentional exit when a display mode-size change is detected. The viewer
must reconnect to negotiate the new framebuffer dimensions.
See [deploy/README.md](deploy/README.md) for device selection, service
overrides and removal. Keep machine-specific settings outside the repository.

## Command-line options

| Option | Default | Purpose |
| --- | --- | --- |
| `-d, --device <path>` | auto | DRM primary card or fbdev device |
| `--gpu-readback` | off | Try GPU-assisted DRM snapshot capture before CPU mmap |
| `-p, --port <port>` | 5900 | TCP listening port |
| `-f, --fps <fps>` | 30 | Maximum target capture rate; actual FPS may be lower |
| `-l, --listen <address>` | 127.0.0.1 | Listening address |
| `--compression-level <level>` | 3 | Fixed ZRLE level 0–9; -1 forces RAW |
| `--no-input` | off | Capture only, without uinput injection |
| `--log-level <level>` | info | off, error, warn, info, debug, trace |
| `--password <password>` | none | Optional legacy VNC DES authentication |
| `-h, --help` | — | Show CLI help |

Application logs are written to stdout in a fixed, single-line format.
Illustrative example:

```text
<6>2026-01-01T00:00:00.000000Z INFO kmsvnc: VNC server listening on 127.0.0.1:5900
```

Each record contains a syslog severity prefix, UTC timestamp, severity, module
and message. ANSI colors are disabled and control characters are escaped.
The prefix is consumed by systemd journal streams (error=3, warn=4, info=6,
debug/trace=7); ordinary stdout captures retain it. Set verbosity only with
`--log-level`; environment variables do not control the application log filter.

For diagnostic logging:

```sh
sudo ./target/release/kmsvnc --no-input --log-level debug
journalctl -u kmsvnc.service -b
```

Debug logs can include device paths, connection endpoints and other
environment details. Redact private information before sharing logs.

## Security

**Do not expose unauthenticated or unencrypted RFB to untrusted networks.**
The default is loopback-only. RFB security type 2 uses legacy DES
challenge-response, considers only the first eight password bytes, and
does not encrypt screen or input traffic. The password argument may also
appear in process listings or service diagnostics.

Use an encrypted tunnel or gateway. Running as root or granting
`CAP_SYS_ADMIN` and uinput access has significant security implications.
This program captures the active desktop and can control it; it does not
provide per-user authorization or session isolation.
See [SECURITY.md](SECURITY.md).

## Compatibility

Builds and unit tests do not establish live display compatibility or
performance. Verify operation on the target hardware. Capture rate depends
on GPU and driver behavior, CPU, memory bandwidth, scene complexity, viewer
and network.

## Known limitations

- Only the first active output of the selected device is captured.
- Unsupported tiled/compressed/multiplane layouts are rejected. Intel
  X-tiling support is specifically for XR30, not arbitrary modifiers.
- Rapid page flips can cause skipped captures. Retaining the previous
  good frame mitigates transient disruptions but does not guarantee
  tear-free capture or immediate recovery.
- Resolution changes require server restart and viewer reconnection;
  idle capture means a change may be detected only on the next connection.
- Full-frame copying and per-client dirty comparisons still have CPU and
  memory-bandwidth costs at high resolutions.
- Clipboard forwarding, native TLS, and built-in account management
  are not implemented. Multiple clients share the same desktop/input.
- Long-duration dynamic 5K, multi-output, and broader hardware testing
  remain future work.

See [TROUBLESHOOTING.md](TROUBLESHOOTING.md) for common failures.
For development, run locked tests and builds before submitting patches;
keep machine-specific configuration, credentials and raw logs private.

## License and attribution

[MIT](LICENSE). Original project and copyright: Tasuku Suzuki.
The upstream history and copyright notice are retained. Downstream
modifications are distributed under the same license.
