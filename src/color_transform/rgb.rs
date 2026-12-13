//! Explicit matrix/TRC RGB conversion; never applied implicitly to a saved cache.
use super::{
    ParseResult, check_limit, fixed_at, has_tag, header, inverse_byte_thresholds, inverse_matrix,
    quantize_inverse, tag, u16_at, u32_at, unsupported,
};
use crate::{
    ColorTransformMode, ColorTransformOptions, Error, Limits, PixelFormat, ProofRenderingIntent,
    RasterImage, Result,
};

#[derive(Clone, Copy)]
enum Curve<'a> {
    Identity,
    Gamma(f32),
    Samples(&'a [u8]),
    Parametric { kind: u16, p: [f32; 7] },
}

#[cfg(test)]
mod tests {
    use super::*;

    // A structurally valid RGB/XYZ identity matrix and identity tone curves.
    // Synthetic bytes are intentional: these tests isolate API contracts,
    // while real profiles are compared against a separately compiled CMM.
    fn profile() -> Vec<u8> {
        let signatures = [
            b"rXYZ", b"gXYZ", b"bXYZ", b"wtpt", b"rTRC", b"gTRC", b"bTRC",
        ];
        let mut b = vec![0u8; 132 + signatures.len() * 12];
        b[8] = 4;
        b[12..16].copy_from_slice(b"mntr");
        b[16..20].copy_from_slice(b"RGB ");
        b[20..24].copy_from_slice(b"XYZ ");
        b[36..40].copy_from_slice(b"acsp");
        b[68..80].copy_from_slice(&[0, 0, 246, 214, 0, 1, 0, 0, 0, 0, 211, 45]);
        b[128..132].copy_from_slice(&(signatures.len() as u32).to_be_bytes());
        for (i, sig) in signatures.into_iter().enumerate() {
            let mut payload = if i < 4 { vec![0u8; 20] } else { vec![0u8; 12] };
            payload[..4].copy_from_slice(if i < 4 { b"XYZ " } else { b"curv" });
            if i < 3 {
                payload[8 + 4 * i..12 + 4 * i].copy_from_slice(&65536i32.to_be_bytes());
            }
            if i == 3 {
                payload[8..20].copy_from_slice(&[0, 0, 246, 214, 0, 1, 0, 0, 0, 0, 211, 45]);
            }
            let at = 132 + 12 * i;
            let offset = b.len() as u32;
            b[at..at + 4].copy_from_slice(sig);
            b[at + 4..at + 8].copy_from_slice(&offset.to_be_bytes());
            b[at + 8..at + 12].copy_from_slice(&(payload.len() as u32).to_be_bytes());
            b.extend_from_slice(&payload);
        }
        let len = b.len() as u32;
        b[..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    #[test]
    fn straight_alpha_including_hidden_rgb_is_preserved_without_flattening() {
        let p = profile();
        let t = RgbToRgbTransform::new(&p, &p, Limits::default(), ColorTransformOptions::default())
            .unwrap();
        let input = (0..=255u8)
            .flat_map(|a| [240, 1, 89, a])
            .collect::<Vec<_>>();
        assert_eq!(t.convert_rgba8(&input, 256, 1).unwrap().pixels(), input);
        assert_eq!(
            t.convert_rgb8(&[13, 247, 6], 1, 1).unwrap().pixels(),
            [13, 247, 6, 255]
        );
    }

    #[test]
    fn same_gamma_profile_preserves_the_entire_byte_ramp() {
        // A same-profile transform is mathematically identity, including the
        // near-black values a uniform linear-light inverse LUT undersamples.
        for gamma in [0.1f32, 1.0, 144_179.0 / 65_536.0, 10.0] {
            let mut p = profile();
            for i in 4..7 {
                let at = 132 + 12 * i;
                let offset = p.len() as u32;
                p[at + 4..at + 8].copy_from_slice(&offset.to_be_bytes());
                p[at + 8..at + 12].copy_from_slice(&16u32.to_be_bytes());
                p.extend_from_slice(b"para\0\0\0\0\0\0\0\0");
                p.extend_from_slice(&((gamma * 65_536.0).round() as i32).to_be_bytes());
            }
            let length = p.len() as u32;
            p[..4].copy_from_slice(&length.to_be_bytes());
            let transform =
                RgbToRgbTransform::new(&p, &p, Limits::default(), ColorTransformOptions::default())
                    .unwrap();
            for byte in 0..=255u8 {
                assert_eq!(
                    transform.convert_pixel([byte; 3]),
                    [byte; 3],
                    "gamma {gamma}"
                );
            }
        }
    }

    #[test]
    fn byte_thresholds_match_direct_inverse_at_discontinuities_and_boundaries() {
        let samples = [0u16, 0, 32_768, 32_768, 65_535]
            .into_iter()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>();
        let curves = [
            Curve::Identity,
            Curve::Gamma(0.1),
            Curve::Gamma(2.2),
            Curve::Gamma(10.0),
            Curve::Samples(&samples),
            Curve::Parametric {
                kind: 1,
                p: [2.2, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            },
            Curve::Parametric {
                kind: 2,
                p: [2.2, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            },
            Curve::Parametric {
                kind: 3,
                p: [
                    2.4,
                    1.0 / 1.055,
                    0.055 / 1.055,
                    1.0 / 12.92,
                    0.04045,
                    0.0,
                    0.0,
                ],
            },
            // Retain both upward and downward stored junction discontinuities.
            Curve::Parametric {
                kind: 4,
                p: [1.8, 1.0, 0.0, 1.0 / 16.0, 0.03125, 0.00003, 0.0],
            },
            Curve::Parametric {
                kind: 4,
                p: [1.8, 1.0, 0.0, 1.0 / 16.0, 0.03125, -0.00003, 0.0],
            },
        ];
        for curve in curves {
            let thresholds = inverse_byte_thresholds(|value| curve.inverse(value));
            let direct = |value| (curve.inverse(value) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            for &threshold in &thresholds {
                let bits = threshold.to_bits();
                for adjacent in [bits.saturating_sub(1), bits, bits + 1] {
                    let value = f32::from_bits(adjacent).clamp(0.0, 1.0);
                    assert_eq!(quantize_inverse(value, &thresholds), direct(value));
                }
            }
            for i in 0..=8192 {
                let value = i as f32 / 8192.0;
                assert_eq!(quantize_inverse(value, &thresholds), direct(value));
            }
        }
    }

    #[test]
    fn compiled_and_live_output_budget_and_rgb_expansion_are_checked() {
        let p = profile();
        let compiled = std::mem::size_of::<RgbToRgbTransform>() as u64;
        let options = ColorTransformOptions {
            max_working_bytes: compiled - 1,
            ..Default::default()
        };
        // An insufficient table budget fails even before malformed profiles
        // can be parsed or a compiled transform can be created.
        assert!(matches!(
            RgbToRgbTransform::new(&[], &[], Limits::default(), options),
            Err(Error::LimitExceeded {
                resource: "color transform working bytes",
                ..
            })
        ));
        let t = RgbToRgbTransform::new(
            &p,
            &p,
            Limits::default(),
            ColorTransformOptions {
                max_working_bytes: compiled + 3,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            matches!(t.convert_rgb8(&[1,2,3],1,1),Err(Error::LimitExceeded { resource:"color transform working bytes",value,.. })if value==compiled+4)
        );
        let t = RgbToRgbTransform::new(
            &p,
            &p,
            Limits::default(),
            ColorTransformOptions {
                max_working_bytes: compiled + 4,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            t.convert_rgb8(&[1, 2, 3], 1, 1).unwrap().pixels(),
            [1, 2, 3, 255]
        );
        let t = RgbToRgbTransform::new(
            &p,
            &p,
            Limits::default().with_max_raster_bytes(3),
            ColorTransformOptions::default(),
        )
        .unwrap();
        assert!(matches!(
            t.convert_rgb8(&[1, 2, 3], 1, 1),
            Err(Error::LimitExceeded {
                resource: "color transform raster bytes",
                value: 4,
                limit: 3
            })
        ));
    }

    #[test]
    fn malformed_curves_and_alternate_pipeline_have_no_identity_fallback() {
        let mut p = profile();
        p[132..136].copy_from_slice(b"A2B0");
        assert!(
            RgbToRgbTransform::new(
                &p,
                &profile(),
                Limits::default(),
                ColorTransformOptions::default()
            )
            .is_err()
        );
        let mut p = profile();
        p[136..140].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(
            RgbToRgbTransform::new(
                &p,
                &profile(),
                Limits::default(),
                ColorTransformOptions::default()
            )
            .is_err()
        );
        let mut descending = b"curv\0\0\0\0\0\0\0\x02".to_vec();
        descending.extend_from_slice(&[255, 255, 0, 0]);
        assert!(Curve::parse(&descending).is_err());
        let p = profile();
        assert!(
            RgbToRgbTransform::new(
                &p,
                &p,
                Limits::default(),
                ColorTransformOptions {
                    mode: ColorTransformMode::CspImport,
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}
impl<'a> Curve<'a> {
    fn parse(bytes: &'a [u8]) -> ParseResult<Self> {
        if bytes.len() < 12 || bytes[4..8] != [0; 4] {
            return Err("invalid RGB tone curve header");
        }
        let curve = match &bytes[..4] {
            b"curv" => {
                let count = u32_at(bytes, 8)? as usize;
                if count > 65536 || bytes.len() != 12 + 2 * count {
                    return Err("RGB sampled curve length exceeds bounds");
                }
                match count {
                    0 => Self::Identity,
                    1 => Self::Gamma(f32::from(u16_at(bytes, 12)?) / 256.0),
                    _ => {
                        if bytes[12..]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|v| u16::from_be_bytes([v[0], v[1]]))
                            .try_fold(0, |previous, value| (value >= previous).then_some(value))
                            .is_none()
                        {
                            return Err("RGB sampled curve is not monotone");
                        }
                        Self::Samples(&bytes[12..])
                    }
                }
            }
            b"para" => {
                let kind = u16_at(bytes, 8)?;
                let count = match kind {
                    0 => 1,
                    1 => 3,
                    2 => 4,
                    3 => 5,
                    4 => 7,
                    _ => return Err("unsupported RGB parametric curve type"),
                };
                if u16_at(bytes, 10)? != 0 || bytes.len() != 12 + 4 * count {
                    return Err("invalid RGB parametric curve length");
                }
                let mut p = [0.0; 7];
                for (i, value) in p[..count].iter_mut().enumerate() {
                    *value = fixed_at(bytes, 12 + 4 * i)?;
                }
                if kind == 0 {
                    Self::Gamma(p[0])
                } else {
                    if p[1] <= 0.0 || (kind >= 3 && (!(0.0..=1.0).contains(&p[4]) || p[3] < 0.0)) {
                        return Err("RGB parametric curve has invalid slope or breakpoint");
                    }
                    if kind >= 3 {
                        let high_base = f64::from(p[1]) * f64::from(p[4]) + f64::from(p[2]);
                        // Preserve the encoded branches, including their junction.
                        // The ICC reference inverse uses a bounded bisection;
                        // it does not replace a stored junction by a continuous fit.
                        let low = f64::from(p[3]) * f64::from(p[4])
                            + if kind == 4 { f64::from(p[6]) } else { 0.0 };
                        let high = high_base.max(0.0).powf(f64::from(p[0]))
                            + if kind == 4 { f64::from(p[5]) } else { 0.0 };
                        if high_base < 0.0
                            || !(-0.0001..=1.0001).contains(&low)
                            || !(-0.0001..=1.0001).contains(&high)
                        {
                            return Err("RGB parametric curve branch is outside normalized bounds");
                        }
                    }
                    Self::Parametric { kind, p }
                }
            }
            _ => return Err("unsupported RGB tone curve type"),
        };
        let gamma = match curve {
            Self::Gamma(g) => Some(g),
            Self::Parametric { p, .. } => Some(p[0]),
            _ => None,
        };
        if gamma.is_some_and(|g| !(0.1..=10.0).contains(&g)) {
            return Err("RGB gamma is outside supported bounds");
        }
        let first = curve.apply(0.0);
        let last = curve.apply(1.0);
        if first.abs() > 0.0001 || (last - 1.0).abs() > 0.0001 {
            return Err("RGB tone curve must span normalized black and white");
        }
        Ok(curve)
    }
    fn apply(self, x: f32) -> f32 {
        match self {
            Self::Identity => x,
            Self::Gamma(g) => f64::from(x).powf(f64::from(g)) as f32,
            Self::Samples(b) => {
                let at = x * (b.len() / 2 - 1) as f32;
                let i = at as usize;
                let a = f32::from(u16::from_be_bytes([b[2 * i], b[2 * i + 1]])) / 65535.0;
                if 2 * i + 2 == b.len() {
                    return a;
                }
                let next = f32::from(u16::from_be_bytes([b[2 * i + 2], b[2 * i + 3]])) / 65535.0;
                a + (next - a) * (at - i as f32)
            }
            Self::Parametric { kind, p } => {
                let threshold = if kind < 3 {
                    -f64::from(p[2]) / f64::from(p[1])
                } else {
                    f64::from(p[4])
                };
                if f64::from(x) >= threshold {
                    let base = f64::from(p[1]) * f64::from(x) + f64::from(p[2]);
                    let value = base.max(0.0).powf(f64::from(p[0])) as f32;
                    value
                        + match kind {
                            2 => p[3],
                            4 => p[5],
                            _ => 0.0,
                        }
                } else {
                    match kind {
                        1 => 0.0,
                        2 => p[3],
                        3 => p[3] * x,
                        _ => p[3] * x + p[6],
                    }
                }
            }
        }
    }
    fn inverse(self, value: f32) -> f32 {
        let (mut low, mut high, mut lv, mut hv) = (0.0f32, 1.0f32, 0.0f32, 1.0f32);
        loop {
            if value <= lv {
                return low;
            }
            if value >= hv {
                return high;
            }
            if high - low <= 0.00001 {
                return if value - lv < hv - value { low } else { high };
            }
            let mid = (low + high) / 2.0;
            let mv = self.apply(mid);
            if value <= mv {
                high = mid;
                hv = mv;
            } else {
                low = mid;
                lv = mv;
            }
        }
    }
}

fn xyz(bytes: &[u8]) -> ParseResult<[f32; 3]> {
    if bytes.len() != 20 || &bytes[..4] != b"XYZ " || bytes[4..8] != [0; 4] {
        return Err("RGB profile requires an XYZ triple");
    }
    Ok([
        fixed_at(bytes, 8)?,
        fixed_at(bytes, 12)?,
        fixed_at(bytes, 16)?,
    ])
}
fn matrix(profile: &[u8]) -> ParseResult<[[f32; 3]; 3]> {
    header(profile, b"RGB ", b"XYZ ")?;
    if &profile[12..16] != b"mntr" && &profile[12..16] != b"scnr" {
        return Err("unsupported RGB profile device class");
    }
    // A full CMM gives these pipelines precedence over matrix/TRC data.
    for sig in [
        b"A2B0", b"A2B1", b"A2B2", b"B2A0", b"B2A1", b"B2A2", b"D2B0", b"D2B1", b"D2B2", b"D2B3",
        b"B2D0", b"B2D1", b"B2D2", b"B2D3", b"dPcc",
    ] {
        if has_tag(profile, sig)? {
            return Err("RGB LUT or custom connection pipeline is unsupported");
        }
    }
    let mut result = [[0.0; 3]; 3];
    for (c, sig) in [b"rXYZ", b"gXYZ", b"bXYZ"].into_iter().enumerate() {
        let values = xyz(tag(profile, sig)?)?;
        for row in 0..3 {
            result[row][c] = values[row];
        }
    }
    inverse_matrix(result)?;
    Ok(result)
}

/// An explicit RGB8/RGBA8 transform using caller-supplied matrix/TRC ICC bytes.
///
/// Supports v2/v4 RGB/XYZ display and input profiles with normalized monotone sampled
/// curves, gamma or bounded parametric curves (types 0–4). LUT pipelines are rejected.
/// Perceptual and saturation selectors use the matrix colorimetric mapping;
/// these profiles contain no separate perceptual or saturation gamut tables.
/// Absolute colorimetric additionally uses the stored media-white ratio.
/// Parametric junctions retain their encoded branches; RGB8 thresholds use a
/// deterministic bounded inverse without smoothing or fitting the junction.
/// No black-point compensation or host profile lookup is performed.
///
/// This ICC processing is distinct from CSP import qualification. `CspImport`
/// is rejected until that policy is independently measured. Saved RGB caches
/// are already in their stored space and are never transformed automatically.
#[derive(Debug)]
pub struct RgbToRgbTransform {
    limits: Limits,
    max_working_bytes: u64,
    source: [[f32; 3]; 3],
    destination_inverse: [[f32; 3]; 3],
    white_scale: [f32; 3],
    input: [[f32; 256]; 3],
    output: [[f32; 255]; 3],
}
impl RgbToRgbTransform {
    /// Validates both ICC payloads and charges compiled storage before building
    /// tables. Borrowed profiles and input bytes are excluded from working
    /// storage; compiled tables and the live RGBA output are included.
    pub fn new(
        source: &[u8],
        destination: &[u8],
        limits: Limits,
        options: ColorTransformOptions,
    ) -> Result<Self> {
        let profile_bytes = (source.len() as u64)
            .checked_add(destination.len() as u64)
            .ok_or(Error::OffsetOverflow)?;
        check_limit(
            "color transform profile bytes",
            profile_bytes,
            limits.max_color_settings_bytes(),
        )?;
        if options.mode != ColorTransformMode::Icc {
            return Err(unsupported("CSP RGB import processing is not calibrated"));
        }
        check_limit(
            "color transform working bytes",
            std::mem::size_of::<Self>() as u64,
            options.max_working_bytes,
        )?;
        Self::compile(source, destination, limits, options).map_err(unsupported)
    }
    fn compile(
        source: &[u8],
        destination: &[u8],
        limits: Limits,
        options: ColorTransformOptions,
    ) -> ParseResult<Self> {
        let source_matrix = matrix(source)?;
        let destination_inverse = inverse_matrix(matrix(destination)?)?;
        let source_white = xyz(tag(source, b"wtpt")?)?;
        let destination_white = xyz(tag(destination, b"wtpt")?)?;
        if source_white
            .iter()
            .chain(&destination_white)
            .any(|v| *v <= 0.0)
        {
            return Err("RGB media white must be positive");
        }
        let white_scale = std::array::from_fn(|c| {
            if options.intent == ProofRenderingIntent::AbsoluteColorimetric {
                source_white[c] / destination_white[c]
            } else {
                1.0
            }
        });
        let mut input = [[0.0; 256]; 3];
        let mut output = [[0.0; 255]; 3];
        for (c, sig) in [b"rTRC", b"gTRC", b"bTRC"].into_iter().enumerate() {
            let decode = Curve::parse(tag(source, sig)?)?;
            let encode = Curve::parse(tag(destination, sig)?)?;
            for (i, value) in input[c].iter_mut().enumerate() {
                *value = decode.apply(i as f32 / 255.0);
            }
            output[c] = inverse_byte_thresholds(|value| encode.inverse(value));
        }
        Ok(Self {
            limits,
            max_working_bytes: options.max_working_bytes,
            source: source_matrix,
            destination_inverse,
            white_scale,
            input,
            output,
        })
    }
    /// Compiled storage charged to the working-byte budget.
    #[must_use]
    pub const fn working_bytes(&self) -> u64 {
        std::mem::size_of::<Self>() as u64
    }
    /// Converts straight RGB8 values, including RGB hidden by a caller's alpha.
    #[must_use]
    pub fn convert_pixel(&self, rgb: [u8; 3]) -> [u8; 3] {
        let linear = std::array::from_fn::<_, 3, _>(|c| self.input[c][usize::from(rgb[c])]);
        let xyz = std::array::from_fn::<_, 3, _>(|c| {
            let v = (f64::from(self.source[c][0]) * f64::from(linear[0])
                + f64::from(self.source[c][1]) * f64::from(linear[1])
                + f64::from(self.source[c][2]) * f64::from(linear[2])) as f32;
            v * self.white_scale[c]
        });
        std::array::from_fn(|c| {
            let v = (f64::from(self.destination_inverse[c][0]) * f64::from(xyz[0])
                + f64::from(self.destination_inverse[c][1]) * f64::from(xyz[1])
                + f64::from(self.destination_inverse[c][2]) * f64::from(xyz[2]))
                as f32;
            quantize_inverse(v, &self.output[c])
        })
    }
    /// Converts packed RGB8 into opaque RGBA8; validates input and output byte
    /// bounds separately and charges output before allocating it.
    pub fn convert_rgb8(&self, rgb: &[u8], width: u32, height: u32) -> Result<RasterImage> {
        self.convert::<3>(rgb, width, height)
    }
    /// Converts packed straight RGBA8, preserving every alpha byte exactly.
    /// RGB is converted even at alpha zero; no flattening or premultiplication.
    pub fn convert_rgba8(&self, rgba: &[u8], width: u32, height: u32) -> Result<RasterImage> {
        self.convert::<4>(rgba, width, height)
    }
    fn convert<const CHANNELS: usize>(
        &self,
        input: &[u8],
        width: u32,
        height: u32,
    ) -> Result<RasterImage> {
        if width == 0 || height == 0 {
            return Err(unsupported("RGB dimensions must be non-zero"));
        }
        check_limit(
            "color transform canvas dimension",
            u64::from(width.max(height)),
            u64::from(self.limits.max_canvas_dimension()),
        )?;
        let count = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or(Error::OffsetOverflow)?;
        let input_bytes = count
            .checked_mul(CHANNELS as u64)
            .ok_or(Error::OffsetOverflow)?;
        let output_bytes = count.checked_mul(4).ok_or(Error::OffsetOverflow)?;
        if input.len() as u64 != input_bytes {
            return Err(unsupported("RGB byte length does not match dimensions"));
        }
        check_limit(
            "color transform raster bytes",
            input_bytes,
            self.limits.max_raster_bytes(),
        )?;
        check_limit(
            "color transform raster bytes",
            output_bytes,
            self.limits.max_raster_bytes(),
        )?;
        check_limit(
            "color transform working bytes",
            self.working_bytes()
                .checked_add(output_bytes)
                .ok_or(Error::OffsetOverflow)?,
            self.max_working_bytes,
        )?;
        let capacity = usize::try_from(output_bytes).map_err(|_| Error::OffsetOverflow)?;
        let mut pixels = Vec::with_capacity(capacity);
        for pixel in input.as_chunks::<CHANNELS>().0 {
            let rgb = self.convert_pixel([pixel[0], pixel[1], pixel[2]]);
            pixels.extend_from_slice(&[
                rgb[0],
                rgb[1],
                rgb[2],
                if CHANNELS == 4 { pixel[3] } else { 255 },
            ]);
        }
        RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)
    }
}
