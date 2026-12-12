use crate::vnc::server::Rect;

const TILE_SIZE: u32 = 64;

struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// Compare two BGRA framebuffers and return dirty rectangles.
/// If `prev` is `None`, the entire frame is returned as dirty.
pub fn compute_dirty_rects(prev: Option<&[u8]>, curr: &[u8], width: u32, height: u32) -> Vec<Rect> {
    let prev = match prev {
        Some(p) if p.len() == curr.len() => p,
        _ => {
            // Full frame as a single rect
            return vec![Rect {
                x: 0,
                y: 0,
                width: width as u16,
                height: height as u16,
                data: curr.to_vec(),
            }];
        }
    };

    let stride = width as usize * 4;
    let tiles_x = width.div_ceil(TILE_SIZE);
    let tiles_y = height.div_ceil(TILE_SIZE);
    let mut regions: Vec<Region> = Vec::new();
    let mut previous: Vec<usize> = Vec::new();
    let mut current = Vec::new();
    let mut runs = Vec::new();

    for ty in 0..tiles_y {
        let y0 = ty * TILE_SIZE;
        let th = TILE_SIZE.min(height - y0);
        current.clear();
        runs.clear();
        let mut run_start = None;
        for tx in 0..tiles_x {
            let x0 = tx * TILE_SIZE;
            let tw = TILE_SIZE.min(width - x0);
            if is_tile_dirty(prev, curr, x0, y0, tw, th, stride) {
                run_start.get_or_insert(x0);
            } else if let Some(start) = run_start.take() {
                runs.push((start, x0 - start));
            }
        }
        if let Some(start) = run_start { runs.push((start, width - start)); }

        // Extend identical spans from the immediately preceding tile row.
        // This preserves the exact dirty-tile union: no clean holes are filled,
        // no per-client state is shared, and no tile/rectangle count is capped.
        let mut cursor = 0;
        for &(x, span_width) in &runs {
            while cursor < previous.len() && regions[previous[cursor]].x < x {
                cursor += 1;
            }
            let extend = previous.get(cursor).copied().filter(|&index| {
                let region = &regions[index];
                region.x == x && region.width == span_width && region.y + region.height == y0
            });
            let index = if let Some(index) = extend {
                regions[index].height += th;
                cursor += 1;
                index
            } else {
                regions.push(Region { x, y: y0, width: span_width, height: th });
                regions.len() - 1
            };
            current.push(index);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    regions.into_iter().map(|region| {
        let row_bytes = region.width as usize * 4;
        let mut data = Vec::with_capacity(row_bytes * region.height as usize);
        for row in region.y..region.y + region.height {
            let start = row as usize * stride + region.x as usize * 4;
            data.extend_from_slice(&curr[start..start + row_bytes]);
        }
        Rect { x: region.x as u16, y: region.y as u16,
            width: region.width as u16, height: region.height as u16, data }
    }).collect()
}

fn is_tile_dirty(
    prev: &[u8],
    curr: &[u8],
    x0: u32,
    y0: u32,
    tw: u32,
    th: u32,
    stride: usize,
) -> bool {
    for row in y0..y0 + th {
        let start = (row as usize) * stride + (x0 as usize) * 4;
        let end = start + (tw as usize) * 4;
        if prev[start..end] != curr[start..end] {
            return true;
        }
    }
    false
}


#[cfg(test)]
mod tests {
    use super::*;

    fn apply(before: &[u8], rects: &[Rect], width: usize) -> Vec<u8> {
        let mut result = before.to_vec();
        for rect in rects {
            let row_bytes = usize::from(rect.width) * 4;
            assert_eq!(rect.data.len(), row_bytes * usize::from(rect.height));
            for row in 0..usize::from(rect.height) {
                let start = ((usize::from(rect.y) + row) * width + usize::from(rect.x)) * 4;
                result[start..start + row_bytes]
                    .copy_from_slice(&rect.data[row * row_bytes..(row + 1) * row_bytes]);
            }
        }
        result
    }

    #[test]
    fn adjacent_tiles_merge_without_extra_pixels() {
        let before = vec![0; 256 * 64 * 4];
        let mut after = before.clone();
        after[64 * 4] = 1;
        after[128 * 4] = 2;
        let rects = compute_dirty_rects(Some(&before), &after, 256, 64);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].x, rects[0].y, rects[0].width, rects[0].height), (64, 0, 128, 64));
        assert_eq!(apply(&before, &rects, 256), after);
    }

    #[test]
    fn clean_rows_break_vertical_merging() {
        let before = vec![0; 64 * 192 * 4];
        let mut after = before.clone();
        after[0] = 1;
        after[128 * 64 * 4] = 2;
        let rects = compute_dirty_rects(Some(&before), &after, 64, 192);
        assert_eq!(rects.len(), 2);
        assert!(rects.iter().all(|r| r.height == 64));
        assert_eq!(apply(&before, &rects, 64), after);
    }

    #[test]
    fn all_small_masks_preserve_exact_coverage_including_partial_edges() {
        let (width, height) = (185usize, 119usize); // 3x2 tiles, partial right/bottom
        let before = vec![0; width * height * 4];
        for mask in 0..64u32 {
            let mut after = before.clone();
            for tile in 0..6 {
                if mask & (1 << tile) != 0 {
                    let (x, y) = ((tile % 3) * 64, (tile / 3) * 64);
                    after[(y * width + x) * 4] = tile as u8 + 1;
                }
            }
            let rects = compute_dirty_rects(Some(&before), &after, width as u32, height as u32);
            let mut coverage = [0u8; 6];
            for rect in &rects {
                let (x, y) = (usize::from(rect.x), usize::from(rect.y));
                let (w, h) = (usize::from(rect.width), usize::from(rect.height));
                assert!(w > 0 && h > 0 && x + w <= width && y + h <= height);
                for ty in y / 64..(y + h).div_ceil(64) {
                    for tx in x / 64..(x + w).div_ceil(64) { coverage[ty * 3 + tx] += 1; }
                }
            }
            for (tile, count) in coverage.iter().enumerate() {
                assert_eq!(*count, u8::from(mask & (1 << tile) != 0), "mask={mask}, tile={tile}");
            }
            assert_eq!(apply(&before, &rects, width), after, "mask={mask}");
        }
    }

    #[test]
    fn full_4k_change_becomes_one_rectangle() {
        let (w, h) = (3840usize, 2160usize);
        let before = vec![0; w * h * 4];
        let after = vec![1; before.len()];
        let rects = compute_dirty_rects(Some(&before), &after, w as u32, h as u32);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].width, rects[0].height), (3840, 2160));
        assert_eq!(rects[0].data, after);
    }

    #[test]
    fn fragmented_updates_above_512_tiles_are_not_truncated() {
        let (w, h) = (4096usize, 1152usize);
        let before = vec![0; w * h * 4];
        let mut after = before.clone();
        for ty in 0..18 {
            for tx in 0..64 {
                if (tx + ty) % 2 == 0 { after[(ty * 64 * w + tx * 64) * 4] = 1; }
            }
        }
        let rects = compute_dirty_rects(Some(&before), &after, w as u32, h as u32);
        assert_eq!(rects.len(), 576);
        assert_eq!(apply(&before, &rects, w), after);
    }

    #[test]
    fn clients_with_different_previous_frames_remain_independent() {
        let zero = vec![0; 128 * 64 * 4];
        let mut first = zero.clone(); first[0] = 1;
        let mut second = first.clone(); second[64 * 4] = 2;
        let a = compute_dirty_rects(Some(&first), &second, 128, 64);
        let b = compute_dirty_rects(Some(&zero), &second, 128, 64);
        assert_eq!((a[0].x, a[0].width), (64, 64));
        assert_eq!((b[0].x, b[0].width), (0, 128));
        assert_eq!(apply(&first, &a, 128), second);
        assert_eq!(apply(&zero, &b, 128), second);
    }

    #[test]
    fn absent_or_wrong_sized_previous_frame_sends_full_frame() {
        let frame = vec![7; 4 * 3 * 4];
        for previous in [None, Some(&[0u8; 4][..])] {
            let rects = compute_dirty_rects(previous, &frame, 4, 3);
            assert_eq!(rects.len(), 1);
            assert_eq!((rects[0].width, rects[0].height), (4, 3));
            assert_eq!(rects[0].data, frame);
        }
    }

    #[test]
    fn independent_clients_do_not_lose_dirty_tiles() {
        let before = vec![0; 128 * 64 * 4];
        let mut after = before.clone();
        after[64 * 4] = 255;
        for _ in 0..2 {
            let rects = compute_dirty_rects(Some(&before), &after, 128, 64);
            assert_eq!(rects.len(), 1);
            assert_eq!((rects[0].x, rects[0].y), (64, 0));
            assert_eq!(rects[0].data[0], 255);
        }
        assert!(compute_dirty_rects(Some(&after), &after, 128, 64).is_empty());
    }

    #[test]
    fn supports_4k_and_partial_edge_tiles() {
        let (w, h) = (3840, 2160);
        let before = vec![0; (w * h * 4) as usize];
        let mut after = before.clone();
        *after.last_mut().unwrap() = 255;
        let rects = compute_dirty_rects(Some(&before), &after, w, h);
        assert_eq!(rects.len(), 1);
        assert_eq!((rects[0].x, rects[0].y, rects[0].width, rects[0].height), (3776, 2112, 64, 48));
        assert_eq!(*rects[0].data.last().unwrap(), 255);
    }
}
