//! Screen capture through xcap. Captures the monitor holding the foreground
//! window by default, or every monitor when `capture.all_monitors` is set.

use anyhow::{anyhow, bail, Context, Result};
use image::RgbaImage;
use leanrecall_core::config::CaptureConfig;
use leanrecall_core::platform::ForegroundInfo;
use xcap::Monitor;

#[derive(Debug, Clone)]
pub struct Shot {
    pub monitor: i64,
    pub image: RgbaImage,
}

fn monitor_contains(m: &Monitor, x: i32, y: i32) -> bool {
    let (mx, my) = (m.x(), m.y());
    let (mw, mh) = (m.width() as i32, m.height() as i32);
    x >= mx && x < mx + mw && y >= my && y < my + mh
}

fn foreground_monitor(fg: &ForegroundInfo) -> Option<Monitor> {
    let (cx, cy) = fg.center()?;
    if let Ok(m) = Monitor::from_point(cx, cy) {
        return Some(m);
    }
    // Fall back to coordinate matching over the enumerated monitors.
    Monitor::all()
        .ok()?
        .into_iter()
        .find(|m| monitor_contains(m, cx, cy))
}

fn primary_or_first() -> Result<Monitor> {
    let monitors = Monitor::all().context("enumerating monitors")?;
    if monitors.is_empty() {
        bail!("no monitors reported by the OS");
    }
    let primary = monitors.iter().position(|m| m.is_primary()).unwrap_or(0);
    Ok(monitors[primary].clone())
}

pub fn capture_shots(cfg: &CaptureConfig, fg: &ForegroundInfo) -> Result<Vec<Shot>> {
    if cfg.all_monitors {
        let monitors = Monitor::all().context("enumerating monitors")?;
        if monitors.is_empty() {
            bail!("no monitors reported by the OS");
        }
        // Capture the monitor with the foreground window first so its error (if
        // any) is surfaced, then the remaining monitors in a stable order.
        let center = fg.center();
        let mut order: Vec<usize> = (0..monitors.len()).collect();
        if let Some((cx, cy)) = center {
            if let Some(pos) = monitors.iter().position(|m| monitor_contains(m, cx, cy)) {
                order.remove(pos);
                order.insert(0, pos);
            }
        }
        let mut shots = Vec::with_capacity(monitors.len());
        let mut last_err: Option<anyhow::Error> = None;
        for idx in order {
            let m = &monitors[idx];
            let id = i64::from(m.id());
            match m.capture_image() {
                Ok(image) => shots.push(Shot { monitor: id, image }),
                Err(e) => last_err = Some(anyhow!("monitor {id}: {e}")),
            }
        }
        if shots.is_empty() {
            return Err(last_err.unwrap_or_else(|| anyhow!("all monitor captures failed")));
        }
        Ok(shots)
    } else {
        let monitor = foreground_monitor(fg).map_or_else(primary_or_first, Ok)?;
        let id = i64::from(monitor.id());
        let image = monitor
            .capture_image()
            .with_context(|| format!("capturing monitor {id}"))?;
        Ok(vec![Shot { monitor: id, image }])
    }
}

/// Downscale an image so its longest edge is at most `max_edge` pixels while
/// preserving aspect ratio. Returns `None` when the image already fits or
/// downscaling is disabled (`max_edge == 0`).
pub fn downscale_to_max_edge(image: &RgbaImage, max_edge: u32) -> Option<RgbaImage> {
    let (w, h) = image.dimensions();
    if max_edge == 0 || w == 0 || h == 0 {
        return None;
    }
    let longest = w.max(h);
    if longest <= max_edge {
        return None;
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let nw = ((f64::from(w) * scale).round() as u32).clamp(1, max_edge);
    let nh = ((f64::from(h) * scale).round() as u32).clamp(1, max_edge);
    Some(image::imageops::resize(
        image,
        nw,
        nh,
        image::imageops::FilterType::Lanczos3,
    ))
}

/// Encode an RGBA frame to lossy WebP at `quality` (10-95).
pub fn encode_webp(image: &RgbaImage, quality: f32) -> Result<Vec<u8>> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        bail!("cannot encode an empty frame");
    }
    let encoder = webp::Encoder::from_rgba(image.as_raw(), w, h);
    let mem = encoder.encode(quality.clamp(10.0, 95.0));
    Ok(mem.to_vec())
}

/// Write bytes to `path` atomically via a sibling temp file and rename.
pub fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating image directory {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| anyhow!("invalid image path {}", path.display()))?;
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming image into {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn encodes_lossy_webp_and_decodes_back() {
        let mut img = RgbaImage::from_pixel(64, 48, Rgba([30, 120, 210, 255]));
        for x in 0..16 {
            img.put_pixel(x, x % 48, Rgba([255, 255, 255, 255]));
        }
        let bytes = encode_webp(&img, 70.0).unwrap();
        assert!(bytes.len() > 12);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WEBP");
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
        let rgb = decoded.to_rgb8();
        let px = rgb.get_pixel(40, 24);
        assert!((px[0] as i32 - 30).abs() < 20, "{px:?}");
        assert!((px[2] as i32 - 210).abs() < 20, "{px:?}");
    }

    #[test]
    fn quality_changes_size_and_empty_is_rejected() {
        let img = RgbaImage::from_fn(128, 128, |x, y| Rgba([(x * 2) as u8, (y * 2) as u8, ((x + y) % 256) as u8, 255]));
        let lo = encode_webp(&img, 10.0).unwrap();
        let hi = encode_webp(&img, 95.0).unwrap();
        assert!(hi.len() > lo.len(), "hi={} lo={}", hi.len(), lo.len());
        assert!(encode_webp(&RgbaImage::new(0, 0), 70.0).is_err());
    }

    #[test]
    fn downscale_limits_longest_edge_and_keeps_aspect() {
        let wide = RgbaImage::from_pixel(800, 600, Rgba([10, 20, 30, 255]));
        let small = downscale_to_max_edge(&wide, 400).unwrap();
        assert_eq!(small.dimensions(), (400, 300));

        let tall = RgbaImage::from_pixel(600, 800, Rgba([10, 20, 30, 255]));
        let small = downscale_to_max_edge(&tall, 400).unwrap();
        assert_eq!(small.dimensions(), (300, 400));

        let odd = RgbaImage::from_pixel(1000, 333, Rgba([10, 20, 30, 255]));
        let small = downscale_to_max_edge(&odd, 400).unwrap();
        assert_eq!(small.dimensions(), (400, 133));
    }

    #[test]
    fn downscale_is_noop_when_fitting_or_disabled() {
        let img = RgbaImage::from_pixel(800, 600, Rgba([10, 20, 30, 255]));
        assert!(downscale_to_max_edge(&img, 800).is_none());
        assert!(downscale_to_max_edge(&img, 1920).is_none());
        assert!(downscale_to_max_edge(&img, 0).is_none());
    }

    #[test]
    fn downscaled_frame_encodes_smaller() {
        let img = RgbaImage::from_fn(1280, 720, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
        });
        let full = encode_webp(&img, 70.0).unwrap();
        let small = downscale_to_max_edge(&img, 640).unwrap();
        assert_eq!(small.dimensions(), (640, 360));
        let reduced = encode_webp(&small, 70.0).unwrap();
        assert!(
            reduced.len() < full.len(),
            "reduced={} full={}",
            reduced.len(),
            full.len()
        );
        let decoded = image::load_from_memory_with_format(&reduced, image::ImageFormat::WebP).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (640, 360));
    }

    #[test]
    fn write_atomic_creates_dirs_and_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("2026/12/18/frame.webp");
        write_atomic(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind");
    }
}
