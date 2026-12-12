mod config;
mod frame_diff;
mod input;
mod kms;
mod logging;
mod vnc;

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use config::Config;
use kms::capture;
use kms::fbdev::FbdevCapture;
use vnc::server::{self, InputEvent};

/// A boxed capture function: each call returns one BGRA frame.
type CaptureFn = Box<dyn FnMut() -> Result<Vec<u8>> + Send>;

/// Try to set up DRM capture for a specific card path.
fn try_drm_capture(path: &str, gpu_readback: bool) -> Result<(u32, u32, Vec<u8>, CaptureFn)> {
    let (card, outputs) = capture::open_card_path(path)?;
    let output = &outputs[0];
    let width = output.width;
    let height = output.height;
    tracing::info!("Output: {} ({}x{})", output.connector_name, width, height);
    let mut capturer = capture::Capturer::new(card, output, gpu_readback);
    let initial_data = capturer.capture()?;
    let capture_fn: CaptureFn = Box::new(move || capturer.capture());
    Ok((width, height, initial_data, capture_fn))
}

/// Try to set up fbdev capture for a specific device path.
fn try_fbdev_capture(path: &str) -> Result<(u32, u32, Vec<u8>, CaptureFn)> {
    let fbdev = FbdevCapture::open(path)?;
    let width = fbdev.width();
    let height = fbdev.height();
    let initial_data = fbdev.capture_frame()?;
    let capture_fn: CaptureFn = Box::new(move || fbdev.capture_frame());
    Ok((width, height, initial_data, capture_fn))
}

/// Set up capture with fallback chain: DRM (PRIME/dumb) -> fbdev.
fn setup_capture(config: &Config) -> Result<(u32, u32, Vec<u8>, CaptureFn)> {
    if let Some(ref path) = config.device {
        // User specified a device — try as DRM first, then as fbdev
        match try_drm_capture(path, config.gpu_readback) {
            Ok(result) => return Ok(result),
            Err(drm_err) => {
                tracing::debug!("DRM capture failed for {path}: {drm_err}");
                match try_fbdev_capture(path) {
                    Ok(result) => return Ok(result),
                    Err(fb_err) => {
                        bail!("Cannot use {path} as DRM ({drm_err:#}) or fbdev ({fb_err:#})");
                    }
                }
            }
        }
    }

    // Auto-detect: try all DRM cards first
    match capture::open_card() {
        Ok((card, outputs)) => {
            let output = &outputs[0];
            let width = output.width;
            let height = output.height;
            tracing::info!("Output: {} ({}x{})", output.connector_name, width, height);
            let mut capturer = capture::Capturer::new(card, output, config.gpu_readback);
            let initial_data = capturer.capture()?;
            let capture_fn: CaptureFn = Box::new(move || capturer.capture());
            return Ok((width, height, initial_data, capture_fn));
        }
        Err(drm_err) => {
            tracing::debug!("DRM auto-detect failed: {drm_err}");
        }
    }

    // Fall back to fbdev
    let mut fb_entries: Vec<_> = fs::read_dir("/dev")
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("fb")))
        .collect();
    fb_entries.sort_by_key(|e| e.file_name());

    for entry in &fb_entries {
        let path = entry.path();
        let path_str = path.to_string_lossy();
        match try_fbdev_capture(&path_str) {
            Ok(result) => return Ok(result),
            Err(e) => {
                tracing::debug!("fbdev {path_str} failed: {e}");
            }
        }
    }

    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<binary>".into());
    bail!(
        "No usable capture device found. Tried all /dev/dri/card* (DRM) \
         and /dev/fb* (fbdev). Ensure a display is active and the process \
         has CAP_SYS_ADMIN (try: sudo setcap cap_sys_admin+ep {exe})"
    )
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let config = Config::parse();
    logging::init(config.log_level);

    match run(config).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("Fatal error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(config: Config) -> Result<()> {
    check_permissions();

    let (width, height, initial_data, capture_fn) = setup_capture(&config)?;

    // Frame channel: latest full BGRA buffer
    let (frame_tx, frame_rx) = watch::channel(Arc::new(initial_data));

    // Input event channel
    let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(256);

    // Shutdown flag for the capture loop
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_capture = shutdown.clone();

    // Count active connections, including handshakes. A drop guard also
    // releases the count on aborted or failed client tasks.
    let clients = Arc::new(AtomicUsize::new(0));
    let capture_clients = clients.clone();
    // Spawn capture loop
    let fps = config.fps.max(1);
    let capture_handle = tokio::task::spawn_blocking(move || {
        capture_loop(capture_fn, frame_tx, fps, shutdown_capture, capture_clients)
    });

    // Spawn input handler
    let no_input = config.no_input;
    let input_handle = tokio::spawn(async move {
        if no_input {
            while input_rx.recv().await.is_some() {}
        } else {
            input_loop(&mut input_rx, width, height).await;
        }
    });

    // Share password across client tasks
    let compression_level = u32::try_from(config.compression_level).ok();
    let password = Arc::new(config.password);

    // VNC server listen loop
    let addr = format!("{}:{}", config.listen, config.port);
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("Failed to bind to {addr}"))?;
    tracing::info!("VNC server listening on {addr}");

    // Graceful shutdown on Ctrl+C
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        tracing::info!("Shutting down...");
        let _ = shutdown_tx.send(()).await;
    });

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let (stream, peer) = accept?;
                tracing::info!("VNC client connected: {peer}");
                let frame_rx = frame_rx.clone();
                let input_tx = input_tx.clone();
                let password = password.clone();
                let w = width as u16;
                let h = height as u16;
                let client = ClientGuard::new(clients.clone());
                tokio::spawn(async move {
                    let _client = client;
                    if let Err(e) = server::handle_client(stream, w, h, frame_rx, input_tx, password.as_deref(), compression_level).await {
                        tracing::info!("Client {peer} disconnected: {e}");
                    }
                });
            }
            _ = shutdown_rx.recv() => {
                break;
            }
        }
    }

    // Signal capture loop to stop and wait for it
    shutdown.store(true, Ordering::Relaxed);
    drop(input_tx);
    input_handle.abort();
    let _ = capture_handle.await;

    Ok(())
}

struct ClientGuard(Arc<AtomicUsize>);
impl ClientGuard {
    fn new(clients: Arc<AtomicUsize>) -> Self {
        clients.fetch_add(1, Ordering::Relaxed);
        Self(clients)
    }
}
impl Drop for ClientGuard {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

fn capture_loop(
    mut capture_fn: CaptureFn,
    frame_tx: watch::Sender<Arc<Vec<u8>>>,
    fps: u32,
    shutdown: Arc<AtomicBool>,
    clients: Arc<AtomicUsize>,
) {
    let frame_interval = Duration::from_micros(1_000_000 / fps as u64);

    loop {
        if shutdown.load(Ordering::Relaxed) {
            tracing::debug!("Capture loop shutting down");
            break;
        }

        if clients.load(Ordering::Relaxed) == 0 {
            // Keep the latency bound to one normal capture interval on connect.
            std::thread::sleep(frame_interval.min(Duration::from_millis(50)));
            continue;
        }
        let start = Instant::now();

        match capture_fn() {
            Ok(data) => {
                // Send full frame; receivers do their own diffing
                if frame_tx.send(Arc::new(data)).is_err() {
                    break; // All receivers dropped
                }
            }
            Err(e) => {
                let message = e.to_string();
                if message.starts_with("DISPLAY_MODE_CHANGED:") {
                    tracing::warn!("{message}; restarting kmsvnc to renegotiate framebuffer size");
                    std::process::exit(75);
                }

                tracing::warn!("Capture failed: {e}");
                // Keep the last good frame during transient CRTC handoffs.
                // Do not publish the startup framebuffer again, or the remote
                // viewer can flash back to the GDM greeter during login.
                frame_tx.send_modify(|_| {});
            }
        }

        let elapsed = start.elapsed();
        if elapsed < frame_interval {
            std::thread::sleep(frame_interval - elapsed);
        }
    }
}

async fn input_loop(input_rx: &mut mpsc::Receiver<InputEvent>, width: u32, height: u32) {
    let mut mouse = match input::mouse::VirtualMouse::new(width, height) {
        Ok(m) => Some(m),
        Err(e) => {
            tracing::warn!("Failed to create virtual pointer: {e}");
            tracing::warn!("Pointer input will be disabled");
            None
        }
    };

    let keyboard = match input::keyboard::VirtualKeyboard::new() {
        Ok(k) => Some(k),
        Err(e) => {
            tracing::warn!("Failed to create virtual keyboard: {e}");
            tracing::warn!("Keyboard input will be disabled");
            None
        }
    };

    while let Some(event) = input_rx.recv().await {
        match event {
            InputEvent::Pointer { button_mask, x, y } => {
                if let Some(ref mut m) = mouse {
                    if let Err(e) = m.handle_pointer(button_mask, x, y) {
                        tracing::warn!("Pointer event error: {e}");
                    }
                }
            }
            InputEvent::Key { down, keysym } => {
                if let Some(ref k) = keyboard {
                    if let Err(e) = k.handle_key(down, keysym) {
                        tracing::warn!("Key event error: {e}");
                    }
                }
            }
        }
    }
}

/// Check for required capabilities and permissions, warn early on problems.
fn check_permissions() {
    if !has_cap_sys_admin() {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<binary>".into());
        tracing::warn!(
            "Process lacks CAP_SYS_ADMIN — DRM framebuffer access will likely fail. \
             Run as root or: sudo setcap cap_sys_admin+ep {exe}"
        );
    }

    match std::fs::metadata("/dev/uinput") {
        Ok(meta) => {
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/uinput")
            {
                Ok(_) => {}
                Err(_) => {
                    tracing::warn!(
                        "/dev/uinput is not writable — input forwarding will be disabled. \
                         Fix: sudo usermod -aG input $USER (then re-login), \
                         or: sudo chmod 0660 /dev/uinput"
                    );
                }
            }
            let _ = meta;
        }
        Err(_) => {
            tracing::warn!(
                "/dev/uinput does not exist — input forwarding will be disabled. \
                 Fix: sudo modprobe uinput"
            );
        }
    }
}

/// Check whether the current process has CAP_SYS_ADMIN in its effective set.
fn has_cap_sys_admin() -> bool {
    let status = match std::fs::read_to_string("/proc/self/status") {
        Ok(s) => s,
        Err(_) => return false,
    };
    for line in status.lines() {
        if let Some(hex) = line.strip_prefix("CapEff:\t") {
            let caps = match u64::from_str_radix(hex.trim(), 16) {
                Ok(v) => v,
                Err(_) => return false,
            };
            return (caps & (1 << 21)) != 0;
        }
    }
    false
}
