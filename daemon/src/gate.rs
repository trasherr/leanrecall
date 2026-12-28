//! Change gate: downscale each frame to a small luma signature, compare
//! per-tile mean luma against the last *kept* frame and report how many tiles
//! changed. Cheap and allocation-light; no ML.

use image::RgbaImage;
use leanrecall_core::config::GateConfig;

pub const SIG_W: usize = 64;
pub const SIG_H: usize = 36;
const TILE: usize = 8;

/// Result of evaluating one frame against the previously committed signature.
pub struct GateEval {
    pub changed: bool,
    /// Number of 8x8 tiles whose mean luma moved by at least `tile_delta`.
    pub tiles_changed: usize,
    sig: Vec<u8>,
}

pub struct Gate {
    prev: Option<Vec<u8>>,
    tile_delta: i32,
    min_tiles: usize,
    total_tiles: usize,
}

impl Gate {
    pub fn from_config(cfg: &GateConfig) -> Self {
        Self::new(cfg.tile_delta, cfg.min_tiles_changed)
    }

    pub fn new(tile_delta: u8, min_tiles_changed: usize) -> Self {
        let rows = (SIG_H + TILE - 1) / TILE;
        let cols = (SIG_W + TILE - 1) / TILE;
        Self {
            prev: None,
            tile_delta: i32::from(tile_delta.max(1)),
            min_tiles: min_tiles_changed.max(1),
            total_tiles: rows * cols,
        }
    }

    #[cfg(test)]
    pub fn total_tiles(&self) -> usize {
        self.total_tiles
    }

    #[cfg(test)]
    pub fn has_baseline(&self) -> bool {
        self.prev.is_some()
    }

    /// Compare `img` with the last committed signature. Does not mutate the
    /// gate: call [`Gate::commit`] once the frame is actually kept, so skipped
    /// frames never reset the baseline.
    pub fn evaluate(&mut self, img: &RgbaImage) -> GateEval {
        let sig = signature(img);
        let Some(prev) = &self.prev else {
            return GateEval {
                changed: true,
                tiles_changed: self.total_tiles,
                sig,
            };
        };
        let mut tiles_changed = 0usize;
        let mut ty = 0usize;
        while ty < SIG_H {
            let y_end = (ty + TILE).min(SIG_H);
            let mut tx = 0usize;
            while tx < SIG_W {
                let x_end = (tx + TILE).min(SIG_W);
                let mut a = 0u32;
                let mut b = 0u32;
                let mut n = 0u32;
                for y in ty..y_end {
                    let row = y * SIG_W;
                    for x in tx..x_end {
                        a += u32::from(sig[row + x]);
                        b += u32::from(prev[row + x]);
                        n += 1;
                    }
                }
                let ma = (a / n) as i32;
                let mb = (b / n) as i32;
                if (ma - mb).abs() >= self.tile_delta {
                    tiles_changed += 1;
                }
                tx += TILE;
            }
            ty += TILE;
        }
        GateEval {
            changed: tiles_changed >= self.min_tiles,
            tiles_changed,
            sig,
        }
    }

    /// Make this frame's signature the new baseline.
    pub fn commit(&mut self, eval: &GateEval) {
        self.prev = Some(eval.sig.clone());
    }
}

/// Downscale to 64x36 and convert to luma using box averaging.
pub fn signature(img: &RgbaImage) -> Vec<u8> {
    let (w, h) = img.dimensions();
    let mut out = vec![0u8; SIG_W * SIG_H];
    if w == 0 || h == 0 {
        return out;
    }
    let w = w as usize;
    let h = h as usize;
    let raw = img.as_raw();
    for gy in 0..SIG_H {
        let y0 = gy * h / SIG_H;
        let y1 = (((gy + 1) * h) / SIG_H).max(y0 + 1).min(h);
        for gx in 0..SIG_W {
            let x0 = gx * w / SIG_W;
            let x1 = (((gx + 1) * w) / SIG_W).max(x0 + 1).min(w);
            // Weighted RGB sum (ITU-R BT.601, weights total 256) for all pixels
            // in the destination cell; divide by 256 * count at the end.
            let mut sum = 0u64;
            let mut n = 0u64;
            for y in y0..y1 {
                let row = y * w * 4;
                for x in x0..x1 {
                    let i = row + x * 4;
                    let r = u64::from(raw[i]);
                    let g = u64::from(raw[i + 1]);
                    let b = u64::from(raw[i + 2]);
                    sum += 77 * r + 150 * g + 29 * b;
                    n += 1;
                }
            }
            out[gy * SIG_W + gx] = if n == 0 {
                0
            } else {
                ((sum + n * 128) / (n * 256)).min(255) as u8
            };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn solid(w: u32, h: u32, rgb: [u8; 3]) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([rgb[0], rgb[1], rgb[2], 255]))
    }

    fn fill_rect(img: &mut RgbaImage, x0: u32, y0: u32, w: u32, h: u32, rgb: [u8; 3]) {
        for y in y0..(y0 + h).min(img.height()) {
            for x in x0..(x0 + w).min(img.width()) {
                img.put_pixel(x, y, Rgba([rgb[0], rgb[1], rgb[2], 255]));
            }
        }
    }

    #[test]
    fn signature_shape_and_luma() {
        let black = solid(1280, 720, [0, 0, 0]);
        assert!(signature(&black).iter().all(|&v| v == 0));
        let white = solid(640, 360, [255, 255, 255]);
        assert!(signature(&white).iter().all(|&v| v == 255));
        let red = solid(64, 36, [255, 0, 0]);
        assert_eq!(signature(&red).iter().all(|&v| v == 77), true);
        assert_eq!(signature(&RgbaImage::new(0, 0)).len(), SIG_W * SIG_H);
    }

    #[test]
    fn first_frame_always_changes_then_static_frames_do_not() {
        let mut gate = Gate::new(6, 2);
        let img = solid(800, 600, [40, 80, 120]);
        let first = gate.evaluate(&img);
        assert!(first.changed);
        assert_eq!(first.tiles_changed, gate.total_tiles());
        assert_eq!(gate.total_tiles(), 40);
        gate.commit(&first);

        let second = gate.evaluate(&img);
        assert!(!second.changed);
        assert_eq!(second.tiles_changed, 0);
    }

    #[test]
    fn tiny_global_noise_and_cursor_blink_are_ignored() {
        let mut gate = Gate::new(6, 2);
        let base = solid(800, 600, [100, 100, 100]);
        let first = gate.evaluate(&base);
        gate.commit(&first);

        // Uniform +3 luma: below the per-tile delta everywhere.
        let brighter = solid(800, 600, [103, 103, 103]);
        let ev = gate.evaluate(&brighter);
        assert!(!ev.changed);
        assert_eq!(ev.tiles_changed, 0);

        // A small 10x10 cursor-like patch only touches 1-4 tiles but we require 2;
        // 8x8 px patch maps to a tiny fraction of a tile, so nothing crosses 6.
        let mut blink = base.clone();
        fill_rect(&mut blink, 400, 300, 12, 12, [255, 255, 255]);
        let ev = gate.evaluate(&blink);
        assert!(!ev.changed, "tiles changed: {}", ev.tiles_changed);
    }

    #[test]
    fn real_content_changes_are_detected_and_not_committed_until_kept() {
        let mut gate = Gate::new(6, 2);
        let base = solid(800, 600, [30, 30, 30]);
        let first = gate.evaluate(&base);
        gate.commit(&first);

        // A 320x240 white block covers several 8x8-tile cells of the 64x36 signature.
        let mut changed = base.clone();
        fill_rect(&mut changed, 0, 0, 320, 240, [250, 250, 250]);
        let ev = gate.evaluate(&changed);
        assert!(ev.changed);
        assert!(ev.tiles_changed >= 4, "tiles: {}", ev.tiles_changed);

        // Evaluating again without commit still compares against the old base.
        let ev2 = gate.evaluate(&changed);
        assert!(ev2.changed);
        assert_eq!(ev2.tiles_changed, ev.tiles_changed);

        // Committing establishes the new baseline.
        gate.commit(&ev2);
        let ev3 = gate.evaluate(&changed);
        assert!(!ev3.changed);
        assert_eq!(ev3.tiles_changed, 0);
    }

    #[test]
    fn fewer_than_min_tiles_is_not_a_change() {
        // With a single tile required, a small block that only crosses one tile
        // can be tuned; with 2 tiles, a block aligned inside one tile is ignored.
        let mut gate = Gate::new(6, 2);
        let base = solid(640, 360, [20, 20, 20]);
        let first = gate.evaluate(&base);
        gate.commit(&first);

        // 64x36 -> each tile is 8x8 signature px = 80x80 source px at 640x360.
        let mut one_tile = base.clone();
        fill_rect(&mut one_tile, 10, 10, 60, 60, [240, 240, 240]);
        let ev = gate.evaluate(&one_tile);
        assert_eq!(ev.tiles_changed, 1);
        assert!(!ev.changed);

        let mut two_tiles = base.clone();
        fill_rect(&mut two_tiles, 10, 10, 140, 60, [240, 240, 240]);
        let ev = gate.evaluate(&two_tiles);
        assert_eq!(ev.tiles_changed, 2);
        assert!(ev.changed);
    }
}
