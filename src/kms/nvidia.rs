//! Nouveau mmap readback for uncompressed Fermi–Volta color block-linear buffers.
//!
//! Only the explicit generic-color kind 0xfe, generation 0, sector layout 1
//! is accepted. Nouveau maps the BAR with the BO's page kind, linearizing the
//! bytes inside each 64x8 GOB. Block/GOB placement still needs untile conversion.
//! This is NOT a raw-VRAM Fermi/Tegra sector decoder and must only be used with
//! nouveau mappings. References: Linux drm_fourcc.h and nouveau_bo.c,
//! nouveau_ttm_io_mem_reserve(). Verified against independent EGL GPU readback.

use drm_fourcc::DrmFourcc;

const FERMI_COLOR_MODIFIER: u64 = 0x0300_0000_004f_e010;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockLinear {
    height_log2: u8,
}

impl BlockLinear {
    pub fn from_modifier(modifier: u64) -> Option<Self> {
        let height_log2 = (modifier & 0xf) as u8;
        (modifier & !0xf == FERMI_COLOR_MODIFIER && height_log2 <= 5)
            .then_some(Self { height_log2 })
    }

    pub fn mapping_size(self, width: u32, height: u32, pitch: u32) -> Result<usize, String> {
        if width == 0
            || height == 0
            || pitch == 0
            || pitch % 64 != 0
            || width.checked_mul(4).is_none_or(|bytes| bytes > pitch)
        {
            return Err("Invalid NVIDIA block-linear dimensions or pitch".into());
        }
        // A block is one 64-byte GOB wide and 8 * 2^h scanlines high.
        // Map complete block rows, including the partially visible last row.
        let block_height = 8usize << self.height_log2;
        let rows = (height as usize)
            .checked_add(block_height - 1)
            .map(|n| n / block_height * block_height)
            .ok_or("NVIDIA block-linear height overflow")?;
        rows.checked_mul(pitch as usize)
            .ok_or_else(|| "NVIDIA block-linear mapping size overflow".into())
    }

    fn offset(self, x_byte: usize, y: usize, pitch: usize) -> usize {
        // The kind-aware nouveau BAR view is row-major inside each 64x8 GOB.
        // Applying the raw-VRAM sector swizzle again would corrupt the image.
        let block_height = 8usize << self.height_log2;
        let block_row = (y / block_height) * pitch * block_height;
        let block_column = (x_byte / 64) * 64 * block_height;
        let gob = ((y % block_height) / 8) * 512;
        block_row + block_column + gob + (y % 8) * 64 + x_byte % 64
    }

    pub fn convert(
        self,
        src: &[u8],
        width: u32,
        height: u32,
        pitch: u32,
        format: DrmFourcc,
    ) -> Result<Vec<u8>, String> {
        let size = self.mapping_size(width, height, pitch)?;
        if src.len() < size {
            return Err("NVIDIA block-linear framebuffer is truncated".into());
        }
        let (ten_bit, red_low) = match format {
            DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => (false, false),
            DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 => (false, true),
            DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 => (true, false),
            DrmFourcc::Xbgr2101010 | DrmFourcc::Abgr2101010 => (true, true),
            _ => return Err(format!("Unsupported NVIDIA block-linear pixel format: {format:?}")),
        };
        let count = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or("NVIDIA output dimensions overflow")?;
        let mut dst = Vec::with_capacity(count);
        for y in 0..height as usize {
            for x in 0..width as usize {
                let offset = self.offset(x * 4, y, pitch as usize);
                let value = u32::from_le_bytes(src[offset..offset + 4].try_into().unwrap());
                let (low, green, high) = if ten_bit {
                    let expand = |v: u32| ((v * 255 + 511) / 1023) as u8;
                    (expand(value & 1023), expand((value >> 10) & 1023), expand((value >> 20) & 1023))
                } else {
                    (value as u8, (value >> 8) as u8, (value >> 16) as u8)
                };
                let (blue, red) = if red_low { (high, low) } else { (low, high) };
                dst.extend_from_slice(&[blue, green, red, 255]);
            }
        }
        Ok(dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(h: u64) -> BlockLinear {
        BlockLinear::from_modifier(FERMI_COLOR_MODIFIER | h).unwrap()
    }

    #[test]
    fn accepts_only_uncompressed_fermi_color_layouts() {
        for h in 0..=5 {
            assert!(BlockLinear::from_modifier(FERMI_COLOR_MODIFIER | h).is_some());
        }
        for modifier in [
            0,
            FERMI_COLOR_MODIFIER | 6,
            FERMI_COLOR_MODIFIER ^ (1 << 22), // Tegra sector layout
            FERMI_COLOR_MODIFIER | (1 << 20), // Different GOB generation
            FERMI_COLOR_MODIFIER | (1 << 23), // Compression
            FERMI_COLOR_MODIFIER ^ (1 << 12), // Different page kind
            FERMI_COLOR_MODIFIER | (1 << 5),  // Reserved/depth bits
            FERMI_COLOR_MODIFIER | (1 << 40),
        ] {
            assert!(BlockLinear::from_modifier(modifier).is_none(), "{modifier:#x}");
        }
    }

    #[test]
    fn maps_complete_block_rows_and_validates_pitch() {
        assert_eq!(layout(4).mapping_size(1920, 1080, 7680).unwrap(), 8_847_360);
        assert_eq!(layout(0).mapping_size(17, 9, 128).unwrap(), 2048);
        for (w, h, pitch) in [(0, 8, 64), (16, 0, 64), (17, 8, 64), (16, 8, 65), (u32::MAX, 8, 64)] {
            assert!(layout(4).mapping_size(w, h, pitch).is_err());
        }
    }

    #[test]
    fn nouveau_bar_view_is_linear_within_each_gob() {
        let l = layout(0);
        for y in 0..8 {
            for x in 0..64 {
                assert_eq!(l.offset(x, y, 64), y * 64 + x);
            }
        }
        assert_eq!(l.offset(64, 0, 128), 512);
        assert_eq!(l.offset(0, 8, 128), 1024);
    }

    #[test]
    fn crossing_gobs_columns_and_block_rows() {
        let l = layout(1);
        assert_eq!(l.offset(0, 8, 128), 512);
        assert_eq!(l.offset(64, 0, 128), 1024);
        assert_eq!(l.offset(0, 16, 128), 2048);
        assert_eq!(l.offset(64, 24, 128), 2048 + 1024 + 512);
    }

    #[test]
    fn ab30_partial_last_block_row_at_1080p() {
        let l = layout(4);
        let mut buf = vec![0; l.mapping_size(1920, 1080, 7680).unwrap()];
        let offset = l.offset(1919 * 4, 1079, 7680);
        let value = 1023u32 | (512 << 10) | (256 << 20);
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        let frame = l.convert(&buf, 1920, 1080, 7680, DrmFourcc::Abgr2101010).unwrap();
        assert_eq!(&frame[frame.len() - 4..], &[64, 128, 255, 255]);
        assert!(l.convert(&buf[..1080 * 7680], 1920, 1080, 7680, DrmFourcc::Abgr2101010).is_err());
    }

    #[test]
    fn converts_all_color_channel_orders_and_ignores_alpha() {
        let l = layout(0);
        let mut buf = vec![0; 512];
        for (format, value, expected) in [
            (DrmFourcc::Xrgb8888, 0x00332211u32, [17, 34, 51, 255]),
            (DrmFourcc::Argb8888, 0x80332211, [17, 34, 51, 255]),
            (DrmFourcc::Xbgr8888, 0x00332211, [51, 34, 17, 255]),
            (DrmFourcc::Abgr8888, 0x80332211, [51, 34, 17, 255]),
            (DrmFourcc::Xrgb2101010, 1023 | (512 << 10) | (256 << 20), [255, 128, 64, 255]),
            (DrmFourcc::Argb2101010, 1023 | (512 << 10) | (256 << 20) | (3 << 30), [255, 128, 64, 255]),
            (DrmFourcc::Xbgr2101010, 1023 | (512 << 10) | (256 << 20), [64, 128, 255, 255]),
            (DrmFourcc::Abgr2101010, 1023 | (512 << 10) | (256 << 20) | (3 << 30), [64, 128, 255, 255]),
        ] {
            buf[..4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(l.convert(&buf, 1, 1, 64, format).unwrap(), expected, "{format:?}");
        }
        assert!(l.convert(&buf, 1, 1, 64, DrmFourcc::Rgb565).is_err());
    }

    #[test]
    fn layouts_are_distinct_cache_metadata() {
        assert_ne!(layout(0), layout(4));
        assert_eq!(layout(4), layout(4));
    }
}
