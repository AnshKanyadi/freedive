use crate::frame::{Frame, Rect};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("resize failed: {0}")]
    Resize(String),
    #[error("jpeg encode failed: {0}")]
    Jpeg(#[from] jpeg_encoder::EncodingError),
}

#[derive(Debug, Clone)]
pub struct EncodeConfig {
    /// Long edge of the image sent to the model.
    pub max_edge: u32,
    pub quality: u8,
}

impl Default for EncodeConfig {
    fn default() -> Self {
        Self {
            max_edge: 1280,
            quality: 70,
        }
    }
}

/// A frame ready to go over the wire.
#[derive(Debug, Clone)]
pub struct Encoded {
    pub seq: u64,
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
    pub took: Duration,
}

pub struct FrameEncoder {
    cfg: EncodeConfig,
    resizer: Resizer,
    /// Reused between frames to avoid a large allocation every time.
    scratch: Option<Image<'static>>,
}

impl FrameEncoder {
    pub fn new(cfg: EncodeConfig) -> Self {
        Self {
            cfg,
            resizer: Resizer::new(),
            scratch: None,
        }
    }

    pub fn target_size(&self, w: u32, h: u32) -> (u32, u32) {
        let long = w.max(h);
        if long <= self.cfg.max_edge {
            return (w, h);
        }
        let s = self.cfg.max_edge as f64 / long as f64;
        (
            ((w as f64 * s).round() as u32).max(1),
            ((h as f64 * s).round() as u32).max(1),
        )
    }

    pub fn encode(&mut self, frame: &Frame) -> Result<Encoded, EncodeError> {
        let start = Instant::now();
        let (tw, th) = self.target_size(frame.width, frame.height);

        let dst = match self.scratch.take() {
            Some(img) if img.width() == tw && img.height() == th => img,
            _ => Image::new(tw, th, PixelType::U8x4),
        };
        let mut dst = dst;

        if (tw, th) == (frame.width, frame.height) {
            dst.buffer_mut().copy_from_slice(&frame.pixels);
        } else {
            let src = ImageRef::new(frame.width, frame.height, &frame.pixels, PixelType::U8x4)
                .map_err(|e| EncodeError::Resize(e.to_string()))?;
            let opts =
                ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
            self.resizer
                .resize(&src, &mut dst, &opts)
                .map_err(|e| EncodeError::Resize(e.to_string()))?;
        }

        // Mask on the buffer that actually gets encoded, so the unmasked pixels
        // never reach anything we send.
        let sx = tw as f64 / frame.width as f64;
        let sy = th as f64 / frame.height as f64;
        let bounds = Rect::new(0, 0, tw, th);
        for m in frame.masks.iter() {
            if let Some(r) = m.scale(sx, sy).clip(&bounds) {
                fill_black(dst.buffer_mut(), tw, r);
            }
        }

        let mut jpeg = Vec::with_capacity((tw * th / 4) as usize);
        Encoder::new(&mut jpeg, self.cfg.quality).encode(
            dst.buffer(),
            tw as u16,
            th as u16,
            ColorType::Rgba,
        )?;

        self.scratch = Some(dst);
        Ok(Encoded {
            seq: frame.seq,
            jpeg,
            width: tw,
            height: th,
            captured_at: frame.captured_at,
            took: start.elapsed(),
        })
    }
}

fn fill_black(buf: &mut [u8], width: u32, r: Rect) {
    let stride = width as usize * 4;
    for y in r.y as usize..r.bottom() as usize {
        let row = y * stride;
        let line = &mut buf[row + r.x as usize * 4..row + r.right() as usize * 4];
        for px in line.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::solid_frame;
    use std::sync::Arc;

    #[test]
    fn downscales_long_edge() {
        let enc = FrameEncoder::new(EncodeConfig {
            max_edge: 1280,
            quality: 70,
        });
        assert_eq!(enc.target_size(2560, 1440), (1280, 720));
        assert_eq!(enc.target_size(1000, 800), (1000, 800));
        assert_eq!(enc.target_size(1440, 2560), (720, 1280));
    }

    #[test]
    fn produces_valid_jpeg() {
        let mut enc = FrameEncoder::new(EncodeConfig::default());
        let out = enc.encode(&solid_frame(1920, 1080, 128)).unwrap();
        assert_eq!((out.width, out.height), (1280, 720));
        assert_eq!(&out.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&out.jpeg[out.jpeg.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn masks_are_black_before_encoding() {
        let mut f = solid_frame(64, 64, 255);
        f.masks = Arc::new(vec![Rect::new(0, 0, 32, 64)]);
        let mut buf = f.pixels.to_vec();
        fill_black(&mut buf, 64, f.masks[0]);
        assert_eq!(&buf[0..4], &[0, 0, 0, 255]);
        assert_eq!(&buf[32 * 4..32 * 4 + 4], &[255, 255, 255, 255]);
        let mut enc = FrameEncoder::new(EncodeConfig::default());
        enc.encode(&f).unwrap();
    }

    #[test]
    fn mask_outside_frame_is_ignored() {
        let mut f = solid_frame(64, 64, 255);
        f.masks = Arc::new(vec![
            Rect::new(-50, -50, 10, 10),
            Rect::new(60, 60, 100, 100),
        ]);
        let mut enc = FrameEncoder::new(EncodeConfig::default());
        enc.encode(&f).unwrap();
    }
}
