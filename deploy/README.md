# Example systemd deployment

Review the example before installing it. It assumes an existing active
KMS display and an administrator-managed Linux host. It does not change
GPU settings, EDID, display modes, or install any hardware-specific rules.

```sh
sudo install -m 0755 target/release/kmsvnc /usr/local/bin/kmsvnc
sudo install -m 0644 deploy/kmsvnc.service /etc/systemd/system/kmsvnc.service
sudo systemctl daemon-reload
sudo systemctl enable --now kmsvnc.service
```

The default is loopback-only and uses automatic DRM/fbdev selection.
If necessary, use `sudo systemctl edit kmsvnc.service` and replace
`ExecStart` in a drop-in:

```ini
[Service]
ExecStart=
ExecStart=/usr/local/bin/kmsvnc --device /dev/dri/by-path/REPLACE_WITH_YOUR_CARD --listen 127.0.0.1 --port 5900 --fps 15 --log-level info
```

Replace the placeholder with a real primary card symlink on your system.
Reload and restart after changing the drop-in. Keep private deployment
overrides outside the repository. Use SSH forwarding or a secure gateway
for remote access. The example runs as root because DRM and uinput access
may require elevated privileges; review the implications before installing.
When no active display is available it retries after five seconds.

```sh
systemctl status kmsvnc.service
journalctl -u kmsvnc.service -b
journalctl -u kmsvnc.service -p warning -b
```

To uninstall this example, disable/stop the unit, remove the installed
unit and binary if no other service uses them, then reload systemd.
