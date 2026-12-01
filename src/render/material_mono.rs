//! Measured monochrome image-material extraction with bounded work buffers.
//! No Native image values or payload bytes are embedded here.

use crate::{LayerLineEffect, PixelFormat, RasterImage, Result};

const WORK_PIXELS: usize = 256 * 256;
const BINS: usize = 362;

pub(super) fn working_bytes(width: usize, height: usize) -> u64 {
    (width * height + WORK_PIXELS * 14 + BINS * 4 + 256) as u64
}

struct Work {
    gray: Vec<u8>,
    gx: Vec<i32>,
    gy: Vec<i32>,
    magnitude: Vec<i32>,
    flags: Vec<u8>,
}

impl Work {
    fn new() -> Self {
        Self {
            gray: vec![255; WORK_PIXELS],
            gx: vec![0; WORK_PIXELS],
            gy: vec![0; WORK_PIXELS],
            magnitude: vec![0; WORK_PIXELS],
            flags: vec![0; WORK_PIXELS],
        }
    }

    fn read(
        &mut self,
        source: &[u8],
        size: (usize, usize),
        origin: (i64, i64),
        w: usize,
        h: usize,
    ) {
        assert!(w * h <= WORK_PIXELS);
        self.gray[..w * h].fill(255);
        let dx = usize::from(origin.0 < 0);
        let dy = usize::from(origin.1 < 0);
        for y in dy..h {
            for x in dx..w {
                let sx = origin.0.max(0) as usize + x - dx;
                let sy = origin.1.max(0) as usize + y - dy;
                if sx < size.0 && sy < size.1 {
                    self.gray[y * w + x] = source[sy * size.0 + sx];
                }
            }
        }
    }

    fn analyze(&mut self, w: usize, h: usize) {
        self.flags[..w * h].fill(0);
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let left = y * w + x.saturating_sub(1);
                let right = y * w + (x + 1).min(w - 1);
                let top = y.saturating_sub(1) * w + x;
                let bottom = (y + 1).min(h - 1) * w + x;
                let dx = i32::from(self.gray[right]) - i32::from(self.gray[left]);
                let dy = i32::from(self.gray[bottom]) - i32::from(self.gray[top]);
                self.gx[i] = dx;
                self.gy[i] = dy;
                self.magnitude[i] = (f64::from(dx * dx + dy * dy).sqrt() + 0.5) as i32;
            }
        }
        for y in 1..h.saturating_sub(1) {
            for x in 1..w.saturating_sub(1) {
                let i = y * w + x;
                let c = self.magnitude[i];
                if c == 0 {
                    continue;
                }
                let (dx, dy) = (self.gx[i], self.gy[i]);
                let m = &self.magnitude;
                let (west, east, north, south) = (m[i - 1], m[i + 1], m[i - w], m[i + w]);
                let (nw, ne, sw, se) = (m[i - w - 1], m[i - w + 1], m[i + w - 1], m[i + w + 1]);
                let (u1, v1, u2, v2) = if dx >= 0 && dy >= 0 {
                    if dx >= dy {
                        (c - west, nw - west, c - east, se - east)
                    } else {
                        (north - nw, north - c, south - se, south - c)
                    }
                } else if dx < 0 && dy >= 0 {
                    if -dx >= dy {
                        (east - c, ne - east, west - c, sw - west)
                    } else {
                        (ne - north, north - c, sw - south, south - c)
                    }
                } else if dx >= 0 && dy < 0 {
                    if dx >= -dy {
                        (c - west, west - sw, c - east, east - ne)
                    } else {
                        (south - sw, c - south, north - ne, c - north)
                    }
                } else if -dx > -dy {
                    (east - c, east - se, west - c, west - nw)
                } else {
                    (se - south, c - south, nw - north, c - north)
                };
                let xp = -f64::from(dx) / f64::from(c);
                let yp = f64::from(dy) / f64::from(c);
                let first = f64::from(u1).mul_add(xp, yp * f64::from(v1));
                let second = f64::from(u2).mul_add(xp, yp * f64::from(v2));
                if second < 0.0 && first <= 0.0 {
                    self.flags[i] = 128;
                }
            }
        }
    }

    fn thresholds(&self, n: usize, density: f64, garbage: f64) -> (i32, i32) {
        let mut histogram = [0_u32; BINS];
        for i in 0..n {
            if self.flags[i] == 128 {
                histogram[self.magnitude[i] as usize] += 1;
            }
        }
        let maximum = (1..BINS).rfind(|&i| histogram[i] != 0).unwrap_or(1);
        let mut high = 1;
        if maximum >= 3 {
            let total: u32 = histogram[1..].iter().sum();
            let target = (f64::from(total) * density / 10.0 + 0.5) as u32;
            let mut cumulative = histogram[1];
            while cumulative < target && high < maximum - 1 {
                high += 1;
                cumulative += histogram[high];
            }
        }
        let low = (high as f64 * garbage / 10.0 + 0.5) as i32;
        (high as i32, low)
    }

    fn follow(&mut self, w: usize, h: usize, high: i32, low: i32) {
        // The fast Native routine keeps seed-relative pointers even while
        // popping coordinates. Already reached strong pixels skip later seeds.
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                if self.flags[i] != 128 || self.magnitude[i] < high {
                    continue;
                }
                self.flags[i] = 255;
                for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                    for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                        let j = yy * w + xx;
                        if self.flags[j] == 128 && self.magnitude[j] > low {
                            self.flags[j] = 255;
                        }
                    }
                }
            }
        }
    }
}

fn matte_gray(pixel: &[u8; 4]) -> u8 {
    let [r, g, b, a] = std::array::from_fn::<_, 4, _>(|i| f64::from(pixel[i]) * 16_843_009.0);
    let luma =
        (b.mul_add(0.114478, r.mul_add(0.298912, g * 0.586611)) / 4_294_967_295.0).clamp(0.0, 1.0);
    let density = ((1.0 - luma) * a + 0.50000001) as u64;
    255 - (density >> 24) as u8
}

fn extract_pixels(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    bounds: [usize; 4],
    effect: LayerLineEffect,
    table: &[u8; 256],
    source_mask: Option<&dyn Fn(usize, usize) -> u8>,
) {
    let density = effect.monochrome_density_parameter_raw();
    let garbage = effect.monochrome_garbage_removal_raw();
    let line_width = effect.width_adjustment_raw() as usize;
    let black_fill = effect.black_fill_enabled_raw() == 1;
    let black_threshold = effect.black_fill_threshold_word_raw().to_be_bytes()[0];
    let radius = 1 + usize::from(line_width != 0);
    let mut gray: Vec<_> = pixels.as_chunks::<4>().0.iter().map(matte_gray).collect();
    let mut work = Work::new();
    let [left, top, right, bottom] = bounds;
    work.read(
        &gray,
        (width, height),
        (left as i64, top as i64),
        right - left,
        bottom - top,
    );
    work.analyze(right - left, bottom - top);
    let (high, low) = work.thresholds((right - left) * (bottom - top), density, garbage);
    // Native Original statistics precede the masked-image work plane.
    if let Some(mask) = source_mask {
        for (index, (pixel, value)) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&mut gray)
            .enumerate()
        {
            let x = index % width;
            let y = index / width;
            pixel[3] = (u32::from(pixel[3]) * u32::from(mask(x, y)) / 255) as u8;
            *value = matte_gray(pixel);
        }
    }
    // The histogram uses the unposterized original-image extent.
    // Posterization affects work pixels and retained alpha afterward.
    if effect.posterization_enabled_raw() == 1 {
        for (pixel, value) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(&mut gray) {
            let luma = (298_912 * u32::from(pixel[0])
                + 586_611 * u32::from(pixel[1])
                + 114_478 * u32::from(pixel[2]))
                / 1_000_000;
            pixel[..3].fill(table[luma as usize]);
            pixel[3] = 255 - table[usize::from(255 - pixel[3])];
            *value = matte_gray(pixel);
        }
    }
    for ty in (0..height).step_by(256) {
        for tx in (0..width).step_by(256) {
            let tw = (width - tx).min(256);
            let th = (height - ty).min(256);
            let count_x =
                ((tx + tw + radius).min(width) - 1) / 256 - tx.saturating_sub(radius) / 256 + 1;
            let count_y =
                ((ty + th + radius).min(height) - 1) / 256 - ty.saturating_sub(radius) / 256 + 1;
            let split = count_x * count_y > 1;
            let xs = if split && tw + 2 * radius > 256 {
                [0, tw / 2, tw]
            } else {
                [0, tw, tw]
            };
            let ys = if split && th + 2 * radius > 256 {
                [0, th / 2, th]
            } else {
                [0, th, th]
            };
            for y_pair in ys.windows(2).filter(|a| a[0] < a[1]) {
                for x_pair in xs.windows(2).filter(|a| a[0] < a[1]) {
                    let (x0, y0, x1, y1) = (
                        tx + x_pair[0],
                        ty + y_pair[0],
                        tx + x_pair[1],
                        ty + y_pair[1],
                    );
                    let halo = radius * usize::from(split);
                    let ww = x1 - x0 + 2 * halo;
                    let wh = y1 - y0 + 2 * halo;
                    work.read(
                        &gray,
                        (width, height),
                        (x0 as i64 - halo as i64, y0 as i64 - halo as i64),
                        ww,
                        wh,
                    );
                    work.analyze(ww, wh);
                    work.follow(ww, wh, high, low);
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let sx = x - x0 + radius;
                            let sy = y - y0 + radius;
                            let connected = |xx: i64, yy: i64| {
                                xx >= 0 && yy >= 0 && xx < ww as i64 && yy < wh as i64 && {
                                    let i = yy as usize * ww + xx as usize;
                                    let density = 255 - work.gray[i];
                                    work.flags[i] == 255
                                        || (black_fill
                                            && density != 0
                                            && density >= black_threshold)
                                }
                            };
                            let taps = [(1, 0), (0, 1), (-1, 0), (0, -1), (-1, 1)];
                            let black = connected(sx as i64, sy as i64)
                                || taps
                                    .into_iter()
                                    .take(line_width)
                                    .any(|(dx, dy)| connected(sx as i64 - dx, sy as i64 - dy));
                            let value = if black { 0 } else { 255 };
                            let i = (y * width + x) * 4;
                            pixels[i..i + 3].fill(value);
                        }
                    }
                }
            }
        }
    }
    for y in 0..height {
        for x in 0..width {
            if x < left + 3 || x >= right - 3 || y < top + 3 || y >= bottom - 3 {
                pixels[(y * width + x) * 4..(y * width + x + 1) * 4].fill(0);
            }
        }
    }
}

pub(super) fn calibrated_dimensions(width: u32, height: u32) -> bool {
    matches!(
        (width, height),
        (256, 32)
            | (256, 127)
            | (256, 128)
            | (512, 128)
            | (512, 256)
            | (1280, 512)
            | (512, 768)
            | (768, 768)
    )
}

pub(super) fn apply(
    image: RasterImage,
    bounds: [usize; 4],
    effect: LayerLineEffect,
    table: &[u8; 256],
) -> Result<RasterImage> {
    let (width, height) = (image.width(), image.height());
    let mut pixels = image.into_pixels();
    extract_pixels(
        &mut pixels,
        width as usize,
        height as usize,
        bounds,
        effect,
        table,
        None,
    );
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)
}

pub(super) fn apply_masked<F: Fn(usize, usize) -> u8>(
    image: RasterImage,
    bounds: [usize; 4],
    effect: LayerLineEffect,
    table: &[u8; 256],
    mask: F,
) -> Result<RasterImage> {
    let (width, height) = (image.width(), image.height());
    let mut pixels = image.into_pixels();
    extract_pixels(
        &mut pixels,
        width as usize,
        height as usize,
        bounds,
        effect,
        table,
        Some(&mask),
    );
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_density_copy_quantizes_after_expanding_alpha() {
        // Anonymous RGB8 boundary values for the Native density-copy rule;
        // the monochrome matrix also checks spatially varying partial alpha.
        assert_eq!(matte_gray(&[0, 0, 0, 128]), 127);
        assert_eq!(matte_gray(&[0, 255, 0, 255]), 150);
        assert_eq!(matte_gray(&[255, 255, 255, 128]), 255);
        assert_eq!(matte_gray(&[17, 93, 201, 0]), 255);
    }

    #[test]
    fn native_negative_copy_origin_uses_one_destination_pixel() {
        // Anonymous width-halo boundary: a negative source coordinate maps
        // to destination1 for both halo1 and halo2, rather than abs(origin).
        let mut work = Work::new();
        for origin in [(-1, -1), (-2, -2)] {
            work.read(&[1, 2, 3, 4], (2, 2), origin, 4, 4);
            assert_eq!(
                &work.gray[..16],
                &[
                    255, 255, 255, 255, 255, 1, 2, 255, 255, 3, 4, 255, 255, 255, 255, 255
                ]
            );
        }
    }
}
