# kmsvnc — downstream edition

A lightweight Linux VNC server that captures an active KMS/DRM framebuffer
and forwards keyboard and pointer input through uinput, without depending
on an X11 or Wayland screen-sharing API.

This is an independent MIT-licensed downstream of
[signal-slot/kmsvnc](https://github.com/signal-slot/kmsvnc), based on upstream
v0.2.10 plus commit `e2bd05c8f0422357782ee4a0f069946ae11d3012`.
It is not an official upstream release.

## Features

- DRM PRIME/mmap capture, dumb-buffer and fbdev fallbacks where supported.
- DRM master release for coexistence with desktop compositors.
- Absolute pointer, keyboard and wheel input; capture-only mode.
- Linear XRGB8888, ARGB8888, XBGR8888, ABGR8888 and RGB565;
  Intel X-tiled XR30 support for the tested layout.
- DMA-BUF identity-based bounded mapping cache and transient GEM handle cleanup.
- Independent per-client 64×64 dirty-tile tracking; capture suspended when idle.
- Lossless ZRLE (fixed DEFLATE level 3 by default) and RAW fallback.
- RFB pixel-format negotiation and optional legacy VNC authentication.
- Automatic restart via a supervisor when the active display size changes.

## Build and run

Build this downstream from its source checkout, not the upstream crates.io
package. See [BUILDING.md](BUILDING.md).

```sh
cargo build --release --locked
sudo ./target/release/kmsvnc --listen 127.0.0.1
```

Connect a VNC viewer to `127.0.0.1:5900`. For remote use, create an SSH tunnel
from the client machine:

```sh
ssh -N -L 5900:127.0.0.1:5900 user@linux-host
```

Choose a local port other than 5900 if it is already in use.
To select a GPU explicitly, pass `--device /dev/dri/by-path/<your-card-link>`.
Find your actual device with `ls -l /dev/dri/by-path`.
For persistent deployment, see [deploy/README.md](deploy/README.md).

## Options

| Option | Default | Purpose |
| --- | --- | --- |
| `--device <path>` | auto | DRM primary card or fbdev device |
| `--port <port>` | 5900 | TCP port |
| `--listen <address>` | 127.0.0.1 | Bind address |
| `--fps <fps>` | 30 | Maximum target capture rate |
| `--compression-level <level>` | 3 | ZRLE level 0–9; -1 forces RAW |
| `--no-input` | off | Do not create or inject uinput devices |
| `--password <password>` | none | Legacy VNC DES authentication |

Level 0 still uses ZRLE tile encoding without DEFLATE compression; a client
that does not advertise ZRLE receives RAW. Run `--help` for the full CLI.
Set `RUST_LOG=debug` for troubleshooting.

## Security and limitations

**Do not expose an unauthenticated or unencrypted RFB port to untrusted
networks.** This downstream defaults to loopback. See [SECURITY.md](SECURITY.md).

- Captures an active scanout, including the login/lock screen where accessible;
  it does not create a virtual display by itself.
- Uses the first active output of the selected device.
- DRM capture depends on hardware, driver, privileges, and framebuffer layout.
  Unsupported modifiers are rejected; not all GPUs or desktop configurations work.
- Resolution changes currently require server restart and client reconnection.
- Capture can skip frames during rapid page flips; no guaranteed frame rate.
- No clipboard forwarding, TLS, or built-in user/account management.
- Keyboard and pointer permissions allow control of the local desktop.

## Validation status

Locally exercised with Intel X-tiled XR30 (1400×900) and VirtIO linear
XRGB8888 (up to 5120×2160 at a configured 15 FPS), including RAW/ZRLE and
static incremental updates. The 5K test was a short loopback smoke test,
not a sustained dynamic-motion benchmark. Other devices, multi-output
arrangements and long-duration stress cases require further testing.

See [TROUBLESHOOTING.md](TROUBLESHOOTING.md) for common failures.

## License and attribution

[MIT](LICENSE). Original project and copyright: Tasuku Suzuki.
Upstream history and copyright notice are retained. Downstream modifications
are distributed under the same license.
