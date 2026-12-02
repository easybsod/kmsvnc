use crate::vnc::server::Rect;

const TILE_SIZE: u32 = 64;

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

    let stride = (width * 4) as usize;
    let tiles_x = width.div_ceil(TILE_SIZE);
    let tiles_y = height.div_ceil(TILE_SIZE);

    let mut rects = Vec::new();

    for ty in 0..tiles_y {
        for tx in 0..tiles_x {
            let x0 = tx * TILE_SIZE;
            let y0 = ty * TILE_SIZE;
            let tw = (TILE_SIZE).min(width - x0);
            let th = (TILE_SIZE).min(height - y0);

            if is_tile_dirty(prev, curr, x0, y0, tw, th, stride) {
                let mut tile_data = Vec::with_capacity((tw * th * 4) as usize);
                for row in y0..y0 + th {
                    let start = (row as usize) * stride + (x0 as usize) * 4;
                    let end = start + (tw as usize) * 4;
                    tile_data.extend_from_slice(&curr[start..end]);
                }
                rects.push(Rect {
                    x: x0 as u16,
                    y: y0 as u16,
                    width: tw as u16,
                    height: th as u16,
                    data: tile_data,
                });
            }
        }
    }

    rects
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
