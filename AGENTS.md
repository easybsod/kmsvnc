# Downstream maintenance

Keep a reviewable patch stack on the upstream base. Preserve original
copyright and license notices. Never commit credentials, private deployment
configuration, logs, generated binaries, or personal data. Keep private
deployment notes outside the published tree.

Prioritize correctness, low latency and safe DRM resource lifetime over
maximum FPS. Preserve per-client frame state, bounded DMA-BUF mappings,
transient CRTC handling, Intel XR30 support and uinput semantics. Do not
fall back to a stale startup framebuffer. Keep the default bind on loopback.

Run locked unit tests and release builds. Check formatting and clippy when
available. Test runtime behavior on a separate port without changing
production display state or injecting input without authorization.
Keep changes focused; do not push or deploy without permission.
