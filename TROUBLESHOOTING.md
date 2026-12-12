# Troubleshooting

## `sudo: kmsvnc: command not found`

`sudo` uses a restricted `secure_path` that typically doesn't include `~/.cargo/bin`. Use `$(which kmsvnc)` to resolve the full path before passing it to sudo:

```bash
sudo "$(command -v kmsvnc)" --listen 127.0.0.1
```

## "No DRI card with active outputs found"

- Ensure `/dev/dri/card*` devices exist. If not, check that the GPU driver is loaded (`lsmod | grep drm`).
- The process needs `CAP_SYS_ADMIN` to read framebuffer handles. Run as root or grant the capability:
  ```bash
  sudo setcap cap_sys_admin+ep $(which kmsvnc)
  ```

## "Framebuffer has unsupported modifier"

The CPU capture path does not recognize the scanout layout. While some tiled
layouts are supported, arbitrary tiled or compressed layouts are not. Try
`--gpu-readback` if the graphics driver can import the scanout. Otherwise,
use a linear scanout if your compositor supports it, or select another DRM
device with an active output.

## GPU readback falls back or does not help

- Use `--log-level debug` and look for `Imported scanout for GPU readback`.
  If `GPU readback unavailable; using CPU capture` appears, the GPU path has
  been disabled for that capture session. Check the accompanying reason.
- Verify the system EGL, OpenGL ES and GBM libraries are present and that the
  selected DRM card has an active output. A software renderer is not used for
  GPU readback. Some drivers cannot import their active scanout.
- Compare with and without `--gpu-readback` using the same device, resolution,
  FPS and compression level. Keep it off if it is unsupported or slower.
  RFB rectangle merging and batched writes remain active either way.

## Black screen or "Capture failed" in logs

- The CRTC's framebuffer may have changed format or become inaccessible. Run with `--log-level debug` to see the detected DRM format and modifier.
- If using NVIDIA proprietary drivers, KMS capture may not be supported. Use `nouveau` or a different GPU.

## Mouse/keyboard input not working

- Check that `/dev/uinput` exists: `ls -l /dev/uinput`. If missing, load the module:
  ```bash
  sudo modprobe uinput
  ```
- Check write permission. Either run as root or add your user to the `input` group:
  ```bash
  sudo usermod -aG input $USER
  ```
  Re-login is required after adding the group.
- Verify the virtual devices were created: `libinput list-devices` should list `kmsvnc-pointer` with `Capabilities: pointer` and `kmsvnc-keyboard` with `Capabilities: keyboard`.
- Both devices should be attached to `seat0`; check with `loginctl seat-status seat0`.

## GDM/GNOME cannot start while kmsvnc is running

The primary DRM node automatically grants DRM master to the first opener. kmsvnc releases that master lock immediately after probing the active output, allowing GDM/Mutter to take ownership while kmsvnc keeps privileged read access to the framebuffer. If GNOME still reports `Failed to open gpu ... EBUSY`, verify you are running a build that logs `Released DRM master on /dev/dri/card*` when kmsvnc starts before GDM.

## "PRIME export failed" / dumb buffer fallback

Some DRM drivers (e.g., `simpledrm`, `vkms`) don't support PRIME fd export. kmsvnc automatically falls back to dumb buffer mmap in this case. Run with `--log-level debug` to see which path is used.

## Using fbdev instead of DRM

If DRM is unavailable (no `/dev/dri/card*` devices, or no GPU driver loaded), kmsvnc falls back to the Linux framebuffer device (`/dev/fb0`). You can also force fbdev explicitly:

```bash
sudo kmsvnc --device /dev/fb0 --listen 127.0.0.1
```

Note: fbdev does not require `CAP_SYS_ADMIN`, but the device file must be readable.

## "Address already in use" when starting

Another process is using port 5900. Either stop it or use a different port:

```bash
kmsvnc --port 5901 --listen 127.0.0.1
```

## Wrong colors in VNC viewer

Run with `--log-level info` and check the "Client SetPixelFormat" log line. The server should convert pixels to the client's requested format automatically. If colors are still wrong, the DRM framebuffer may be in an unsupported format — check the `FB2: format=...` debug log.

## Resolution changes and transient page flips

A DRM mode-size change causes the current process to exit with status 75.
A supervisor such as the example systemd unit restarts it; reconnect the VNC
client to negotiate the new size. With no clients, capture is suspended, so
mode changes may only be detected on the next connection. A transient page
flip race keeps the previous good frame instead of sending a startup image.
Repeated capture failures warrant investigation.

## Network access

The downstream default is loopback-only. For remote access use SSH port
forwarding or an authenticated, encrypted gateway. RFB authentication is
legacy DES challenge-response (only the first eight password bytes matter);
it does not encrypt the session. Do not expose the service directly to the
Internet. Treat CAP_SYS_ADMIN, uinput access, and root as highly privileged.
