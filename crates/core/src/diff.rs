use crate::frame::{Frame, Rect};
use std::sync::Arc;

/// Result of comparing a frame with the one before it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub dirty_tiles: u32,
    pub total_tiles: u32,
    /// Bounding box of all dirty tiles, in frame pixels.
    pub bbox: Option<Rect>,
}

impl Change {
    pub fn fraction(&self) -> f32 {
        if self.total_tiles == 0 {
            0.0
        } else {
            self.dirty_tiles as f32 / self.total_tiles as f32
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dirty_tiles == 0
    }
}

/// Tile based change detector.
///
/// Keeps a reference to the previous frame's pixels and compares tile by tile,
/// one row slice at a time. A tile stops being compared as soon as one row
/// differs, so an unchanged screen costs one linear pass over memory and a
/// changed region costs even less.
pub struct TileDiffer {
    tile: u32,
    prev: Option<(u32, u32, Arc<Vec<u8>>)>,
}

impl TileDiffer {
    pub fn new(tile: u32) -> Self {
        assert!(tile > 0, "tile size must be positive");
        Self { tile, prev: None }
    }

    pub fn reset(&mut self) {
        self.prev = None;
    }

    pub fn diff(&mut self, frame: &Frame) -> Change {
        let (w, h) = (frame.width, frame.height);
        let cols = w.div_ceil(self.tile);
        let rows = h.div_ceil(self.tile);
        let total = cols * rows;

        let prev = match self.prev.replace((w, h, frame.pixels.clone())) {
            Some((pw, ph, p)) if pw == w && ph == h => p,
            // First frame or resolution change: everything is new.
            _ => {
                return Change {
                    dirty_tiles: total,
                    total_tiles: total,
                    bbox: Some(frame.bounds()),
                }
            }
        };

        // Same buffer, nothing to compare.
        if Arc::ptr_eq(&prev, &frame.pixels) {
            return Change {
                dirty_tiles: 0,
                total_tiles: total,
                bbox: None,
            };
        }

        let stride = frame.stride();
        let cur = frame.pixels.as_slice();
        let old = prev.as_slice();
        let mut dirty = vec![false; cols as usize];
        let mut count = 0u32;
        let mut bbox: Option<Rect> = None;

        for ty in 0..rows {
            dirty.iter_mut().for_each(|d| *d = false);
            let y0 = ty * self.tile;
            let y1 = (y0 + self.tile).min(h);
            let mut remaining = cols;

            for y in y0..y1 {
                if remaining == 0 {
                    break;
                }
                let row = y as usize * stride;
                // Whole row identical is the common case. One memcmp skips every tile.
                if cur[row..row + stride] == old[row..row + stride] {
                    continue;
                }
                for tx in 0..cols {
                    if dirty[tx as usize] {
                        continue;
                    }
                    let x0 = (tx * self.tile) as usize * 4;
                    let x1 = (((tx + 1) * self.tile).min(w)) as usize * 4;
                    if cur[row + x0..row + x1] != old[row + x0..row + x1] {
                        dirty[tx as usize] = true;
                        remaining -= 1;
                    }
                }
            }

            for (tx, d) in dirty.iter().enumerate() {
                if !*d {
                    continue;
                }
                count += 1;
                let x0 = tx as u32 * self.tile;
                let r = Rect::new(x0 as i32, y0 as i32, self.tile.min(w - x0), y1 - y0);
                bbox = Some(bbox.map_or(r, |b| b.union(&r)));
            }
        }

        Change {
            dirty_tiles: count,
            total_tiles: total,
            bbox,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::solid_frame;

    #[test]
    fn first_frame_is_fully_dirty() {
        let mut d = TileDiffer::new(32);
        let c = d.diff(&solid_frame(100, 50, 0));
        assert_eq!(c.total_tiles, 4 * 2);
        assert_eq!(c.dirty_tiles, c.total_tiles);
    }

    #[test]
    fn identical_frames_are_clean() {
        let mut d = TileDiffer::new(32);
        d.diff(&solid_frame(100, 50, 7));
        let c = d.diff(&solid_frame(100, 50, 7));
        assert!(c.is_empty());
        assert_eq!(c.bbox, None);
    }

    #[test]
    fn single_pixel_change_marks_one_tile() {
        let mut d = TileDiffer::new(32);
        d.diff(&solid_frame(100, 100, 0));
        let mut f = solid_frame(100, 100, 0);
        let px = (70 * 100 + 40) * 4;
        Arc::make_mut(&mut f.pixels)[px] = 255;
        let c = d.diff(&f);
        assert_eq!(c.dirty_tiles, 1);
        assert_eq!(c.bbox, Some(Rect::new(32, 64, 32, 32)));
    }

    #[test]
    fn edge_tiles_are_clipped() {
        let mut d = TileDiffer::new(32);
        d.diff(&solid_frame(40, 40, 0));
        let mut f = solid_frame(40, 40, 0);
        let px = (39 * 40 + 39) * 4;
        Arc::make_mut(&mut f.pixels)[px] = 1;
        let c = d.diff(&f);
        assert_eq!(c.bbox, Some(Rect::new(32, 32, 8, 8)));
    }

    #[test]
    fn resolution_change_resets() {
        let mut d = TileDiffer::new(32);
        d.diff(&solid_frame(64, 64, 0));
        let c = d.diff(&solid_frame(96, 64, 0));
        assert_eq!(c.dirty_tiles, c.total_tiles);
    }
}
