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

## "Framebuffer has non-linear modifier"

The GPU is using a tiled/compressed framebuffer layout that cannot be read via mmap. This is common with Intel and AMD GPUs using modifiers like `I915_FORMAT_MOD_Y_TILED`. Possible workarounds:

- Force the compositor to use a linear framebuffer (e.g., `KWIN_DRM_NO_MODIFIERS=1` for KDE)
- Try a different DRM device with `--device /dev/dri/card1`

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
