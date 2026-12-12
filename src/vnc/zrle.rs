//! RFC 6143 ZRLE: one zlib stream per RFB connection, sync-flushed per rectangle.
use std::io::Write;
use std::ops::Range;

use anyhow::Result;
use flate2::{write::ZlibEncoder, Compression};

pub const ENCODING: i32 = 16;
const TILE: usize = 64;

pub struct Encoder {
    stream: ZlibEncoder<Vec<u8>>,
    tile_data: Vec<u8>,
    plain: Vec<u8>,
}

impl Encoder {
    pub fn new(level: u32) -> Self {
        Self {
            stream: ZlibEncoder::new(Vec::new(), Compression::new(level)),
            tile_data: Vec::with_capacity(TILE * TILE * 4),
            plain: Vec::new(),
        }
    }

    /// Pixels are already in the negotiated wire format. CPIXEL omits the
    /// unused byte for eligible 32-bit true-color formats.
    pub fn encode(&mut self, pixels: &[u8], w: usize, h: usize, bpp: usize,
                  cpixel: Range<usize>) -> Result<Vec<u8>> {
        anyhow::ensure!(pixels.len() == w * h * bpp, "invalid ZRLE rectangle size");
        self.plain.clear();
        let cpp = cpixel.len();
        for y in (0..h).step_by(TILE) {
            let th = TILE.min(h - y);
            for x in (0..w).step_by(TILE) {
                let tw = TILE.min(w - x);
                self.tile_data.clear();
                for row in y..y + th {
                    let start = (row * w + x) * bpp;
                    let line = &pixels[start..start + tw * bpp];
                    if cpp == bpp {
                        self.tile_data.extend_from_slice(line);
                    } else {
                        for p in line.chunks_exact(bpp) {
                            self.tile_data.extend_from_slice(&p[cpixel.clone()]);
                        }
                    }
                }
                encode_tile(&self.tile_data, tw, th, cpp, &mut self.plain);
            }
        }
        self.stream.write_all(&self.plain)?;
        self.stream.flush()?;
        // Only drain bytes already emitted, never reset the compressor/dictionary.
        Ok(std::mem::take(self.stream.get_mut()))
    }
}

/// Use standard solid/packed-palette/raw tiles. Palette discovery stops at
/// 17 colors; complex tiles go straight to raw CPIXEL + the same fixed zlib.
fn encode_tile(data: &[u8], w: usize, h: usize, cpp: usize, out: &mut Vec<u8>) {
    let mut palette = [[0u8; 4]; 16];
    let mut indices = [0u8; TILE * TILE];
    let mut count = 0;
    for (i, p) in data.chunks_exact(cpp).enumerate() {
        let index = match palette[..count].iter().position(|v| &v[..cpp] == p) {
            Some(index) => index,
            None if count < 16 => {
                palette[count][..cpp].copy_from_slice(p);
                count += 1;
                count - 1
            }
            None => {
                out.push(0);
                out.extend_from_slice(data);
                return;
            }
        };
        indices[i] = index as u8;
    }
    if count == 1 {
        out.push(1);
        out.extend_from_slice(&palette[0][..cpp]);
        return;
    }
    let bits = if count == 2 { 1 } else if count <= 4 { 2 } else { 4 };
    if count * cpp + (w * bits).div_ceil(8) * h >= data.len() {
        out.push(0);
        out.extend_from_slice(data);
        return;
    }
    out.push(count as u8);
    for p in &palette[..count] {
        out.extend_from_slice(&p[..cpp]);
    }
    for row in indices[..w * h].chunks_exact(w) {
        let mut byte = 0;
        let mut used = 0;
        for &index in row {
            byte |= index << (8 - used - bits);
            used += bits;
            if used == 8 {
                out.push(byte);
                byte = 0;
                used = 0;
            }
        }
        if used != 0 {
            out.push(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Decompress, FlushDecompress};

    #[test]
    fn solid_and_packed_row_padding() {
        let mut out = Vec::new();
        encode_tile(&[7; 12], 2, 2, 3, &mut out);
        assert_eq!(out, [1, 7, 7, 7]);
        out.clear();
        encode_tile(&[0, 1, 0, 1, 0, 1, 0, 1, 0, 1], 5, 2, 1, &mut out);
        assert_eq!(out, [2, 0, 1, 0x50, 0xa8]);
    }

    #[test]
    fn complex_tile_uses_raw_cpixel() {
        let data: Vec<u8> = (0..64).collect();
        let mut out = Vec::new();
        encode_tile(&data, 8, 8, 1, &mut out);
        assert_eq!(out[0], 0);
        assert_eq!(&out[1..], &data);
    }

    #[test]
    fn all_compression_levels_produce_valid_zrle() {
        for level in 0..=9 {
            let mut encoder = Encoder::new(level);
            let mut decoder = Decompress::new(true);
            let pixels = vec![42; 64 * 64 * 4];
            let compressed = encoder.encode(&pixels, 64, 64, 4, 0..3).unwrap();
            let mut decoded = Vec::with_capacity(128);
            decoder.decompress_vec(&compressed, &mut decoded, FlushDecompress::Sync).unwrap();
            assert_eq!(decoder.total_in(), compressed.len() as u64);
            assert_eq!(decoded, [1, 42, 42, 42]);
        }
    }

    #[test]
    fn persistent_stream_and_independent_clients() {
        let mut a = Encoder::new(3);
        let mut b = Encoder::new(3);
        let mut da = Decompress::new(true);
        let mut db = Decompress::new(true);
        for i in 1..=3u8 {
            let pixels = vec![i; 65 * 65 * 4];
            for (enc, dec) in [(&mut a, &mut da), (&mut b, &mut db)] {
                let compressed = enc.encode(&pixels, 65, 65, 4, 0..3).unwrap();
                let mut decoded = Vec::with_capacity(128);
                let before = dec.total_in();
                dec.decompress_vec(&compressed, &mut decoded, FlushDecompress::Sync).unwrap();
                assert_eq!(dec.total_in() - before, compressed.len() as u64);
                assert_eq!(decoded, [1, i, i, i].repeat(4));
            }
        }
    }
}
