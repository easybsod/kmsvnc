//! Optional DMA-BUF -> EGL/GLES snapshot -> CPU readback.
//!
//! All EGL/GL state lives on one dedicated thread. Libraries are loaded only
//! when requested; the default CPU capture path needs neither EGL nor GBM.
//! GBM independently opens the selected DRM card (isolated GEM handles), never
//! the default EGL GPU. The capture file's transient GETFB2 handles stay separate.
//! Public API contracts: EGL_EXT_image_dma_buf_import[_modifiers],
//! GL_OES_EGL_image, and OpenGL ES 3 glBlitFramebuffer/glFinish/glReadPixels.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::MetadataExt;
use std::ptr;
use std::sync::mpsc::{self, SyncSender};
use std::thread::{self, JoinHandle};

use anyhow::{bail, ensure, Context, Result};
use drm::control::{crtc, framebuffer, Device as ControlDevice};
use drm_fourcc::DrmFourcc;

use super::card::Card;

type Ptr = *mut c_void;
type EglBool = c_uint;
type MakeCurrent = unsafe extern "C" fn(Ptr, Ptr, Ptr, Ptr) -> EglBool;
type GetProc = unsafe extern "C" fn(*const c_char) -> Ptr;

const EGL_NONE: c_int = 0x3038;
const GL_TEXTURE_2D: c_uint = 0x0de1;
const GL_FRAMEBUFFER: c_uint = 0x8d40;
const GL_READ_FRAMEBUFFER: c_uint = 0x8ca8;
const GL_DRAW_FRAMEBUFFER: c_uint = 0x8ca9;
const GL_COLOR_ATTACHMENT0: c_uint = 0x8ce0;
const GL_FRAMEBUFFER_COMPLETE: c_uint = 0x8cd5;
const GL_RGBA: c_uint = 0x1908;
const GL_UNSIGNED_BYTE: c_uint = 0x1401;
const MAX_IMPORTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub format: DrmFourcc,
    pub modifier: Option<u64>,
}

impl FrameInfo {
    fn output_bytes(self, width: u32, height: u32) -> Result<usize> {
        let cpp = match self.format {
            DrmFourcc::Rgb565 => 2,
            DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888
            | DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888
            | DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010
            | DrmFourcc::Xbgr2101010 | DrmFourcc::Abgr2101010 => 4,
            _ => bail!("GPU readback requires a supported packed RGB framebuffer"),
        };
        ensure!(width > 0 && height > 0, "Empty GPU readback");
        ensure!(width <= self.width && height <= self.height, "GPU framebuffer smaller than mode");
        ensure!(self.width.checked_mul(cpp).is_some_and(|n| n <= self.pitch), "Invalid GPU framebuffer pitch");
        for n in [self.width, self.height, self.pitch] {
            c_int::try_from(n).context("GPU framebuffer exceeds EGL integer range")?;
        }
        (width as usize).checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4)).context("GPU readback size overflow")
    }

    fn attributes(self, fd: c_int, modifiers: bool) -> Result<Vec<c_int>> {
        self.output_bytes(self.width, self.height)?;
        let mut attrs = vec![
            0x3057, self.width as c_int, // EGL_WIDTH
            0x3056, self.height as c_int, // EGL_HEIGHT
            0x3271, self.format as u32 as c_int, // EGL_LINUX_DRM_FOURCC_EXT
            0x3272, fd, // EGL_DMA_BUF_PLANE0_FD_EXT
            0x3273, 0, // EGL_DMA_BUF_PLANE0_OFFSET_EXT (validated by capturer)
            0x3274, self.pitch as c_int,
        ];
        if let Some(modifier) = self.modifier {
            ensure!(modifiers || modifier == 0, "EGL modifier import unavailable");
            if modifiers {
                attrs.extend_from_slice(&[
                    0x3443, modifier as u32 as c_int,
                    0x3444, (modifier >> 32) as u32 as c_int,
                ]);
            }
        }
        attrs.push(EGL_NONE);
        Ok(attrs)
    }
}

#[derive(Debug)]
pub struct ScanoutChanged;
impl std::fmt::Display for ScanoutChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Scanout changed during GPU snapshot")
    }
}
impl std::error::Error for ScanoutChanged {}

fn same_scanout(expected: u32, size: (u32, u32), actual: Option<u32>, mode: Option<(u32, u32)>) -> bool {
    actual == Some(expected) && mode == Some(size)
}

struct Request {
    file: File,
    info: FrameInfo,
    width: u32,
    height: u32,
    crtc: crtc::Handle,
    framebuffer: framebuffer::Handle,
    reply: SyncSender<Result<Vec<u8>>>,
}

pub struct GpuReadback {
    requests: Option<SyncSender<Request>>,
    worker: Option<JoinHandle<()>>,
}

impl GpuReadback {
    pub fn new(card: &Card) -> Result<Self> {
        let card = card.reopen()?;
        let (requests, receiver) = mpsc::sync_channel::<Request>(0);
        let (ready, initialized) = mpsc::sync_channel(0);
        let worker = thread::Builder::new().name("kmsvnc-egl".into()).spawn(move || {
            match Renderer::new(card) {
                Ok(mut renderer) => {
                    if ready.send(Ok(())).is_err() { return; }
                    while let Ok(request) = receiver.recv() {
                        let result = renderer.capture(&request);
                        if request.reply.send(result).is_err() { break; }
                    }
                }
                Err(error) => { let _ = ready.send(Err(error)); }
            }
            // Renderer and all of its GL resources are destroyed on this thread.
        }).context("Spawn GPU readback thread")?;
        let result = initialized.recv().context("GPU initialization thread exited")
            .and_then(|result| result);
        if let Err(error) = result {
            drop(requests);
            let _ = worker.join();
            return Err(error);
        }
        Ok(Self { requests: Some(requests), worker: Some(worker) })
    }

    pub fn capture(&mut self, file: File, info: FrameInfo, size: (u32, u32),
        crtc: crtc::Handle, framebuffer: framebuffer::Handle) -> Result<Vec<u8>> {
        let (reply, response) = mpsc::sync_channel(0);
        let request = Request { file, info, width: size.0, height: size.1, crtc, framebuffer, reply };
        self.requests.as_ref().context("GPU readback stopped")?.send(request)
            .map_err(|_| anyhow::anyhow!("GPU readback worker exited"))?;
        response.recv().context("GPU readback response lost")?
    }
}

impl Drop for GpuReadback {
    fn drop(&mut self) {
        // No queued frames: the synchronous request channel admits one capture.
        drop(self.requests.take());
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

#[link(name = "dl")]
extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> Ptr;
    fn dlsym(handle: Ptr, name: *const c_char) -> Ptr;
    fn dlclose(handle: Ptr) -> c_int;
    fn dlerror() -> *const c_char;
}

struct Library(Ptr);
impl Library {
    fn open(name: &'static [u8]) -> Result<Self> {
        let name = CStr::from_bytes_with_nul(name)?;
        let handle = unsafe { dlopen(name.as_ptr(), 2) }; // RTLD_NOW | RTLD_LOCAL
        if handle.is_null() {
            let error = unsafe { dlerror() };
            let reason = if error.is_null() { "unknown loader error".into() }
                else { unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned() };
            bail!("Load {}: {reason}", name.to_string_lossy());
        }
        Ok(Self(handle))
    }

    unsafe fn symbol<T: Copy>(&self, name: &'static [u8]) -> Result<T> {
        let name = CStr::from_bytes_with_nul(name)?;
        let address = unsafe { dlsym(self.0, name.as_ptr()) };
        ensure!(!address.is_null(), "Missing GPU symbol {}", name.to_string_lossy());
        ensure!(std::mem::size_of::<T>() == std::mem::size_of::<Ptr>(), "Invalid function pointer size");
        // POSIX dlsym permits conversion to the corresponding function pointer.
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }
}
impl Drop for Library {
    fn drop(&mut self) { unsafe { dlclose(self.0); } }
}

unsafe fn extension<T: Copy>(get_proc: GetProc, name: &'static [u8]) -> Result<T> {
    let name = CStr::from_bytes_with_nul(name)?;
    let address = unsafe { get_proc(name.as_ptr()) };
    ensure!(!address.is_null(), "Missing GPU extension {}", name.to_string_lossy());
    ensure!(std::mem::size_of::<T>() == std::mem::size_of::<Ptr>(), "Invalid extension pointer size");
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

struct Api {
    gbm_create: unsafe extern "C" fn(c_int) -> Ptr,
    gbm_destroy: unsafe extern "C" fn(Ptr),
    platform_display: unsafe extern "C" fn(c_uint, Ptr, *const isize) -> Ptr,
    initialize: unsafe extern "C" fn(Ptr, *mut c_int, *mut c_int) -> EglBool,
    query_string: unsafe extern "C" fn(Ptr, c_int) -> *const c_char,
    bind_api: unsafe extern "C" fn(c_uint) -> EglBool,
    choose_config: unsafe extern "C" fn(Ptr, *const c_int, *mut Ptr, c_int, *mut c_int) -> EglBool,
    create_context: unsafe extern "C" fn(Ptr, Ptr, Ptr, *const c_int) -> Ptr,
    make_current: MakeCurrent,
    destroy_context: unsafe extern "C" fn(Ptr, Ptr) -> EglBool,
    terminate: unsafe extern "C" fn(Ptr) -> EglBool,
    release_thread: unsafe extern "C" fn() -> EglBool,
    egl_error: unsafe extern "C" fn() -> c_uint,
    create_image: unsafe extern "C" fn(Ptr, Ptr, c_uint, Ptr, *const c_int) -> Ptr,
    destroy_image: unsafe extern "C" fn(Ptr, Ptr) -> EglBool,
    image_target: unsafe extern "C" fn(c_uint, Ptr),
    gen_textures: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_texture: unsafe extern "C" fn(c_uint, c_uint),
    tex_image: unsafe extern "C" fn(c_uint, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint, *const c_void),
    delete_textures: unsafe extern "C" fn(c_int, *const c_uint),
    gen_framebuffers: unsafe extern "C" fn(c_int, *mut c_uint),
    bind_framebuffer: unsafe extern "C" fn(c_uint, c_uint),
    attach_texture: unsafe extern "C" fn(c_uint, c_uint, c_uint, c_uint, c_int),
    framebuffer_status: unsafe extern "C" fn(c_uint) -> c_uint,
    delete_framebuffers: unsafe extern "C" fn(c_int, *const c_uint),
    blit: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_int, c_int, c_int, c_int, c_uint, c_uint),
    finish: unsafe extern "C" fn(),
    read_pixels: unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_uint, c_uint, Ptr),
    gl_error: unsafe extern "C" fn() -> c_uint,
    gl_string: unsafe extern "C" fn(c_uint) -> *const u8,
    _egl: Library,
    _gl: Library,
    _gbm: Library,
}

impl Api {
    fn load() -> Result<Self> {
        let egl = Library::open(b"libEGL.so.1\0")?;
        let gl = Library::open(b"libGLESv2.so.2\0")?;
        let gbm = Library::open(b"libgbm.so.1\0")?;
        macro_rules! sym { ($lib:ident, $name:literal) => {
            unsafe { $lib.symbol(concat!($name, "\0").as_bytes())? }
        }; }
        let get_proc: GetProc = sym!(egl, "eglGetProcAddress");
        macro_rules! ext { ($name:literal) => {
            unsafe { extension(get_proc, concat!($name, "\0").as_bytes())? }
        }; }
        Ok(Self {
            gbm_create: sym!(gbm, "gbm_create_device"),
            gbm_destroy: sym!(gbm, "gbm_device_destroy"),
            platform_display: sym!(egl, "eglGetPlatformDisplay"),
            initialize: sym!(egl, "eglInitialize"),
            query_string: sym!(egl, "eglQueryString"),
            bind_api: sym!(egl, "eglBindAPI"),
            choose_config: sym!(egl, "eglChooseConfig"),
            create_context: sym!(egl, "eglCreateContext"),
            make_current: sym!(egl, "eglMakeCurrent"),
            destroy_context: sym!(egl, "eglDestroyContext"),
            terminate: sym!(egl, "eglTerminate"),
            release_thread: sym!(egl, "eglReleaseThread"),
            egl_error: sym!(egl, "eglGetError"),
            create_image: ext!("eglCreateImageKHR"),
            destroy_image: ext!("eglDestroyImageKHR"),
            image_target: ext!("glEGLImageTargetTexture2DOES"),
            gen_textures: sym!(gl, "glGenTextures"),
            bind_texture: sym!(gl, "glBindTexture"),
            tex_image: sym!(gl, "glTexImage2D"),
            delete_textures: sym!(gl, "glDeleteTextures"),
            gen_framebuffers: sym!(gl, "glGenFramebuffers"),
            bind_framebuffer: sym!(gl, "glBindFramebuffer"),
            attach_texture: sym!(gl, "glFramebufferTexture2D"),
            framebuffer_status: sym!(gl, "glCheckFramebufferStatus"),
            delete_framebuffers: sym!(gl, "glDeleteFramebuffers"),
            blit: sym!(gl, "glBlitFramebuffer"),
            finish: sym!(gl, "glFinish"),
            read_pixels: sym!(gl, "glReadPixels"),
            gl_error: sym!(gl, "glGetError"),
            gl_string: sym!(gl, "glGetString"),
            _egl: egl, _gl: gl, _gbm: gbm,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ImportKey {
    identity: (u64, u64),
    info: FrameInfo,
}
struct Imported {
    key: ImportKey,
    _file: File,
    image: Ptr,
    texture: c_uint,
    framebuffer: c_uint,
}

struct Renderer {
    api: Api,
    card: Card,
    gbm: Ptr,
    display: Ptr,
    context: Ptr,
    initialized: bool,
    current: bool,
    modifiers: bool,
    imports: Vec<Imported>,
    output_texture: c_uint,
    output_framebuffer: c_uint,
    output_size: (u32, u32),
}

impl Renderer {
    fn new(card: Card) -> Result<Self> {
        let mut renderer = Self {
            api: Api::load()?, card, gbm: ptr::null_mut(), display: ptr::null_mut(),
            context: ptr::null_mut(), initialized: false, current: false, modifiers: false,
            imports: Vec::new(), output_texture: 0, output_framebuffer: 0, output_size: (0, 0),
        };
        renderer.initialize()?;
        Ok(renderer)
    }

    fn initialize(&mut self) -> Result<()> {
        let api = &self.api;
        unsafe {
            self.gbm = (api.gbm_create)(self.card.as_fd().as_raw_fd());
            ensure!(!self.gbm.is_null(), "GBM cannot use selected DRM card");
            self.display = (api.platform_display)(0x31d7, self.gbm, ptr::null()); // EGL_PLATFORM_GBM_KHR
            ensure!(!self.display.is_null(), "EGL GBM display unavailable");
            let (mut major, mut minor) = (0, 0);
            ensure!((api.initialize)(self.display, &mut major, &mut minor) != 0,
                "eglInitialize failed: {:#x}", (api.egl_error)());
            self.initialized = true;
            let extensions = (api.query_string)(self.display, 0x3055); // EGL_EXTENSIONS
            ensure!(!extensions.is_null(), "No EGL extension list");
            let extensions = CStr::from_ptr(extensions).to_string_lossy();
            let has = |name| extensions.split_whitespace().any(|s| s == name);
            ensure!(has("EGL_EXT_image_dma_buf_import"), "EGL DMA-BUF import unavailable");
            ensure!(has("EGL_KHR_surfaceless_context"), "Surfaceless EGL context unavailable");
            self.modifiers = has("EGL_EXT_image_dma_buf_import_modifiers");
            ensure!((api.bind_api)(0x30a0) != 0, "Cannot bind OpenGL ES");
            let attrs = [0x3040, 0x40, 0x3024, 8, 0x3023, 8, 0x3022, 8, EGL_NONE];
            let (mut config, mut count) = (ptr::null_mut(), 0);
            ensure!((api.choose_config)(self.display, attrs.as_ptr(), &mut config, 1, &mut count) != 0 && count > 0,
                "No GLES3 EGL configuration");
            self.context = (api.create_context)(self.display, config, ptr::null_mut(), [0x3098, 3, EGL_NONE].as_ptr());
            ensure!(!self.context.is_null(), "Cannot create GLES3 context: {:#x}", (api.egl_error)());
            ensure!((api.make_current)(self.display, ptr::null_mut(), ptr::null_mut(), self.context) != 0,
                "Cannot bind GPU readback context");
            self.current = true;
            let name = (api.gl_string)(0x1f01); // GL_RENDERER
            ensure!(!name.is_null(), "Missing GL renderer");
            let name = CStr::from_ptr(name.cast()).to_string_lossy();
            ensure!(!software_renderer(&name), "Software EGL renderer rejected: {name}");
            tracing::info!(renderer = %name, "GPU readback context ready on selected DRM card");
        }
        Ok(())
    }

    fn check_gl(&self, stage: &str) -> Result<()> {
        let error = unsafe { (self.api.gl_error)() };
        ensure!(error == 0, "{stage}: GL error {error:#x}");
        Ok(())
    }

    fn output(&mut self, width: u32, height: u32) -> Result<()> {
        if self.output_size == (width, height) { return Ok(()); }
        unsafe {
            let api = &self.api;
            if self.output_framebuffer != 0 { (api.delete_framebuffers)(1, &self.output_framebuffer); }
            if self.output_texture != 0 { (api.delete_textures)(1, &self.output_texture); }
            self.output_framebuffer = 0;
            self.output_texture = 0;
            self.output_size = (0, 0);
            (api.gen_textures)(1, &mut self.output_texture);
            (api.bind_texture)(GL_TEXTURE_2D, self.output_texture);
            (api.tex_image)(GL_TEXTURE_2D, 0, 0x8058, width as c_int, height as c_int, 0,
                GL_RGBA, GL_UNSIGNED_BYTE, ptr::null()); // owned RGBA8 snapshot
            (api.gen_framebuffers)(1, &mut self.output_framebuffer);
            (api.bind_framebuffer)(GL_FRAMEBUFFER, self.output_framebuffer);
            (api.attach_texture)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, self.output_texture, 0);
            ensure!((api.framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE,
                "GPU snapshot framebuffer incomplete");
        }
        self.check_gl("Create GPU snapshot")?;
        self.output_size = (width, height);
        Ok(())
    }

    fn import(&self, file: File, info: FrameInfo, key: ImportKey) -> Result<Imported> {
        let attrs = info.attributes(file.as_raw_fd(), self.modifiers)?;
        let mut imported = Imported { key, _file: file, image: ptr::null_mut(), texture: 0, framebuffer: 0 };
        let result = (|| {
            unsafe {
                let api = &self.api;
                imported.image = (api.create_image)(self.display, ptr::null_mut(), 0x3270,
                    ptr::null_mut(), attrs.as_ptr()); // EGL_LINUX_DMA_BUF_EXT
                ensure!(!imported.image.is_null(), "EGL DMA-BUF import failed: {:#x}", (api.egl_error)());
                (api.gen_textures)(1, &mut imported.texture);
                (api.bind_texture)(GL_TEXTURE_2D, imported.texture);
                (api.image_target)(GL_TEXTURE_2D, imported.image);
                (api.gen_framebuffers)(1, &mut imported.framebuffer);
                (api.bind_framebuffer)(GL_FRAMEBUFFER, imported.framebuffer);
                (api.attach_texture)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, imported.texture, 0);
                ensure!((api.framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE,
                    "Imported DMA-BUF is not GLES framebuffer-readable");
            }
            self.check_gl("Import scanout")
        })();
        if let Err(error) = result {
            destroy_import(&self.api, self.display, imported);
            return Err(error);
        }
        tracing::debug!(format = ?info.format, modifier = ?info.modifier, pitch = info.pitch,
            "Imported scanout for GPU readback");
        Ok(imported)
    }

    fn capture(&mut self, request: &Request) -> Result<Vec<u8>> {
        let size = request.info.output_bytes(request.width, request.height)?;
        self.output(request.width, request.height)?;
        let meta = request.file.metadata()?;
        let key = ImportKey { identity: (meta.dev(), meta.ino()), info: request.info };
        let index = match self.imports.iter().position(|entry| entry.key == key) {
            Some(index) => index,
            None => {
                let imported = self.import(request.file.try_clone()?, request.info, key)?;
                if self.imports.len() >= MAX_IMPORTS {
                    let old = self.imports.remove(0);
                    destroy_import(&self.api, self.display, old);
                }
                self.imports.push(imported);
                self.imports.len() - 1
            }
        };
        unsafe {
            let api = &self.api;
            (api.bind_framebuffer)(GL_READ_FRAMEBUFFER, self.imports[index].framebuffer);
            (api.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, self.output_framebuffer);
            (api.blit)(0, 0, request.width as c_int, request.height as c_int,
                0, 0, request.width as c_int, request.height as c_int, 0x4000, 0x2600);
            (api.finish)(); // Snapshot complete, not merely queued on the GPU.
        }
        self.check_gl("Copy GPU snapshot")?;
        let current = self.card.get_crtc(request.crtc).context("Verify GPU snapshot scanout")?;
        let mode = current.mode().map(|mode| {
            let (w, h) = mode.size(); (u32::from(w), u32::from(h))
        });
        if !same_scanout(request.framebuffer.into(), (request.width, request.height),
            current.framebuffer().map(u32::from), mode) {
            return Err(ScanoutChanged.into());
        }
        // Only the independent completed snapshot is read below. The compositor
        // may now page-flip without invalidating or overwriting these pixels.
        let mut pixels = vec![0u8; size];
        unsafe {
            (self.api.bind_framebuffer)(GL_READ_FRAMEBUFFER, self.output_framebuffer);
            (self.api.read_pixels)(0, 0, request.width as c_int, request.height as c_int,
                GL_RGBA, GL_UNSIGNED_BYTE, pixels.as_mut_ptr().cast());
        }
        self.check_gl("Read GPU snapshot")?;
        for pixel in pixels.chunks_exact_mut(4) { pixel.swap(0, 2); pixel[3] = 255; }
        Ok(pixels)
    }
}

fn software_renderer(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["llvmpipe", "softpipe", "swrast", "software rasterizer"].iter().any(|s| name.contains(s))
}

fn destroy_import(api: &Api, display: Ptr, imported: Imported) {
    unsafe {
        if imported.framebuffer != 0 { (api.delete_framebuffers)(1, &imported.framebuffer); }
        if imported.texture != 0 { (api.delete_textures)(1, &imported.texture); }
        if !imported.image.is_null() { (api.destroy_image)(display, imported.image); }
    }
    // The retained DMA-BUF FD closes after EGL/GL releases its references.
}

impl Drop for Renderer {
    fn drop(&mut self) {
        for imported in std::mem::take(&mut self.imports) {
            destroy_import(&self.api, self.display, imported);
        }
        unsafe {
            let api = &self.api;
            if self.current {
                if self.output_framebuffer != 0 { (api.delete_framebuffers)(1, &self.output_framebuffer); }
                if self.output_texture != 0 { (api.delete_textures)(1, &self.output_texture); }
                (api.make_current)(self.display, ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            }
            if !self.context.is_null() { (api.destroy_context)(self.display, self.context); }
            if self.initialized { (api.terminate)(self.display); }
            if !self.gbm.is_null() { (api.gbm_destroy)(self.gbm); }
            // Release GLVND thread-local state before dlclose and thread exit.
            (api.release_thread)();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> FrameInfo {
        FrameInfo { width: 1920, height: 1080, pitch: 7680,
            format: DrmFourcc::Abgr2101010, modifier: Some(0x0300_0000_004f_e014) }
    }

    #[test]
    fn validates_rgb_geometry_and_integer_ranges() {
        assert_eq!(info().output_bytes(1920, 1080).unwrap(), 8_294_400);
        assert!(info().output_bytes(0, 1080).is_err());
        assert!(info().output_bytes(1921, 1080).is_err());
        assert!(FrameInfo { pitch: 7679, ..info() }.output_bytes(1920, 1080).is_err());
        assert!(FrameInfo { width: u32::MAX, ..info() }.output_bytes(1920, 1080).is_err());
        assert!(FrameInfo { pitch: u32::MAX, ..info() }.output_bytes(1920, 1080).is_err());
        assert!(FrameInfo { format: DrmFourcc::Nv12, ..info() }.output_bytes(1920, 1080).is_err());
    }

    #[test]
    fn modifier_attributes_preserve_both_halves_and_require_support() {
        let attrs = info().attributes(17, true).unwrap();
        assert!(attrs.windows(2).any(|v| v == [0x3272, 17]));
        assert!(attrs.windows(2).any(|v| v == [0x3443, 0x004f_e014]));
        assert!(attrs.windows(2).any(|v| v == [0x3444, 0x0300_0000]));
        assert_eq!(attrs.last(), Some(&EGL_NONE));
        assert!(info().attributes(17, false).is_err());
        for modifier in [None, Some(0)] {
            let attrs = FrameInfo { modifier, ..info() }.attributes(17, false).unwrap();
            assert!(!attrs.contains(&0x3443));
        }
    }

    #[test]
    fn snapshot_requires_same_active_buffer_and_mode_at_gpu_completion() {
        assert!(same_scanout(10, (1920, 1080), Some(10), Some((1920, 1080))));
        assert!(!same_scanout(10, (1920, 1080), Some(11), Some((1920, 1080))));
        assert!(!same_scanout(10, (1920, 1080), None, Some((1920, 1080))));
        assert!(!same_scanout(10, (1920, 1080), Some(10), None));
        assert!(!same_scanout(10, (1920, 1080), Some(10), Some((1280, 720))));
    }

    #[test]
    fn cache_identity_includes_geometry_format_and_modifier() {
        let key = ImportKey { identity: (1, 2), info: info() };
        assert_ne!(key, ImportKey { identity: (1, 3), ..key });
        for value in [FrameInfo { pitch: 8192, ..info() },
            FrameInfo { modifier: Some(0), ..info() },
            FrameInfo { height: 1088, ..info() },
            FrameInfo { format: DrmFourcc::Xrgb8888, ..info() }] {
            assert_ne!(key, ImportKey { info: value, ..key });
        }
    }

    #[test]
    fn rejects_software_renderers_without_rejecting_hardware_mesa() {
        for name in ["llvmpipe (LLVM 19)", "softpipe", "Software Rasterizer"] {
            assert!(software_renderer(name));
        }
        for name in ["NV106", "AMD Radeon (radeonsi, LLVM)", "Mesa Intel Xe Graphics"] {
            assert!(!software_renderer(name));
        }
    }

    #[test]
    fn missing_optional_library_is_an_error_not_a_link_dependency() {
        assert!(Library::open(b"libkmsvnc-intentionally-absent.so\0").is_err());
    }
}
