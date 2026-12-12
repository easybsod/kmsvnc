use std::ffi::c_void;
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::ptr;

use anyhow::{bail, Context, Result};
use drm::control::{connector, crtc, framebuffer, Device as ControlDevice};
use drm::Device as _;
use drm_fourcc::{DrmFourcc, DrmModifier};
use rustix::mm::{self, MapFlags, ProtFlags};

use super::card::Card;
use super::gpu_readback::{FrameInfo, GpuReadback, ScanoutChanged};
use super::nvidia::BlockLinear;
use super::pixel_format;

fn exe_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "<binary>".into())
}

/// Active output: connector -> encoder -> CRTC chain.
pub struct ActiveOutput {
    pub connector_name: String,
    pub crtc_handle: crtc::Handle,
    pub width: u32,
    pub height: u32,
}

/// Open the first DRI card that has connected outputs.
pub fn open_card() -> Result<(Card, Vec<ActiveOutput>)> {
    let mut entries: Vec<_> = fs::read_dir("/dev/dri")?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in &entries {
        let path = entry.path();
        let path_str = path.to_string_lossy();
        let card = match Card::open(&path_str) {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("Cannot open {path_str}: {e}");
                continue;
            }
        };

        match probe_outputs(&card) {
            Ok(outputs) if !outputs.is_empty() => {
                tracing::info!(
                    "KMS: using {path_str} with {} active output(s)",
                    outputs.len()
                );
                return Ok((card, outputs));
            }
            Ok(_) => {
                tracing::debug!("{path_str}: no active outputs");
            }
            Err(e) => {
                tracing::debug!("{path_str}: probe failed: {e}");
            }
        }
    }

    bail!(
        "No DRI card with active outputs found. \
         Ensure /dev/dri/card* exists and the process has CAP_SYS_ADMIN \
         (try: sudo setcap cap_sys_admin+ep {})",
        exe_path()
    )
}

/// Open a specific DRI card by path.
pub fn open_card_path(path: &str) -> Result<(Card, Vec<ActiveOutput>)> {
    let card = Card::open(path).with_context(|| format!("Cannot open {path}"))?;
    let outputs = probe_outputs(&card)?;
    if outputs.is_empty() {
        bail!("{path}: no active outputs found");
    }
    tracing::info!("KMS: using {path} with {} active output(s)", outputs.len());
    Ok((card, outputs))
}

fn probe_outputs(card: &Card) -> Result<Vec<ActiveOutput>> {
    let res = card.resource_handles()?;
    let mut outputs = Vec::new();

    for &conn_h in res.connectors() {
        let conn = card.get_connector(conn_h, false)?;
        if conn.state() != connector::State::Connected {
            continue;
        }

        let enc_h = match conn.current_encoder() {
            Some(h) => h,
            None => continue,
        };
        let enc = card.get_encoder(enc_h)?;
        let crtc_h = match enc.crtc() {
            Some(h) => h,
            None => continue,
        };
        let crtc_info = card.get_crtc(crtc_h)?;
        let mode = match crtc_info.mode() {
            Some(m) => m,
            None => continue,
        };
        if crtc_info.framebuffer().is_none() {
            continue;
        }

        let (w, h) = mode.size();
        outputs.push(ActiveOutput {
            connector_name: format!("{conn}"),
            crtc_handle: crtc_h,
            width: w as u32,
            height: h as u32,
        });
    }

    Ok(outputs)
}

// ---------------------------------------------------------------------------
// Persistent DRM capturer with mmap cache
// ---------------------------------------------------------------------------

const MAX_CACHE_ENTRIES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Linear,
    IntelXTiled,
    Nvidia(BlockLinear),
}

impl Layout {
    fn from_modifier(modifier: Option<DrmModifier>, nouveau_mmap: bool) -> Result<Self> {
        match modifier {
            None | Some(DrmModifier::Linear) => Ok(Self::Linear),
            Some(DrmModifier::I915_x_tiled) => Ok(Self::IntelXTiled),
            Some(modifier) => {
                if !nouveau_mmap { bail!("Framebuffer has unsupported modifier ({modifier:?})"); }
                BlockLinear::from_modifier(modifier.into())
                    .map(Self::Nvidia)
                    .with_context(|| format!("Framebuffer has unsupported modifier ({modifier:?})"))
            }
        }
    }
}

struct CachedBuffer {
    identity: (u64, u64),
    ptr: *mut c_void,
    size: usize,
    format: DrmFourcc,
    pitch: u32,
    layout: Layout,
    _prime_fd: fs::File,
}

pub struct Capturer {
    card: Card,
    crtc_handle: crtc::Handle,
    width: u32,
    height: u32,
    use_fb2: Option<bool>,
    nouveau_mmap: bool,
    gpu_requested: bool,
    gpu: Option<GpuReadback>,
    cache: Vec<CachedBuffer>,
}

// SAFETY: The mmap pointers in CachedBuffer are read-only and their backing
// resources (prime fd or card fd) are kept alive by Capturer.
unsafe impl Send for Capturer {}

impl Capturer {
    pub fn new(card: Card, output: &ActiveOutput, gpu_readback: bool) -> Self {
        let nouveau_mmap = card.get_driver()
            .is_ok_and(|driver| driver.name() == std::ffi::OsStr::new("nouveau"));
        Self {
            crtc_handle: output.crtc_handle,
            width: output.width,
            height: output.height,
            use_fb2: None,
            nouveau_mmap,
            gpu_requested: gpu_readback,
            gpu: None,
            cache: Vec::new(),
            card,
        }
    }

    pub fn capture(&mut self) -> Result<Vec<u8>> {
        // CPU mappings are checked after the copy. The GPU backend checks at
        // completed GPU-snapshot time, before reading its independent buffer.
        // Retry source races without weakening either path's validation.
        for _ in 0..3 {
            let crtc_info = self
                .card
                .get_crtc(self.crtc_handle)
                .context("Failed to get CRTC")?;
            let mode = crtc_info.mode().context("CRTC has no active mode")?;
            let (mode_width, mode_height) = mode.size();
            if mode_width as u32 != self.width || mode_height as u32 != self.height {
                bail!(
                    "DISPLAY_MODE_CHANGED: {}x{} -> {}x{}",
                    self.width,
                    self.height,
                    mode_width,
                    mode_height
                );
            }

            // Never fall back to the framebuffer that happened to be active when
            // kmsvnc started. During the GDM -> user-session handoff the CRTC can
            // temporarily have no framebuffer; showing the startup framebuffer in
            // that window makes the remote view flash back to the greeter.
            let fb_handle = crtc_info
                .framebuffer()
                .context("CRTC has no active framebuffer")?;
            let (frame, gpu_snapshot) = match self.capture_framebuffer(fb_handle) {
                Ok(frame) => frame,
                Err(error) if error.is::<ScanoutChanged>() => continue,
                Err(error) => return Err(error),
            };

            let verify = self
                .card
                .get_crtc(self.crtc_handle)
                .context("Failed to verify CRTC after capture")?;
            if gpu_snapshot {
                // The source FB/mode was checked immediately after GPU copy
                // completion. Later page flips cannot alter the owned snapshot.
                // Still refuse missing scanout or a changed mode after readback.
                let mode = verify.mode().context("CRTC has no active mode after GPU readback")?;
                let (w, h) = mode.size();
                if u32::from(w) != self.width || u32::from(h) != self.height {
                    bail!("DISPLAY_MODE_CHANGED: {}x{} -> {}x{}", self.width, self.height, w, h);
                }
                if verify.framebuffer().is_some() { return Ok(frame); }
            } else if verify.framebuffer() == Some(fb_handle) {
                return Ok(frame);
            }
        }

        bail!("CRTC framebuffer kept flipping during capture")
    }

    // The boolean identifies an owned GPU snapshot whose source was validated
    // at GPU-copy completion, before the independent CPU readback.
    fn capture_framebuffer(&mut self, fb_handle: framebuffer::Handle) -> Result<(Vec<u8>, bool)> {
        // GETFB2 returns fresh GEM handles on every successful query. Close
        // each unique handle even on validation or conversion errors. Neither
        // FB IDs nor those transient handles are persistent buffer identities.
        if self.use_fb2 != Some(false) {
            match self.card.get_planar_framebuffer(fb_handle) {
                Ok(info) => {
                    self.use_fb2 = Some(true);
                    let handles = info.buffers();
                    let result = (|| {
                        let gem = handles[0].context("No buffer handle in framebuffer")?;
                        if handles[1..].iter().any(Option::is_some) || info.offsets()[0] != 0 {
                            bail!("Unsupported multi-plane or nonzero-offset framebuffer");
                        }
                        if info.size().0 < self.width || info.size().1 < self.height {
                            bail!("Framebuffer smaller than active mode");
                        }
                        if self.gpu_requested {
                            let frame_info = FrameInfo {
                                width: info.size().0, height: info.size().1,
                                pitch: info.pitches()[0], format: info.pixel_format(),
                                modifier: info.modifier().map(u64::from),
                            };
                            match self.capture_gpu(gem, frame_info, fb_handle) {
                                Ok(frame) => return Ok((frame, true)),
                                Err(error) if error.is::<ScanoutChanged>() => return Err(error),
                                Err(error) => {
                                    tracing::warn!("GPU readback unavailable; using CPU capture: {error:#}");
                                    self.gpu_requested = false;
                                    self.gpu = None;
                                }
                            }
                        }
                        let layout = Layout::from_modifier(info.modifier(), self.nouveau_mmap)?;
                        self.capture_gem(gem, info.pitches()[0], info.pixel_format(), layout)
                            .map(|frame| (frame, false))
                    })();
                    for (i, handle) in handles.iter().enumerate() {
                        if let Some(h) = handle {
                            if !handles[..i].contains(handle) {
                                let _ = self.card.close_buffer(*h);
                            }
                        }
                    }
                    return result;
                }
                Err(e) if self.use_fb2 == Some(true) => return Err(e).context("GET_FB2 failed"),
                Err(e) => tracing::debug!("GET_FB2 failed ({e}), trying GET_FB"),
            }
        }
        let info = self.card.get_framebuffer(fb_handle).context("GET_FB failed")?;
        let gem = info.buffer().context("No buffer handle from GET_FB; CAP_SYS_ADMIN required")?;
        let result = (|| {
            let format = match (info.bpp(), info.depth()) {
                (32, 24) => DrmFourcc::Xrgb8888,
                (32, 32) => DrmFourcc::Argb8888,
                (16, 16) => DrmFourcc::Rgb565,
                _ => bail!("Unsupported framebuffer format"),
            };
            if info.size().0 < self.width || info.size().1 < self.height {
                bail!("Framebuffer smaller than active mode");
            }
            self.capture_gem(gem, info.pitch(), format, Layout::Linear)
                .map(|frame| (frame, false))
        })();
        let _ = self.card.close_buffer(gem);
        self.use_fb2 = Some(false);
        result
    }

    fn capture_gpu(&mut self, gem: drm::buffer::Handle, info: FrameInfo,
        framebuffer: framebuffer::Handle) -> Result<Vec<u8>> {
        let file = fs::File::from(self.card.buffer_to_prime_fd(gem, drm::RDWR)?);
        if self.gpu.is_none() { self.gpu = Some(GpuReadback::new(&self.card)?); }
        self.gpu.as_mut().unwrap().capture(file, info, (self.width, self.height), self.crtc_handle, framebuffer)
    }

    fn capture_gem(&mut self, gem: drm::buffer::Handle, pitch: u32,
        format: DrmFourcc, layout: Layout) -> Result<Vec<u8>> {
        let bytes_per_pixel = match format {
            DrmFourcc::Rgb565 => 2,
            DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 | DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888
            | DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 | DrmFourcc::Xbgr2101010 | DrmFourcc::Abgr2101010 => 4,
            _ => bail!("Unsupported framebuffer format: {format:?}"),
        };
        if self.width.checked_mul(bytes_per_pixel).is_none_or(|n| n > pitch) {
            bail!("Framebuffer pitch is smaller than active row");
        }
        let size = if let Layout::Nvidia(block) = layout {
            if bytes_per_pixel != 4 { bail!("NVIDIA block-linear capture requires 32bpp"); }
            block.mapping_size(self.width, self.height, pitch).map_err(anyhow::Error::msg)?
        } else {
            let rows = if layout == Layout::IntelXTiled { (self.height as usize).div_ceil(8) * 8 } else { self.height as usize };
            rows.checked_mul(pitch as usize).context("Framebuffer mapping size overflow")?
        };
        if size == 0 { bail!("Empty framebuffer"); }
        // The held DMA-BUF file prevents its inode identity being recycled.
        // Metadata includes the complete layout (including NVIDIA block height).
        if let Ok(fd) = self.card.buffer_to_prime_fd(gem, drm::RDWR) {
            let file = fs::File::from(fd);
            if let Ok(meta) = file.metadata() {
                let identity = (meta.dev(), meta.ino());
                if let Some(entry) = self.cache.iter().find(|e| e.identity == identity
                    && e.size == size && e.pitch == pitch && e.format == format && e.layout == layout) {
                    return self.convert_mapping(entry.ptr, size, pitch, format, layout);
                }
                if let Ok(ptr) = unsafe { mm::mmap(ptr::null_mut(), size, ProtFlags::READ,
                    MapFlags::SHARED, &file, 0) } {
                    tracing::debug!(?format, ?layout, pitch, size, "Mapped scanout via PRIME");
                    let entry = CachedBuffer { identity, ptr, size, pitch, format, layout, _prime_fd: file };
                    let result = self.convert_mapping(entry.ptr, size, pitch, format, layout);
                    if self.cache.len() >= MAX_CACHE_ENTRIES { self.cache.remove(0); }
                    self.cache.push(entry);
                    return result;
                }
            }
        }
        // Without a persistent DMA-BUF identity, don't reuse an old mapping.
        let map = drm_ffi::mode::dumbbuffer::map(self.card.as_fd(), u32::from(gem), 0, 0)
            .context("DRM_IOCTL_MODE_MAP_DUMB failed")?;
        let ptr = unsafe { mm::mmap(ptr::null_mut(), size, ProtFlags::READ, MapFlags::SHARED,
            self.card.as_fd(), map.offset).context("dumb buffer mmap failed")? };
        let result = self.convert_mapping(ptr, size, pitch, format, layout);
        unsafe { let _ = mm::munmap(ptr, size); }
        result
    }

    fn convert_mapping(&self, ptr: *mut c_void, size: usize, pitch: u32,
        format: DrmFourcc, layout: Layout) -> Result<Vec<u8>> {
        let raw = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
        match layout {
            Layout::Nvidia(block) => {
                // Discrete-GPU BAR mappings can be uncached. Read sequentially
                // once instead of issuing millions of tiny swizzled PCIe reads.
                let snapshot = raw.to_vec();
                block.convert(&snapshot, self.width, self.height, pitch, format)
            }
            _ => pixel_format::convert_to_bgra(raw, self.width, self.height, pitch, format, layout == Layout::IntelXTiled),
        }.map_err(anyhow::Error::msg)
    }
}

impl Drop for CachedBuffer {
    fn drop(&mut self) {
        unsafe { let _ = mm::munmap(self.ptr, self.size); }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn preserves_linear_and_intel_layouts() {
        for nouveau in [false, true] {
            assert_eq!(Layout::from_modifier(None, nouveau).unwrap(), Layout::Linear);
            assert_eq!(Layout::from_modifier(Some(DrmModifier::Linear), nouveau).unwrap(), Layout::Linear);
            assert_eq!(Layout::from_modifier(Some(DrmModifier::I915_x_tiled), nouveau).unwrap(), Layout::IntelXTiled);
        }
    }

    #[test]
    fn nvidia_kind_aware_cpu_view_requires_nouveau() {
        let modifier = Some(DrmModifier::from(0x0300_0000_004f_e014));
        assert!(Layout::from_modifier(modifier, false).is_err());
        assert!(matches!(Layout::from_modifier(modifier, true).unwrap(), Layout::Nvidia(_)));
    }
}
