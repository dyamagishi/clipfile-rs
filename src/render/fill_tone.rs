//! Recognizes the measured solid-fill primitive, independently of its render cache.

use crate::{Database, Layer, Result};
use rusqlite::{OptionalExtension, types::Value};

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn named(bytes: &[u8], offset: usize, name: &str) -> bool {
    word(bytes, offset) as usize == name.len()
        && bytes[offset + 4..offset + 4 + name.len() * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .zip(name.bytes())
            .all(|(pair, expected)| *pair == [0, expected])
}

fn solid_layout(bytes: &[u8], circle: bool) -> bool {
    if bytes.len() != 300
        || word(bytes, 0) != 300
        || word(bytes, 4) != 2
        || !named(bytes, 8, "GradationData")
        || word(bytes, 38) != 80
        || !named(bytes, 122, "GradationSetting")
        || !named(bytes, 226, "GradationSettingAdd0001")
        || word(bytes, 276) != 20
    {
        return false;
    }
    // The measured solid selector retains an inactive two-stop gradient.
    // Its active color is repeated in the additional solid-color record.
    // Specified-density tone generation does not use that RGB value.
    let data = &bytes[42..122];
    // A converted solid stores fixed-color stops (0,0) instead of
    // foreground/background selectors (1,2) in the dormant gradient.
    if !(matches!((word(data, 40), word(data, 68)), (1, 2))
        || circle && (word(data, 40), word(data, 68)) == (0, 0))
    {
        return false;
    }
    for (offset, expected) in [
        (0, 24),
        (4, 28),
        (8, 2),
        (12, 16),
        (20, 3),
        (36, u32::MAX),
        (44, 0),
        (48, 0),
        (64, u32::MAX),
        (72, 32768),
        (76, 0),
    ] {
        if word(data, offset) != expected {
            return false;
        }
    }
    // The unused end color may retain the drawing subcolor even
    // though the active solid color is stored independently.
    if !(word(data, 16) == 1 || circle && word(data, 16) == 0)
        || (!circle && data[52..64] != [255; 12])
        || !circle && bytes[66..78] != bytes[284..296]
        || bytes[66..78]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|channel| channel.iter().any(|v| *v != channel[0]))
        || [word(bytes, 158), word(bytes, 162), word(bytes, 166)] != [0, 0, 1]
        || word(bytes, 280) != 1
        || !(word(bytes, 296) == 1 || circle && word(bytes, 296) == 0)
    {
        return false;
    }
    let geometry: [f64; 7] = std::array::from_fn(|i| {
        f64::from_be_bytes(bytes[170 + i * 8..178 + i * 8].try_into().unwrap())
    });
    if !circle {
        return geometry == [100., 100., 90., 128., 0., 128., 32.];
    }
    // A solid fill retains an inactive vertical gradient spanning the
    // selection bounds. Its position is not the origin of the dot screen.
    let [sx, sy, angle, x0, y0, x1, y1] = geometry;
    sx == 100.
        && sy == 100.
        && angle == 0.
        && x0 == x1
        && x0.is_finite()
        && y0.is_finite()
        && y1.is_finite()
        && y1 > y0
}

pub(super) fn unmasked(database: &Database, layer: &Layer) -> Result<bool> {
    if layer.kind().raw() != 0
        || layer.is_folder()
        || layer.masking_flags() != 0
        || layer.visibility_flags() & 2 != 0
        || ![
            "DrawToRenderOffscreenType",
            "GradationFillInfo",
            "LayerLayerMaskMipmap",
        ]
        .iter()
        .all(|col| database.schema().has_column("Layer", col))
    {
        return Ok(false);
    }
    Ok(database.connection().query_row(
        "SELECT coalesce(DrawToRenderOffscreenType=60 AND coalesce(LayerLayerMaskMipmap,0)=0 AND length(GradationFillInfo) BETWEEN 300 AND 65536,0) FROM Layer WHERE MainId=?1",
        [layer.id()],|r|r.get(0))?)
}

pub(super) fn calibrated(
    database: &Database,
    layer: &Layer,
    circle_dpi: Option<f64>,
) -> Result<bool> {
    let circle = circle_dpi.is_some();
    let no_mask = circle_dpi.is_some_and(|d| d >= 600.) && unmasked(database, layer)?;
    if !no_mask && layer.kind().raw() != 2
        || layer.is_folder()
        || layer.folder_flags() != 0
        || layer.is_clipped()
        || (layer.opacity() != 256 && !circle)
        || !(layer.blend_mode().raw() == 0
            || layer.blend_mode().raw() == 2 && circle_dpi.is_some_and(|v| v >= 600.))
        || !no_mask && !matches!(layer.visibility_flags(), 2 | 3)
        || !(layer.masking_flags() == 1 || circle && layer.masking_flags() == 0)
    {
        return Ok(false);
    }
    // Moving the layer translates its mask. The screen stays aligned to
    // the page and the old offscreen offset cancels the translation.
    let (x, y): (i64, i64) = if circle_dpi.is_some_and(|dpi| dpi >= 600.)
        && ["LayerOffsetX", "LayerOffsetY"]
            .iter()
            .all(|col| database.schema().has_column("Layer", col))
    {
        database.connection().query_row(
            "SELECT LayerOffsetX,LayerOffsetY FROM Layer WHERE MainId=?1",
            [layer.id()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    } else {
        (0, 0)
    };
    if x.unsigned_abs() > i32::MAX as u64 || y.unsigned_abs() > i32::MAX as u64 {
        return Ok(false);
    }
    for (column, expected) in [
        ("DrawToRenderOffscreenType", 60),
        ("LayerOffsetX", x),
        ("LayerOffsetY", y),
        ("LayerRenderOffscrOffsetX", -x),
        ("LayerRenderOffscrOffsetY", -y),
    ] {
        if !database.schema().has_column("Layer", column) {
            return Ok(false);
        }
        let value: Value = database.connection().query_row(
            &format!("SELECT {column} FROM Layer WHERE MainId = ?1"),
            [layer.id()],
            |row| row.get(0),
        )?;
        if value != Value::Integer(expected) {
            return Ok(false);
        }
    }
    if database.schema().has_column("Layer", "SpecialRenderType") {
        let value: Value = database.connection().query_row(
            "SELECT SpecialRenderType FROM Layer WHERE MainId = ?1",
            [layer.id()],
            |row| row.get(0),
        )?;
        if !matches!(value, Value::Null | Value::Integer(0)) {
            return Ok(false);
        }
    }
    if !database.schema().has_column("Layer", "GradationFillInfo") {
        return Ok(false);
    }
    // Bound the read before SQLite copies a document-supplied blob.
    let bytes: Option<Vec<u8>> = database.connection().query_row(
        "SELECT GradationFillInfo FROM Layer WHERE MainId = ?1 AND typeof(GradationFillInfo) = 'blob' AND length(GradationFillInfo) = 300",
        [layer.id()], |row| row.get(0),
    ).optional()?;
    let dimensions: (f64, f64, f64) = database.connection().query_row(
        "SELECT CanvasWidth, CanvasHeight, CanvasResolution FROM Canvas WHERE MainId = ?1",
        [layer.canvas_id()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let dimensions_ok = if circle {
        // A pasted print screen can retain the source document's DPI.
        (circle_dpi == Some(dimensions.2)
            || matches!(
                (circle_dpi, dimensions.2),
                (Some(720.), 600.) | (Some(600.), 720.)
            ))
            && (no_mask
                || database
                    .layer_mask_raster_source(layer.id())?
                    .is_some_and(|mask| {
                        matches!(
                            (layer.masking_flags(), mask.attributes().default_fill()),
                            (0, 0) | (1, 1)
                        )
                    }))
    } else {
        dimensions == (256., 32., 72.)
    };
    Ok(dimensions_ok && bytes.as_deref().is_some_and(|b| solid_layout(b, circle)))
}

// Converted comic gradients store stop records followed by a shared
// list of interpolation points. Positions use a 32768-unit ramp.
type Stop = (f64, f64, Option<super::CurvePolyline>);
struct Ramp {
    ink: [u8; 3],
    opaque_gray: bool,
    extension: u32,
    origin: [f64; 2],
    axis: [f64; 2],
    radial_ratio: Option<f64>,
    stops: Vec<Stop>,
}

impl Ramp {
    fn read(b: &[u8]) -> Option<Self> {
        if !(300..=65536).contains(&b.len())
            || word(b, 0) as usize != b.len()
            || word(b, 4) != 2
            || !named(b, 8, "GradationData")
        {
            return None;
        }
        let len = word(b, 38) as usize;
        if len + 220 != b.len()
            || !named(b, 42 + len, "GradationSetting")
            || !named(b, 146 + len, "GradationSettingAdd0001")
            || word(b, 200 + len) != 0
        {
            return None;
        }
        let count = word(b, 50) as usize;
        if !(2..=64).contains(&count)
            || 24 + 28 * count > len
            || word(b, 42) != 24
            || word(b, 46) != 28
            || word(b, 54) != 16
        {
            return None;
        }
        let double = |i: usize| f64::from_be_bytes(b[i..i + 8].try_into().unwrap());
        // A direct foreground-to-transparent ramp retains the inactive
        // white endpoint. Its color stays fixed while the alpha fades.
        let foreground = if count == 2 {
            [(66, 94), (94, 66)].into_iter().find_map(|(paint, clear)| {
                (word(b, paint + 12) == u32::MAX
                    && matches!(word(b, paint + 16), 1 | 17)
                    && word(b, clear + 12) == 0
                    && b[clear..clear + 12] == [255; 12])
                    .then_some([b[paint], b[paint + 4], b[paint + 8]])
            })
        } else {
            None
        };
        let ink = foreground.unwrap_or_default();
        // Opaque gray ramps interpolate luminance before screening. A
        // transparent fade interpolates coverage with fixed ink instead.
        let opaque_gray = (0..count).all(|i| {
            let a = 66 + 28 * i;
            word(b, a) == word(b, a + 4)
                && word(b, a) == word(b, a + 8)
                && word(b, a + 12) == u32::MAX
        });
        let mut stops = Vec::new();
        let mut curve = 66 + 28 * count;
        let mut prev = 0;
        for i in 0..count {
            let a = 66 + i * 28;
            let pos = word(b, a + 20);
            let samples = word(b, a + 24) as usize;
            if pos < prev
                || pos > 32768
                || samples > 256
                || curve + 16 * samples > 42 + len
                || foreground.is_none() && !opaque_gray && b[a..a + 12] != [0; 12]
            {
                return None;
            }
            prev = pos;
            let mut points = Vec::new();
            for _ in 0..samples {
                let (x, y) = (double(curve), double(curve + 8));
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                points.push([x, y]);
                curve += 16;
            }
            let interpolation = match points.len() {
                0 => None,
                1 => return None,
                _ if points.windows(2).any(|p| p[0][0] > p[1][0]) => return None,
                _ => Some(super::CurvePolyline::from_points(&points)),
            };
            stops.push((
                f64::from(pos) / 32768.,
                if opaque_gray {
                    f64::from(word(b, a)) * 255. / f64::from(u32::MAX)
                } else {
                    f64::from(b[a + 12])
                },
                interpolation,
            ));
        }
        if curve != 42 + len || word(b, len + 78) > 2 || word(b, len + 82) > 2 {
            return None;
        }
        let origin = [double(len + 114), double(len + 122)];
        let axis = [double(len + 130) - origin[0], double(len + 138) - origin[1]];
        let length = axis[0].hypot(axis[1]);
        if !length.is_finite() || length < 1e-6 {
            return None;
        }
        Some(Self {
            ink,
            opaque_gray,
            extension: word(b, len + 78),
            origin,
            axis: axis.map(|v| v / (length * length)),
            radial_ratio: match word(b, len + 82) {
                0 => None,
                1 => Some(1.),
                _ => {
                    let (width, height) = (double(len + 90), double(len + 98));
                    if !width.is_finite()
                        || !height.is_finite()
                        || width <= 0.
                        || height <= 0.
                        || !(width / height).is_finite()
                    {
                        return None;
                    }
                    Some(width / height)
                }
            },
            stops,
        })
    }

    // Converted four-stop fades reserve one percent at each end.
    // In the unscreened form the middle curve begins at a pixel center
    // after the leading pad, measured along the axis before mirroring.
    fn converted_offset(&self) -> Option<[f64; 2]> {
        let [first, start, end, last] = self.stops.as_slice() else {
            return None;
        };
        if self.radial_ratio.is_some()
            || self.opaque_gray
            || first.0 != 0.
            || last.0 != 1.
            || start.0 != 328. / 32768.
            || end.0 != 32440. / 32768.
            || start.1 != 0.
            || end.1 != 255.
            || start.2.is_none()
        {
            return None;
        }
        let length = self.axis[0].hypot(self.axis[1]).recip();
        let shift = 1.5 - (length * 0.01).fract();
        Some(self.axis.map(|v| v * length * shift))
    }

    #[cfg(test)]
    fn sample(&self, x: f64, y: f64) -> u8 {
        self.level(x, y).round() as u8
    }

    fn level(&self, x: f64, y: f64) -> f64 {
        let (dx, dy) = (x - self.origin[0], y - self.origin[1]);
        let [u, v] = self.axis;
        let projection = dx * u + dy * v;
        let t = match self.radial_ratio {
            None => projection,
            Some(1.) => dx.hypot(dy) * u.hypot(v),
            // Project onto both axes before scaling the perpendicular
            // distance, so a rotated ellipse retains its aspect ratio.
            Some(ratio) => projection.hypot((dy * u - dx * v) * ratio),
        };
        // Extension and shape are independent. Mirrored ramps turn
        // around at odd intervals, including on the negative axis.
        let t = match self.extension {
            1 => t.rem_euclid(1.),
            2 => 1. - (t.rem_euclid(2.) - 1.).abs(),
            _ => t,
        };
        let i = self.stops.partition_point(|s| s.0 <= t);
        if i == 0 {
            return self.stops[0].1;
        }
        let (left, a, ref curve) = self.stops[i - 1];
        let Some(&(right, b, _)) = self.stops.get(i) else {
            return a;
        };
        let f = (t - left) / (right - left);
        let f = curve
            .as_ref()
            .map_or_else(|| super::gradient::implicit_weight(f), |c| c.apply(f));
        a + (b - a) * f.clamp(0., 1.)
    }
}

pub(super) fn gradient(
    db: &Database,
    id: i64,
    image: &mut crate::RasterImage,
    mask: Option<&super::Mask>,
    origin: (i64, i64),
    screen_dither: Option<bool>,
) -> Result<()> {
    let raw: Option<Vec<u8>> = db
        .connection()
        .query_row(
            "SELECT GradationFillInfo FROM Layer WHERE MainId=?1 AND DrawToRenderOffscreenType=60
         AND typeof(GradationFillInfo)='blob' AND length(GradationFillInfo) BETWEEN 300 AND 65536",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(mut ramp) = raw.as_deref().and_then(Ramp::read) else {
        return super::unsupported(Some(id), "unknown print gradient");
    };
    let (x, y): (i32, i32) = db.connection().query_row(
        "SELECT LayerOffsetX,LayerOffsetY FROM Layer WHERE MainId=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ramp.origin[0] += f64::from(x);
    ramp.origin[1] += f64::from(y);
    paint(&ramp, image, mask, origin, screen_dither);
    Ok(())
}

// Ordered rounding in canvas coordinates keeps the fade continuous
// even where the screen first starts depositing ink.
fn bayer_rank(x: i64, y: i64) -> f64 {
    let mut rank = 0;
    for bit in 0..4 {
        rank = rank * 4 + (((x ^ y) >> bit) & 1) * 2 + ((y >> bit) & 1);
    }
    rank as f64
}

fn bayer_offset(x: i64, y: i64) -> f64 {
    (bayer_rank(x, y) + 0.5) / 256.
}

fn paint(
    ramp: &Ramp,
    image: &mut crate::RasterImage,
    mask: Option<&super::Mask>,
    origin: (i64, i64),
    screen_dither: Option<bool>,
) {
    let converted = if screen_dither.is_none() {
        ramp.converted_offset()
    } else {
        None
    };
    let w = image.width() as usize;
    for (i, mut p) in image.rgba8_pixels_mut().unwrap().enumerate() {
        let (x, y) = (origin.0 + (i % w) as i64, origin.1 + (i / w) as i64);
        if mask.is_none_or(|m| m.value(x, y) != 0) {
            // Blank render buffers start with transparent white. The ramp
            // specifies the ink, so replacing only alpha would erase it
            // during luminance-to-density conversion.
            let v = if let Some([dx, dy]) = converted {
                // The converted ramp uses the lower edge of the Bayer
                // bin on a 256-step scale, with a one-unit bias.
                let level = ramp.level(x as f64 - dx, y as f64 - dy);
                (level * (256. / 255.) - 1. + bayer_rank(x, y) / 256.) as u8
            } else {
                let offset = if screen_dither == Some(true) {
                    bayer_offset(x, y)
                } else {
                    0.5
                };
                (ramp.level(x as f64, y as f64) + offset) as u8
            };
            [p.r, p.g, p.b, p.a] = if ramp.opaque_gray {
                [v, v, v, 255]
            } else {
                [ramp.ink[0], ramp.ink[1], ramp.ink[2], v]
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_fade_distributes_fractional_ink_across_canvas_coordinates() {
        let mut levels = Vec::new();
        for y in -8..8 {
            for x in -8..8 {
                let q = bayer_offset(x, y);
                assert_eq!(q, bayer_offset(x + 16, y - 16));
                levels.push((q * 256.) as u8);
            }
        }
        levels.sort_unstable();
        assert_eq!(levels, (0..=255).collect::<Vec<u8>>());
        assert!(bayer_offset(0, 1) > bayer_offset(1, 0));
        assert!(bayer_offset(1, 0) > bayer_offset(1, 1));
        assert!(bayer_offset(1, 1) > bayer_offset(0, 0));
    }
    fn two_stop_data() -> [u8; 300] {
        let mut b = [0u8; 300];
        for (pos, v) in [
            (0, 300u32),
            (4, 2),
            (38, 80),
            (42, 24),
            (46, 28),
            (50, 2),
            (54, 16),
            (66, 0x80808080),
            (70, 0xeeeeeeee),
            (74, 0xc0c0c0c0),
            (78, u32::MAX),
            (82, 1),
            (94, u32::MAX),
            (98, u32::MAX),
            (102, u32::MAX),
            (114, 32768),
        ] {
            b[pos..pos + 4].copy_from_slice(&v.to_be_bytes());
        }
        for (pos, name) in [
            (8, "GradationData"),
            (122, "GradationSetting"),
            (226, "GradationSettingAdd0001"),
        ] {
            b[pos..pos + 4].copy_from_slice(&(name.len() as u32).to_be_bytes());
            for (i, c) in name.bytes().enumerate() {
                b[pos + 5 + 2 * i] = c;
            }
        }
        b[210..218].copy_from_slice(&8f64.to_be_bytes());
        b
    }

    #[test]
    fn foreground_selector_keeps_ink_with_the_control_flag() {
        let mut b = two_stop_data();
        b[82..86].copy_from_slice(&17u32.to_be_bytes());
        let ramp = Ramp::read(&b).unwrap();
        assert_eq!(ramp.ink, [128, 238, 192]);
        assert_eq!(ramp.sample(4., 0.), 128);
    }
    #[test]
    fn unmasked_gradient_uses_layer_translation_once() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE Layer(MainId,DrawToRenderOffscreenType,GradationFillInfo,LayerOffsetX,LayerOffsetY)").unwrap();
        c.execute(
            "INSERT INTO Layer VALUES(2,60,?1,-12,8)",
            [two_stop_data().as_slice()],
        )
        .unwrap();
        let db = Database::from_connection(c).unwrap();
        let mut image =
            crate::RasterImage::from_pixels(3, 1, crate::PixelFormat::Rgba8, [0; 12]).unwrap();
        gradient(&db, 2, &mut image, None, (-10, 8), None).unwrap();
        assert_eq!(&image.pixels()[..4], &[128, 238, 192, 210]);
        assert_eq!(&image.pixels()[8..], &[128, 238, 192, 128]);
    }

    #[test]
    fn opaque_gray_uses_luminance_instead_of_alpha() {
        let mut b = two_stop_data();
        b[66..78].copy_from_slice(&[0x65, 0x80].repeat(6));
        b[106..110].fill(255);
        let ramp = Ramp::read(&b).unwrap();
        assert!(ramp.opaque_gray);
        assert_eq!(ramp.sample(4., 0.), 178);
    }

    #[test]
    fn reversed_fade_uses_the_last_stop_ink() {
        let mut b = two_stop_data();
        let (head, tail) = b.split_at_mut(94);
        head[66..86].swap_with_slice(&mut tail[..20]);
        let ramp = Ramp::read(&b).unwrap();
        assert_eq!(ramp.ink, [128, 238, 192]);
        assert_eq!(ramp.sample(0., 0.), 0);
        assert_eq!(ramp.sample(8., 0.), 255);
    }

    #[test]
    fn specified_density_ignores_dormant_gradient_color() {
        let mut b = two_stop_data();
        for (pos, v) in [
            (62, 3u32),
            (106, u32::MAX),
            (110, 2),
            (166, 1),
            (276, 20),
            (280, 1),
        ] {
            b[pos..pos + 4].copy_from_slice(&v.to_be_bytes());
        }
        for (pos, v) in [(170, 100f64), (178, 100.), (210, 0.), (218, 8.)] {
            b[pos..pos + 8].copy_from_slice(&v.to_be_bytes());
        }
        assert!(solid_layout(&b, true));
        b[299] = 1;
        assert!(solid_layout(&b, true));
        b[299] = 2;
        assert!(!solid_layout(&b, true));
    }

    #[test]
    fn two_stop_fade_retains_the_paint_color_until_screening() {
        let mut b = two_stop_data();
        let ramp = Ramp::read(&b).unwrap();
        assert_eq!(ramp.ink, [128, 238, 192]);
        assert_eq!(ramp.sample(2., 0.), 210);
        assert_eq!(ramp.sample(4., 0.), 128);
        assert_eq!(ramp.sample(6., 0.), 45);
        b[162..166].copy_from_slice(&2_u32.to_be_bytes());
        b[170..178].copy_from_slice(&16_f64.to_be_bytes());
        assert!(Ramp::read(&b).is_none());
        b[178..186].copy_from_slice(&8_f64.to_be_bytes());
        let ellipse = Ramp::read(&b).unwrap();
        assert_eq!(ellipse.sample(4., 0.), ellipse.sample(0., 2.));
        assert_eq!(ellipse.sample(0., 4.), 0);
        b[106] = 255;
        assert!(Ramp::read(&b).is_none());
        assert!(Ramp::read(&b[..299]).is_none());
    }

    #[test]
    fn converted_linear_fade_uses_axis_padding_only_without_a_screen() {
        let curve = |a, b| {
            Some(super::super::CurvePolyline::from_points(&[
                [0., a],
                [1., b],
            ]))
        };
        let mut ramp = Ramp {
            ink: [0; 3],
            opaque_gray: false,
            origin: [0., 0.],
            axis: [0., -1. / 150.],
            radial_ratio: None,
            extension: 0,
            stops: vec![
                (0., 255., curve(0., 0.)),
                (328. / 32768., 0., curve(1., 0.)),
                (32440. / 32768., 255., curve(1., 1.)),
                (1., 0., None),
            ],
        };
        let mut image =
            crate::RasterImage::from_pixels(1, 1, crate::PixelFormat::Rgba8, [0; 4]).unwrap();
        // The 1.5 pixel pad moves the center sample one pixel up.
        paint(&ramp, &mut image, None, (0, -76), None);
        assert_eq!(image.pixels()[3], 127);
        paint(&ramp, &mut image, None, (0, -75), Some(false));
        assert_eq!(image.pixels()[3], 128);
        ramp.extension = 2;
        paint(&ramp, &mut image, None, (0, 74), None);
        assert_eq!(image.pixels()[3], 127);
        // Adjacent canvas columns receive different thresholds even
        // when a one-pixel crop starts at a nonzero origin.
        let half = 0.5 - 1. / 1024.;
        ramp.stops[1].2 = curve(half, half);
        paint(&ramp, &mut image, None, (0, -80), None);
        assert_eq!(image.pixels()[3], 126);
        paint(&ramp, &mut image, None, (1, -80), None);
        assert_eq!(image.pixels()[3], 127);
        ramp.radial_ratio = Some(1.);
        assert!(ramp.converted_offset().is_none());
        ramp.radial_ratio = None;
        ramp.stops[1].0 = 0.1;
        assert!(ramp.converted_offset().is_none());
    }

    #[test]
    fn intermediate_opacity_controls_bend_the_ramp() {
        let curve = super::super::CurvePolyline::from_points(&[[0., 0.], [0.5, 1.], [1., 0.]]);
        let ramp = Ramp {
            ink: [0; 3],
            opaque_gray: false,
            origin: [0., 0.],
            axis: [0.25, 0.],
            radial_ratio: None,
            extension: 0,
            stops: vec![(0., 0., Some(curve)), (1., 255., None)],
        };
        assert_eq!([1., 2., 3.].map(|x| ramp.sample(x, 0.)), [96, 128, 96]);
    }

    #[test]
    fn ramp_uses_projection_or_radius_and_wraps_negative_positions() {
        let mut ramp = Ramp {
            ink: [0; 3],
            opaque_gray: false,
            origin: [10., 20.],
            axis: [0.25, 0.],
            radial_ratio: None,
            extension: 0,
            stops: vec![
                (
                    0.,
                    0.,
                    Some(super::super::CurvePolyline::from_points(&[
                        [0., 0.],
                        [1., 1.],
                    ])),
                ),
                (1., 255., None),
            ],
        };
        let mut image = crate::RasterImage::from_pixels(
            2,
            1,
            crate::PixelFormat::Rgba8,
            vec![255, 255, 255, 0, 255, 255, 255, 0],
        )
        .unwrap();
        let mask = super::super::Mask {
            image: crate::RasterImage::from_pixels(2, 1, crate::PixelFormat::Gray8, vec![0, 128])
                .unwrap(),
            outside: 0,
            offset: (11, 25),
            charged: 2,
            sparse_line_tiles: None,
        };
        paint(&ramp, &mut image, Some(&mask), (11, 25), Some(false));
        // Mask coverage is applied after screening. A partially covered
        // pixel must enter the screen as black at the full ramp alpha.
        assert_eq!(image.pixels(), [255, 255, 255, 0, 0, 0, 0, 128]);
        assert_eq!(ramp.sample(12., 25.), 128);
        assert_eq!(ramp.sample(8., 20.), 0);
        ramp.extension = 1;
        assert_eq!(ramp.sample(9., 20.), 191);
        assert_eq!(ramp.sample(14., 20.), 0);
        ramp.extension = 2;
        assert_eq!(ramp.sample(9., 20.), 64);
        assert_eq!(ramp.sample(15., 20.), 191);
        ramp.extension = 1;
        ramp.radial_ratio = Some(1.);
        assert_eq!(ramp.sample(10., 18.), 128);
        assert_eq!(ramp.sample(13., 24.), 64);
        ramp.radial_ratio = Some(2.);
        ramp.axis = [0., 0.25];
        assert_eq!(ramp.sample(11., 20.), 128);
        assert_eq!(ramp.sample(10., 21.), 64);
    }
}
