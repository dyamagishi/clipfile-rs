//! Expression-color preview on an ordinary color raster. Material caches have
//! separate reduction rules and must not be converted a second time.
use super::{Database, Layer, RasterImage, Result, neutral, unsupported};
use rusqlite::types::Value;

#[derive(Clone, Copy)]
pub(super) struct Preview {
    black: bool,
    white: bool,
    thresholds: Option<(u8, u8)>,
    reflect_opacity: bool,
}

fn threshold(raw: i64) -> Option<u8> {
    let word = u32::try_from(raw).ok()?;
    let byte = (word >> 24) as u8;
    (word == 0x8000_0000 || word == u32::from_be_bytes([byte; 4])).then_some(byte)
}

pub(super) fn read(db: &Database, layer: &Layer) -> Result<Option<Preview>> {
    let id = layer.id();
    if !matches!(layer.kind().raw(), 1 | 3)
        || !db.schema().has_column("Layer", "UsePreviewColorType")
    {
        return Ok(None);
    }
    let enabled: Value = db.connection().query_row(
        "SELECT UsePreviewColorType FROM Layer WHERE MainId=?1",
        [id],
        |row| row.get(0),
    )?;
    if neutral(&enabled) {
        return Ok(None);
    }
    if enabled != Value::Integer(1)
        || layer.is_folder()
        || (layer.visibility_flags() & 2 != 0) != (layer.kind().raw() == 3)
        || layer.blend_mode().raw() != 0
    {
        return unsupported(Some(id), "raster expression context is not calibrated");
    }
    let fields = [
        "PreviewColorTypeIndex",
        "PreviewColorTypeBlackChecked",
        "PreviewColorTypeWhiteChecked",
        "PreviewColorTypeColorToAlpha",
        "PreviewColorTypeApplyOpacity",
        "PreviewColorTypeThresholdImage",
        "PreviewColorTypeThresholdAlpha",
        "PreviewColorTypeApplyOpacityNewRender",
    ];
    if fields
        .iter()
        .any(|name| !db.schema().has_column("Layer", name))
    {
        return unsupported(Some(id), "incomplete raster expression settings");
    }
    let values: [i64; 8] = db.connection().query_row(
        &format!("SELECT {} FROM Layer WHERE MainId=?1", fields.join(",")),
        [id],
        |r| {
            Ok([
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ])
        },
    )?;
    let [kind, black, white, 1, reflect @ (0 | 1), image, alpha, 1] = values else {
        return unsupported(Some(id), "unknown raster expression flags");
    };
    if !matches!((black, white), (0, 1) | (1, 0) | (1, 1)) {
        return unsupported(Some(id), "unknown raster expression colors");
    }
    let thresholds = match kind {
        1 => None,
        2 => {
            let (Some(image), Some(alpha)) = (threshold(image), threshold(alpha)) else {
                return unsupported(Some(id), "unknown monochrome threshold encoding");
            };
            Some((image, alpha))
        }
        _ => return unsupported(Some(id), "unknown raster expression type"),
    };
    Ok(Some(Preview {
        black: black == 1,
        white: white == 1,
        thresholds,
        reflect_opacity: kind == 2 && reflect == 1,
    }))
}

// Monochrome thresholds act on the source before dilation. CSP also
// binarizes the antialiased coverage of the resulting border.
pub(super) fn quantize_edge(image: &mut RasterImage) {
    for mut pixel in image.rgba8_pixels_mut().unwrap() {
        pixel.a = if pixel.a >= 128 { 255 } else { 0 };
    }
}

/// Watercolor reads continuous gray even for a two-ink monochrome preview.
pub(super) fn continuous_gray(image: &mut RasterImage) {
    for mut p in image.rgba8_pixels_mut().unwrap() {
        let gray = super::line::luminance(p.r, p.g, p.b) as u8;
        [p.r, p.g, p.b] = [gray; 3];
    }
}

impl Preview {
    // Applied only to a newly sampled original. Stored material rasters
    // already have the expression-color conversion baked in.
    pub(super) fn material_monochrome(image_threshold: u8) -> Self {
        Self {
            black: true,
            white: true,
            thresholds: Some((image_threshold, 128)),
            reflect_opacity: true,
        }
    }

    pub(super) fn default_both_inks(self) -> bool {
        self.black
            && self.white
            && matches!(self.thresholds, None | Some((128, 128)))
            && (!self.monochrome() || self.reflect_opacity)
    }

    pub(super) fn monochrome(self) -> bool {
        self.thresholds.is_some()
    }
    pub(super) fn suppresses_border(self, opacity: u32) -> bool {
        self.reflect_opacity
            && self
                .thresholds
                .is_some_and(|(_, cutoff)| super::scaled_alpha(255, opacity) < cutoff)
    }

    pub(super) fn apply_before_opacity(self, image: &mut RasterImage) {
        let mut full = 256;
        self.apply(image, &mut full);
    }

    fn gray_alpha(self, gray: u8, alpha: u8) -> (u8, u8) {
        if let Some((image, cutoff)) = self.thresholds {
            let white = gray >= image;
            let enabled = if white { self.white } else { self.black };
            return (
                if white { 255 } else { 0 },
                if enabled && alpha != 0 && alpha >= cutoff {
                    255
                } else {
                    0
                },
            );
        }
        if self.black && self.white {
            return (gray, alpha);
        }
        let coverage = if self.white { gray } else { 255 - gray };
        (
            if self.white { 255 } else { 0 },
            (u16::from(alpha) * u16::from(coverage) / 255) as u8,
        )
    }

    pub(super) fn apply(self, image: &mut RasterImage, opacity: &mut u32) {
        let scale = if self.reflect_opacity {
            std::mem::replace(opacity, 256)
        } else {
            256
        };
        for mut pixel in image.rgba8_pixels_mut().unwrap() {
            let gray = super::line::luminance(pixel.r, pixel.g, pixel.b) as u8;
            let (value, alpha) = self.gray_alpha(gray, super::scaled_alpha(pixel.a, scale));
            pixel.r = value;
            pixel.g = value;
            pixel.b = value;
            pixel.a = alpha;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome_edge_removes_fractional_coverage() {
        let mut input = RasterImage::from_pixels(
            2,
            1,
            crate::PixelFormat::Rgba8,
            vec![255, 255, 255, 127, 255, 255, 255, 128],
        )
        .unwrap();
        quantize_edge(&mut input);
        assert_eq!(input.pixels()[3], 0);
        assert_eq!(input.pixels()[7], 255);
    }

    #[test]
    fn material_image_cutoff_does_not_shift_the_alpha_cutoff() {
        let light = Preview::material_monochrome(127);
        assert_eq!(light.gray_alpha(127, 128), (255, 255));
        assert_eq!(light.gray_alpha(127, 127), (255, 0));
        assert_eq!(
            Preview::material_monochrome(128).gray_alpha(127, 128),
            (0, 255)
        );
    }

    #[test]
    fn monochrome_thresholds_are_independent_and_inclusive() {
        let both = Preview {
            black: true,
            white: true,
            reflect_opacity: true,
            thresholds: Some((72, 192)),
        };
        assert_eq!(both.gray_alpha(71, 192), (0, 255));
        assert_eq!(both.gray_alpha(72, 192), (255, 255));
        assert_eq!(both.gray_alpha(72, 191), (255, 0));
        let white = Preview {
            black: false,
            ..both
        };
        assert_eq!(white.gray_alpha(71, 255), (0, 0));
        assert_eq!(white.gray_alpha(72, 192), (255, 255));
        let black = Preview {
            white: false,
            ..both
        };
        assert_eq!(black.gray_alpha(72, 255), (255, 0));
        assert_eq!(black.gray_alpha(71, 192), (0, 255));
    }

    #[test]
    fn gray_single_ink_quantizes_brightness_before_opacity() {
        let white = Preview {
            black: false,
            white: true,
            reflect_opacity: false,
            thresholds: None,
        };
        let black = Preview {
            black: true,
            white: false,
            ..white
        };
        let both = Preview {
            black: true,
            ..white
        };
        let gray = super::super::line::luminance(124, 0, 0) as u8;
        assert_eq!(both.gray_alpha(gray, 32), (37, 32));
        assert_eq!(white.gray_alpha(gray, 32), (255, 4));
        assert_eq!(black.gray_alpha(gray, 32), (0, 27));
        assert_eq!(black.gray_alpha(255, 255), (0, 0));
    }

    #[test]
    fn threshold_words_preserve_half_and_replicated_byte_encodings() {
        assert_eq!(threshold(0x8000_0000), Some(128));
        assert_eq!(threshold(0x4848_4848), Some(72));
        assert_eq!(threshold(0xc0c0_c0c0), Some(192));
        for word in [-1, 0x4800_0000, 0x1_0000_0000] {
            assert_eq!(threshold(word), None);
        }
    }
}
