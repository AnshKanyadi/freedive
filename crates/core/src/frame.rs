use std::sync::Arc;
use std::time::Instant;

/// Axis aligned rectangle in pixels. `x`/`y` is the top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> i32 {
        self.x + self.w as i32
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h as i32
    }

    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        Rect::new(x, y, (r - x) as u32, (b - y) as u32)
    }

    /// Intersection with another rect, or None if they do not overlap.
    pub fn clip(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        (r > x && b > y).then(|| Rect::new(x, y, (r - x) as u32, (b - y) as u32))
    }

    pub fn scale(&self, sx: f64, sy: f64) -> Rect {
        let x = (self.x as f64 * sx).floor() as i32;
        let y = (self.y as f64 * sy).floor() as i32;
        let r = (self.right() as f64 * sx).ceil() as i32;
        let b = (self.bottom() as f64 * sy).ceil() as i32;
        Rect::new(x, y, (r - x).max(0) as u32, (b - y).max(0) as u32)
    }
}

/// Where a monitor sits in the global logical coordinate space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorInfo {
    pub x: i32,
    pub y: i32,
    /// Logical size (points on macOS).
    pub width: u32,
    pub height: u32,
    /// Physical pixels per logical point.
    pub scale: f32,
}

impl MonitorInfo {
    pub fn bounds(&self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }
}

/// One captured screen image, tightly packed RGBA8.
#[derive(Clone)]
pub struct Frame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u8>>,
    pub monitor: MonitorInfo,
    /// Regions to black out before the frame leaves the machine, in frame pixels.
    pub masks: Arc<Vec<Rect>>,
    pub captured_at: Instant,
}

impl Frame {
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("seq", &self.seq)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("masks", &self.masks.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_and_clip() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert_eq!(a.clip(&b), Some(Rect::new(5, 5, 5, 5)));
        assert_eq!(a.clip(&Rect::new(20, 20, 1, 1)), None);
    }

    #[test]
    fn scale_rounds_outward() {
        let r = Rect::new(3, 3, 3, 3).scale(0.5, 0.5);
        assert_eq!(r, Rect::new(1, 1, 2, 2));
    }
}
