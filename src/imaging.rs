use std::path::Path;

use image::{RgbImage, codecs::jpeg::JpegEncoder};

use crate::capture::{CaptureError, FrameSource};
use crate::config::{CameraConfig, ImageFormat, OutputConfig};

/// Lamp on, warm-up frames dropped, N frames averaged to cut sensor noise, lamp off.
/// The caller sounds `done` once the image is safely kept.
pub fn capture_still(
    src: &mut dyn FrameSource,
    cfg: &CameraConfig,
) -> Result<RgbImage, CaptureError> {
    // A page read in the dark is no scan: without the lamp it fails here.
    let r = src.lamp(true).and_then(|()| frames_averaged(src, cfg));
    if let Err(e) = src.lamp(false) {
        tracing::warn!("the scanner lamp may have stayed on: {e}");
    }
    r
}

fn frames_averaged(
    src: &mut dyn FrameSource,
    cfg: &CameraConfig,
) -> Result<RgbImage, CaptureError> {
    let started = std::time::Instant::now();
    tracing::debug!(source = %src.describe(), warmup = cfg.warmup_frames, average = cfg.average_frames, "capture started");
    for i in 0..cfg.warmup_frames {
        let t = std::time::Instant::now();
        src.frame()
            .inspect_err(|e| tracing::warn!(frame = i, phase = "warmup", "frame failed: {e:?}"))?;
        tracing::trace!(
            frame = i,
            ms = t.elapsed().as_millis() as u64,
            "warm-up frame"
        );
    }
    let mut sum = Average::default();
    for i in 0..cfg.average_frames.clamp(1, Average::MAX) {
        let t = std::time::Instant::now();
        let f = src
            .frame()
            .inspect_err(|e| tracing::warn!(frame = i, phase = "average", "frame failed: {e:?}"))?;
        tracing::trace!(
            frame = i,
            ms = t.elapsed().as_millis() as u64,
            w = f.width(),
            h = f.height(),
            "frame"
        );
        sum.add(&f);
    }
    tracing::debug!(ms = started.elapsed().as_millis() as u64, "capture done");
    sum.finish()
        .ok_or_else(|| CaptureError::Fake("no frames to average".into()))
}

/// Adds frames up as they come: a full-size frame is some 10 MB, so they are not kept side by side.
#[derive(Default)]
pub struct Average {
    size: (u32, u32),
    sum: Vec<u16>,
    frames: u32,
}

impl Average {
    /// More full-white frames would not fit the sum.
    pub const MAX: u32 = 256;

    /// A frame of another size than the first is left out.
    pub fn add(&mut self, f: &RgbImage) {
        if self.frames == 0 {
            self.size = f.dimensions();
            self.sum = f.as_raw().iter().map(|p| u16::from(*p)).collect();
        } else if f.dimensions() == self.size && self.frames < Self::MAX {
            for (s, p) in self.sum.iter_mut().zip(f.as_raw()) {
                *s += u16::from(*p);
            }
        } else {
            return;
        }
        self.frames += 1;
    }

    /// None without any frame.
    pub fn finish(self) -> Option<RgbImage> {
        let n = self.frames;
        if n == 0 {
            return None;
        }
        let mean = |s: &u16| ((u32::from(*s) + n / 2) / n) as u8;
        RgbImage::from_raw(
            self.size.0,
            self.size.1,
            self.sum.iter().map(mean).collect(),
        )
    }
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct Stats {
    pub mean: f64,
    pub median: u8,
    pub clipped_pct: f64,
}

pub fn stats(img: &RgbImage) -> Stats {
    let mut hist = [0u64; 256];
    let mut total = 0u64;
    for p in img.pixels() {
        let l = luma(p.0);
        hist[l as usize] += 1;
        total += u64::from(l);
    }
    let n = u64::from(img.width()) * u64::from(img.height());
    if n == 0 {
        return Stats {
            mean: 0.0,
            median: 0,
            clipped_pct: 0.0,
        };
    }
    let mut acc = 0;
    let median = hist
        .iter()
        .position(|c| {
            acc += c;
            acc * 2 >= n
        })
        .unwrap_or(0) as u8;
    Stats {
        mean: total as f64 / n as f64,
        median,
        clipped_pct: hist[255] as f64 * 100.0 / n as f64,
    }
}

pub fn luma([r, g, b]: [u8; 3]) -> u8 {
    ((u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000) as u8
}

/// The image as the configured file format, ready to write or upload.
pub fn encode(img: &RgbImage, out: &OutputConfig) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    match out.format {
        ImageFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut bytes, out.jpeg_quality).encode_image(img)?
        }
        ImageFormat::Png => img.write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )?,
    }
    Ok(bytes)
}

pub fn save(img: &RgbImage, path: &Path, out: &OutputConfig) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, encode(img, out)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn average_rounds_per_channel() {
        let a = RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 255]));
        let b = RgbImage::from_pixel(2, 2, image::Rgb([11, 30, 255]));
        assert_eq!(averaged(&[a, b]), Some([11, 25, 255]));
    }

    fn averaged(frames: &[RgbImage]) -> Option<[u8; 3]> {
        let mut sum = Average::default();
        for f in frames {
            sum.add(f);
        }
        sum.finish().map(|i| i.get_pixel(0, 0).0)
    }

    #[test]
    fn average_leaves_out_another_size() {
        let a = RgbImage::from_pixel(2, 2, image::Rgb([10, 10, 10]));
        let b = RgbImage::from_pixel(3, 2, image::Rgb([90, 90, 90]));
        assert_eq!(averaged(&[a, b]), Some([10, 10, 10]));
        assert_eq!(averaged(&[]), None);
    }

    #[test]
    fn the_most_frames_fit_the_sum() {
        let mut sum = Average::default();
        let white = RgbImage::from_pixel(1, 1, image::Rgb([255, 255, 255]));
        for _ in 0..Average::MAX + 5 {
            sum.add(&white);
        }
        assert_eq!(
            sum.finish().map(|i| i.get_pixel(0, 0).0),
            Some([255, 255, 255])
        );
    }

    #[test]
    fn without_the_lamp_there_is_no_scan() {
        struct Dark;
        impl FrameSource for Dark {
            fn frame(&mut self) -> Result<RgbImage, CaptureError> {
                Ok(RgbImage::new(2, 2))
            }
            fn describe(&self) -> String {
                "dark".into()
            }
            fn lamp(&mut self, on: bool) -> Result<(), CaptureError> {
                if on {
                    Err(CaptureError::Lamp("no answer".into()))
                } else {
                    Ok(())
                }
            }
        }
        let cfg = CameraConfig::default();
        assert!(matches!(
            capture_still(&mut Dark, &cfg),
            Err(CaptureError::Lamp(_))
        ));
    }

    #[test]
    fn stats_counts_clipping() {
        let mut img = RgbImage::from_pixel(10, 10, image::Rgb([230, 230, 230]));
        img.put_pixel(0, 0, image::Rgb([255, 255, 255]));
        let s = stats(&img);
        assert_eq!(s.median, 230);
        assert!((s.clipped_pct - 1.0).abs() < 1e-9);
    }
}
