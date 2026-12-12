use drm_fourcc::DrmFourcc;

/// Convert raw framebuffer pixels to BGRA8888 format (VNC-native byte order: B, G, R, A).
pub fn convert_to_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    pitch: u32,
    format: DrmFourcc,
    x_tiled: bool,
) -> Result<Vec<u8>, String> {
    if x_tiled {
        return convert_intel_x_tiled(src, width, height, pitch, format);
    }
    match format {
        // XRGB8888/ARGB8888 memory layout already matches VNC server format
        // (32bpp depth=24 LE, R=16 G=8 B=0). The 4th byte is ignored (depth=24).
        DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => copy_rows(src, width, height, pitch),
        DrmFourcc::Xbgr8888 => convert_xbgr8888(src, width, height, pitch),
        DrmFourcc::Abgr8888 => convert_abgr8888(src, width, height, pitch),
        DrmFourcc::Rgb565 => convert_rgb565(src, width, height, pitch),
        other => Err(format!("Unsupported pixel format: {other:?}")),
    }
}

/// Gen8+ Intel X-tiling uses 4096-byte tiles with 512 bytes per scanline
/// and 8 scanlines per tile. This is *not* suitable for Y/Yf/4-tiling, CCS,
/// or compressed modifiers; those remain explicitly rejected by the capturer.
/// The scanout format XR30 has 10 bits per B, G, R component and two unused
/// high bits, while our VNC protocol expects 8 bits per component in BGRA.
fn convert_intel_x_tiled(
    src: &[u8], width: u32, height: u32, pitch: u32, format: DrmFourcc,
) -> Result<Vec<u8>, String> {
    if format != DrmFourcc::Xrgb2101010 {
        return Err(format!("Unsupported X-tiled pixel format: {format:?}"));
    }
    if pitch == 0 || pitch % 512 != 0 || width.checked_mul(4).is_none_or(|bytes| bytes > pitch) {
        return Err(format!("Invalid Intel X-tiled framebuffer pitch: {pitch} for width {width}"));
    }
    let count = (width as usize).checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "Framebuffer dimensions overflow".to_string())?;
    let mut dst = Vec::with_capacity(count);
    let tile_row_stride = (pitch as usize).checked_mul(8)
        .ok_or_else(|| "X-tiled row stride overflow".to_string())?;
    for y in 0..height as usize {
        let tile_row_base = (y / 8) * tile_row_stride + (y % 8) * 512;
        for x in 0..width as usize {
            let x_byte = x * 4;
            let offset = tile_row_base + (x_byte / 512) * 4096 + x_byte % 512;
            let pixel = src.get(offset..offset + 4)
                .ok_or_else(|| format!("X-tiled framebuffer too small at {x},{y}"))?;
            let value = u32::from_le_bytes(pixel.try_into().unwrap());
            let expand = |v: u32| ((v * 255 + 511) / 1023) as u8;
            dst.push(expand(value & 0x3ff));
            dst.push(expand((value >> 10) & 0x3ff));
            dst.push(expand((value >> 20) & 0x3ff));
            dst.push(0xff);
        }
    }
    Ok(dst)
}

#[cfg(test)]
mod intel_x_tiled_tests {
    use super::*;

    #[test]
    fn xr30_x_tiled_two_tiles_and_two_rows() {
        let mut buf = vec![0; 8192]; // 256x8 at pitch 1024 => two 4 KiB tiles
        let x = 130usize;
        let y = 3usize;
        let value = (1023u32 << 20) | (512u32 << 10) | 256u32;
        let offset = (x * 4 / 512) * 4096 + y * 512 + x * 4 % 512;
        buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        let out = convert_intel_x_tiled(&buf, 256, 8, 1024, DrmFourcc::Xrgb2101010).unwrap();
        assert_eq!(&out[(y * 256 + x) * 4..(y * 256 + x) * 4 + 4], &[64, 128, 255, 255]);
    }

    #[test]
    fn xr30_partial_last_tile_band() {
        let (w, h, pitch) = (1400usize, 900usize, 5632usize);
        let mut buf = vec![0; h.div_ceil(8) * 8 * pitch];
        let (x, y) = (w - 1, h - 1);
        let offset = (y / 8) * pitch * 8 + (y % 8) * 512 + (x * 4 / 512) * 4096 + x * 4 % 512;
        buf[offset..offset+4].copy_from_slice(&0x3ffu32.to_le_bytes());
        let out = convert_intel_x_tiled(&buf, w as u32, h as u32, pitch as u32, DrmFourcc::Xrgb2101010).unwrap();
        assert_eq!(&out[out.len()-4..], &[255, 0, 0, 255]);
        assert!(convert_intel_x_tiled(&buf[..h*pitch], w as u32, h as u32, pitch as u32, DrmFourcc::Xrgb2101010).is_err());
    }

    #[test]
    fn xr30_rejects_invalid_tiling_pitch() {
        assert!(convert_intel_x_tiled(&[], 120, 8, 480, DrmFourcc::Xrgb2101010).is_err());
    }
}

/// Row-copy for formats whose memory layout matches VNC's BGRX byte order.
/// Copies each row, stripping pitch padding. No per-pixel conversion needed.
fn copy_rows(src: &[u8], width: u32, height: u32, pitch: u32) -> Result<Vec<u8>, String> {
    let row_bytes = (width * 4) as usize;
    if pitch as usize == row_bytes {
        // No padding — bulk copy
        let total = row_bytes * height as usize;
        Ok(src[..total].to_vec())
    } else {
        let mut dst = Vec::with_capacity(row_bytes * height as usize);
        for y in 0..height as usize {
            let row_start = y * pitch as usize;
            dst.extend_from_slice(&src[row_start..row_start + row_bytes]);
        }
        Ok(dst)
    }
}

/// XBGR8888: memory layout [R, G, B, X] per pixel (little-endian u32 = 0xXXBBGGRR)
/// Output BGRA: [B, G, R, 0xFF]
fn convert_xbgr8888(src: &[u8], width: u32, height: u32, pitch: u32) -> Result<Vec<u8>, String> {
    let mut dst = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 4;
            dst.push(row[off + 2]); // B
            dst.push(row[off + 1]); // G
            dst.push(row[off]); // R
            dst.push(0xFF); // A
        }
    }
    Ok(dst)
}

/// ABGR8888: memory layout [R, G, B, A] per pixel (little-endian u32 = 0xAABBGGRR)
/// Output BGRA: [B, G, R, 0xFF] (force opaque — VNC has no alpha channel)
fn convert_abgr8888(src: &[u8], width: u32, height: u32, pitch: u32) -> Result<Vec<u8>, String> {
    let mut dst = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 4;
            dst.push(row[off + 2]); // B
            dst.push(row[off + 1]); // G
            dst.push(row[off]); // R
            dst.push(0xFF); // A (force opaque)
        }
    }
    Ok(dst)
}

/// RGB565: memory layout [GGGBBBBB, RRRRRGGG] per pixel (little-endian u16)
/// Output BGRA
fn convert_rgb565(src: &[u8], width: u32, height: u32, pitch: u32) -> Result<Vec<u8>, String> {
    let mut dst = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = &src[(y * pitch) as usize..];
        for x in 0..width as usize {
            let off = x * 2;
            let lo = row[off] as u16;
            let hi = row[off + 1] as u16;
            let pixel = lo | (hi << 8);
            let r = ((pixel >> 11) & 0x1F) as u8;
            let g = ((pixel >> 5) & 0x3F) as u8;
            let b = (pixel & 0x1F) as u8;
            dst.push((b << 3) | (b >> 2)); // B
            dst.push((g << 2) | (g >> 4)); // G
            dst.push((r << 3) | (r >> 2)); // R
            dst.push(0xFF); // A
        }
    }
    Ok(dst)
}
