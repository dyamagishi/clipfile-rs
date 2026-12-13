//! Explicit ICC conversion, separate from cached canvas reconstruction.
use crate::{Error, Limits, PixelFormat, ProofRenderingIntent, RasterImage, Result};

mod rgb;
pub use rgb::RgbToRgbTransform;

type ParseResult<T> = std::result::Result<T, &'static str>;

/// Selects normative ICC processing or the measured CSP import behavior.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ColorTransformMode {
    /// One legacy-Lab normalization, as in the ICC reference CMM.
    #[default]
    Icc,
    /// Reproduce the measured CSP CMYK import, including its additional
    /// legacy-Lab normalization for `mft2` tags. This is a CSP compatibility
    /// policy, not a claim that this extra normalization is an ICC rule.
    CspImport,
}

/// Intent and aggregate working-storage bound for explicit ICC conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColorTransformOptions {
    /// Explicit conversion policy; ICC processing is the default.
    pub mode: ColorTransformMode,
    /// ICC intent selector. Non-perceptual CMYK Native qualification is in progress.
    pub intent: ProofRenderingIntent,
    /// Compiled tables plus live output bytes; excludes borrowed input buffers.
    pub max_working_bytes: u64,
}

impl Default for ColorTransformOptions {
    fn default() -> Self {
        Self {
            mode: ColorTransformMode::Icc,
            intent: ProofRenderingIntent::Perceptual,
            max_working_bytes: Limits::default().max_raster_bytes(),
        }
    }
}

fn unsupported(reason: &'static str) -> Error {
    Error::UnsupportedColorTransform {
        reason: reason.to_owned(),
    }
}
fn check_limit(resource: &'static str, value: u64, limit: u64) -> Result<()> {
    if value > limit {
        Err(Error::LimitExceeded {
            resource,
            value,
            limit,
        })
    } else {
        Ok(())
    }
}
#[derive(Clone, Copy)]
struct LutLayout {
    grid: usize,
    input_entries: usize,
    output_entries: usize,
    header: usize,
    bytes_per_sample: usize,
}
impl LutLayout {
    fn clut_entries(self) -> usize {
        self.grid.pow(4) * 3
    }
    fn working_bytes(self) -> u64 {
        std::mem::size_of::<CmykToRgbTransform>() as u64
            + ((4 * self.input_entries + self.clut_entries() + 3 * self.output_entries) * 4) as u64
    }
}
fn lut_layout(lut: &[u8]) -> ParseResult<LutLayout> {
    if lut.len() < 48
        || lut[4..8] != [0; 4]
        || lut[8] != 4
        || lut[9] != 3
        || !(2..=33).contains(&lut[10])
        || lut[11] != 0
    {
        return Err("CMYK conversion requires a four-to-three Lab LUT");
    }
    let shape = match &lut[..4] {
        b"mft1" => LutLayout {
            grid: usize::from(lut[10]),
            input_entries: 256,
            output_entries: 256,
            header: 48,
            bytes_per_sample: 1,
        },
        b"mft2" if lut.len() >= 52 => {
            let input_entries = usize::from(u16_at(lut, 48)?);
            let output_entries = usize::from(u16_at(lut, 50)?);
            if !(2..=4096).contains(&input_entries) || !(2..=4096).contains(&output_entries) {
                return Err("ICC LUT curve count is outside calibrated bounds");
            }
            LutLayout {
                grid: usize::from(lut[10]),
                input_entries,
                output_entries,
                header: 52,
                bytes_per_sample: 2,
            }
        }
        _ => return Err("ICC CMYK LUT type is not calibrated"),
    };
    let expected = shape.header
        + shape.bytes_per_sample
            * (4 * shape.input_entries + shape.clut_entries() + 3 * shape.output_entries);
    if lut.len() != expected {
        return Err("ICC LUT length mismatch");
    }
    Ok(shape)
}
// All spans and sample widths have been validated by lut_layout.
fn decode_table(lut: &[u8], at: usize, count: usize, bytes: usize) -> Vec<f32> {
    lut[at..at + count * bytes]
        .chunks_exact(bytes)
        .map(|p| {
            if bytes == 1 {
                f32::from(p[0]) / 255.0
            } else {
                f32::from(u16::from_be_bytes([p[0], p[1]])) / 65535.0
            }
        })
        .collect()
}
fn intent_lut(source: &[u8], intent: ProofRenderingIntent) -> ParseResult<&[u8]> {
    let signature = match intent {
        ProofRenderingIntent::Perceptual => b"A2B0",
        ProofRenderingIntent::Saturation => b"A2B2",
        ProofRenderingIntent::RelativeColorimetric | ProofRenderingIntent::AbsoluteColorimetric => {
            b"A2B1"
        }
    };
    // A missing optional intent table uses the perceptual table. A present
    // but malformed or duplicated table must still fail; never hide it by
    // falling back after a parsing error.
    if signature != b"A2B0" && !has_tag(source, signature)? {
        tag(source, b"A2B0")
    } else {
        tag(source, signature)
    }
}

// Precompile the 255 boundaries between rounded RGB8 outputs. Searching the
// nonnegative f32 bit range finds the first representable linear value that
// rounds above each byte. This preserves the bounded inverse evaluator even
// near black, where a uniform 2048-point inverse LUT can lose many RGB levels.
fn inverse_byte_thresholds(inverse: impl Fn(f32) -> f32) -> [f32; 255] {
    std::array::from_fn(|byte| {
        let (mut low, mut high) = (0u32, 1.0f32.to_bits());
        while low < high {
            let middle = low + (high - low) / 2;
            let encoded = inverse(f32::from_bits(middle));
            let rounded = (encoded * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            if usize::from(rounded) <= byte {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        f32::from_bits(low)
    })
}
fn quantize_inverse(value: f32, thresholds: &[f32; 255]) -> u8 {
    let value = value.clamp(0.0, 1.0);
    thresholds.partition_point(|&threshold| threshold <= value) as u8
}

fn absolute_scale(source: &[u8], destination: &[u8]) -> ParseResult<[f32; 3]> {
    fn white(profile: &[u8]) -> ParseResult<[f32; 3]> {
        let data = tag(profile, b"wtpt")?;
        if data.len() != 20 || data.get(..8) != Some(&b"XYZ \0\0\0\0"[..]) {
            return Err("absolute conversion requires a media white XYZ triple");
        }
        let xyz = [fixed_at(data, 8)?, fixed_at(data, 12)?, fixed_at(data, 16)?];
        if xyz.iter().any(|v| !v.is_finite() || *v <= 0.0 || *v > 10.0) {
            return Err("absolute conversion media white is outside bounds");
        }
        Ok(xyz)
    }
    let source_white = white(source)?;
    let target_white = white(destination)?;
    Ok(std::array::from_fn(|i| source_white[i] / target_white[i]))
}

fn has_tag(profile: &[u8], signature: &[u8; 4]) -> ParseResult<bool> {
    Ok((0..u32_at(profile, 128)? as usize)
        .any(|i| profile.get(132 + i * 12..136 + i * 12) == Some(signature)))
}

fn u16_at(b: &[u8], at: usize) -> ParseResult<u16> {
    Ok(u16::from_be_bytes(
        b.get(at..at + 2)
            .ok_or("truncated ICC integer")?
            .try_into()
            .unwrap(),
    ))
}
fn u32_at(b: &[u8], at: usize) -> ParseResult<u32> {
    Ok(u32::from_be_bytes(
        b.get(at..at + 4)
            .ok_or("truncated ICC integer")?
            .try_into()
            .unwrap(),
    ))
}
fn fixed_at(b: &[u8], at: usize) -> ParseResult<f32> {
    Ok(u32_at(b, at)? as i32 as f32 / 65536.0)
}
fn header(b: &[u8], space: &[u8; 4], pcs: &[u8; 4]) -> ParseResult<()> {
    if b.len() < 132
        || u32_at(b, 0)? as usize != b.len()
        || b.get(36..40) != Some(b"acsp")
        || b.get(16..20) != Some(space)
        || b.get(20..24) != Some(pcs)
        || !matches!(b[8], 2 | 4)
    {
        return Err("unqualified ICC header/space/version");
    }
    if b.get(68..80) != Some(&[0, 0, 246, 214, 0, 1, 0, 0, 0, 0, 211, 45]) {
        return Err("non-D50 ICC PCS illuminant is not calibrated");
    }
    let count = u32_at(b, 128)? as usize;
    if count > 4096 || 132 + count * 12 > b.len() {
        return Err("ICC tag table exceeds bounds");
    }
    for i in 0..count {
        let at = 132 + i * 12;
        let offset = u32_at(b, at + 4)? as usize;
        let length = u32_at(b, at + 8)? as usize;
        if offset < 132 + count * 12
            || !offset.is_multiple_of(4)
            || offset.checked_add(length).is_none_or(|end| end > b.len())
        {
            return Err("ICC tag is outside payload");
        }
    }
    Ok(())
}
fn tag<'a>(b: &'a [u8], signature: &[u8; 4]) -> ParseResult<&'a [u8]> {
    let mut found = None;
    for i in 0..u32_at(b, 128)? as usize {
        let at = 132 + i * 12;
        if b.get(at..at + 4) == Some(signature) {
            if found.is_some() {
                return Err("duplicate required ICC tag");
            }
            let offset = u32_at(b, at + 4)? as usize;
            let size = u32_at(b, at + 8)? as usize;
            found = Some(
                b.get(offset..offset + size)
                    .ok_or("ICC tag outside payload")?,
            );
        }
    }
    found.ok_or("required ICC tag absent")
}
fn inverse_matrix(m: [[f32; 3]; 3]) -> ParseResult<[[f32; 3]; 3]> {
    let m = m.map(|row| row.map(f64::from));
    let [[a, b, c], [d, e, f], [g, h, i]] = m;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    if !det.is_finite() || det.abs() < 1e-12 {
        return Err("singular ICC colorant matrix");
    }
    Ok([
        [e * i - f * h, c * h - b * i, b * f - c * e],
        [f * g - d * i, a * i - c * g, c * d - a * f],
        [d * h - e * g, b * g - a * h, a * e - b * d],
    ]
    .map(|row| row.map(|v| (v / det) as f32)))
}
fn interpolate(v: f32, table: &[f32]) -> f32 {
    let x = v.clamp(0.0, 1.0) * (table.len() - 1) as f32;
    let i = x as usize;
    if i + 1 == table.len() {
        return table[i];
    }
    table[i] + (table[i + 1] - table[i]) * (x - i as f32)
}
fn inverse_gamma(v: f32, gamma: f32) -> f32 {
    let (mut low, mut high, mut lv, mut hv) = (0.0f32, 1.0f32, 0.0f32, 1.0f32);
    loop {
        if v <= lv {
            return low;
        }
        if v >= hv {
            return high;
        }
        if high - low <= 0.00001 {
            return if (v - lv).abs() < (hv - v).abs() {
                low
            } else {
                high
            };
        }
        let middle = (low + high) / 2.0;
        let value = (f64::from(middle).powf(f64::from(gamma))) as f32;
        if v <= value {
            high = middle;
            hv = value;
        } else {
            low = middle;
            lv = value;
        }
    }
}

// ICC Lab PCS uses D50. Clamp negative PCS XYZ before applying the RGB
// matrix, as in the ICC reference CMM; clipping only the final RGB differs.
fn lab_inverse(v: f32) -> f32 {
    if v > 0.206_893_04 {
        v * v * v
    } else if f64::from(v) > 16.0 / 116.0 {
        ((f64::from(v) - 16.0 / 116.0) / 7.787037037037037) as f32
    } else {
        0.0
    }
}
/// An explicit, reusable CMYK8 to RGB8 ICC transform.
///
/// Experimental qualification covers perceptual conversion from version-2
/// CMYK/Lab `mft1` or version-2/4 `mft2` printer profiles into a version-4
/// RGB/XYZ matrix/type-zero-parametric display profile. Select `CspImport`
/// explicitly to reproduce measured CSP legacy-Lab behavior; default `Icc`
/// uses the normative single legacy normalization. Other profile pipelines
/// fail explicitly. Non-perceptual Native qualification is in progress for this
/// private candidate. Successful parsing is not a claim that every
/// profile in this subset has been measured against CSP.
///
/// Inputs are actual CMYK ink values, not RGBA bytes from a CLIP render cache.
/// CSP's imported caches are already RGB; legacy canvas source/destination
/// profiles may record conversion history and must not trigger it again.
#[derive(Debug)]
pub struct CmykToRgbTransform {
    limits: Limits,
    max_working_bytes: u64,
    working_bytes: u64,
    grid: usize,
    lab_scale: f32,
    perceptual_pcs_adjust: bool,
    absolute_xyz_scale: [f32; 3],
    input: [Vec<f32>; 4],
    output: [Vec<f32>; 3],
    clut: Vec<f32>,
    inverse: [[f32; 3]; 3],
    gamma: [[f32; 2048]; 3],
}
impl CmykToRgbTransform {
    /// Compiles caller-supplied ICC profiles under explicit allocation limits.
    ///
    /// The aggregate input profile size is limited by
    /// [`Limits::max_color_settings_bytes`]. The working-byte budget includes
    /// the compiled tables and, during image conversion, the output image.
    /// Borrowed input buffers and caller-owned profiles are excluded. No host
    /// profile lookup, profile-name selection or proof display is performed.
    pub fn new(
        source: &[u8],
        destination: &[u8],
        limits: Limits,
        options: ColorTransformOptions,
    ) -> Result<Self> {
        let bytes = (source.len() as u64)
            .checked_add(destination.len() as u64)
            .ok_or(Error::OffsetOverflow)?;
        check_limit(
            "color transform profile bytes",
            bytes,
            limits.max_color_settings_bytes(),
        )?;
        header(source, b"CMYK", b"Lab ").map_err(unsupported)?;
        header(destination, b"RGB ", b"XYZ ").map_err(unsupported)?;
        let shape = lut_layout(intent_lut(source, options.intent).map_err(unsupported)?)
            .map_err(unsupported)?;
        check_limit(
            "color transform working bytes",
            shape.working_bytes(),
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
        header(source, b"CMYK", b"Lab ")?;
        header(destination, b"RGB ", b"XYZ ")?;
        if &source[12..16] != b"prtr" || destination[8] != 4 || &destination[12..16] != b"mntr" {
            return Err("unqualified ICC profile version or device class");
        }
        // RGB LUT or multi-process tags take precedence over matrix/TRC in a
        // full CMM. Do not silently evaluate a different pipeline.
        for signature in [
            b"A2B0", b"A2B1", b"A2B2", b"B2A0", b"B2A1", b"B2A2", b"D2B0", b"D2B1", b"D2B2",
            b"D2B3", b"B2D0", b"B2D1", b"B2D2", b"B2D3",
        ] {
            if has_tag(destination, signature)? {
                return Err("destination ICC LUT pipeline is not calibrated");
            }
        }
        for signature in [b"D2B0", b"D2B1", b"D2B2", b"D2B3"] {
            if has_tag(source, signature)? {
                return Err("source ICC multi-process pipeline is not calibrated");
            }
        }
        let lut = intent_lut(source, options.intent)?;
        let shape = lut_layout(lut)?;
        if options.mode == ColorTransformMode::CspImport
            && source[8] == 4
            && shape.bytes_per_sample == 1
        {
            return Err("CSP v4 mft1 import is not calibrated");
        }
        let working_bytes = shape.working_bytes();
        if working_bytes > options.max_working_bytes {
            return Err("color transform working byte limit exceeded");
        }
        let grid = shape.grid;
        let input = std::array::from_fn(|c| {
            decode_table(
                lut,
                shape.header + c * shape.input_entries * shape.bytes_per_sample,
                shape.input_entries,
                shape.bytes_per_sample,
            )
        });
        let clut_start = shape.header + 4 * shape.input_entries * shape.bytes_per_sample;
        let clut = decode_table(
            lut,
            clut_start,
            shape.clut_entries(),
            shape.bytes_per_sample,
        );
        let output_start = clut_start + shape.clut_entries() * shape.bytes_per_sample;
        let output = std::array::from_fn(|c| {
            decode_table(
                lut,
                output_start + c * shape.output_entries * shape.bytes_per_sample,
                shape.output_entries,
                shape.bytes_per_sample,
            )
        });
        // The legacy flag belongs to lut16Type, including in a v4 header.
        // CSP's additional normalization is a measured compatibility rule.
        let legacy = if shape.bytes_per_sample == 2 {
            65535.0f32 / 65280.0
        } else {
            1.0
        };
        let lab_scale = legacy
            * if options.mode == ColorTransformMode::CspImport {
                legacy
            } else {
                1.0
            };
        // Perceptual PCS adjustment does not apply to saturation. The
        // normative ICC reference and Native v4 saturation calibration agree.
        // CSP's lut16 Lab normalization above remains a separate policy.
        let perceptual_pcs_adjust =
            source[8] >= 4 && options.intent == ProofRenderingIntent::Perceptual;
        let absolute_xyz_scale = if options.intent == ProofRenderingIntent::AbsoluteColorimetric {
            absolute_scale(source, destination)?
        } else {
            [1.0; 3]
        };
        let mut matrix = [[0.0; 3]; 3];
        let mut gamma = [[0.0; 2048]; 3];
        for (c, prefix) in (*b"rgb").into_iter().enumerate() {
            let xyz = tag(destination, &[prefix, b'X', b'Y', b'Z'])?;
            if xyz.get(..4) != Some(b"XYZ ") || xyz.len() != 20 || xyz[4..8] != [0; 4] {
                return Err("required colorant is not an XYZ triple");
            }
            for (row, values) in matrix.iter_mut().enumerate() {
                values[c] = fixed_at(xyz, 8 + 4 * row)?;
            }
            let trc = tag(destination, &[prefix, b'T', b'R', b'C'])?;
            if trc.get(..4) != Some(b"para")
                || trc.len() != 16
                || trc[4..8] != [0; 4]
                || u16_at(trc, 8)? != 0
                || u16_at(trc, 10)? != 0
            {
                return Err("RGB conversion requires type-zero parametric RGB curves");
            }
            let exponent = fixed_at(trc, 12)?;
            if !exponent.is_finite() || !(0.1..=10.0).contains(&exponent) {
                return Err("invalid gamma");
            }
            for (i, value) in gamma[c].iter_mut().enumerate() {
                *value = inverse_gamma(i as f32 / 2047.0, exponent);
            }
        }
        Ok(Self {
            limits,
            max_working_bytes: options.max_working_bytes,
            working_bytes,
            grid,
            lab_scale,
            perceptual_pcs_adjust,
            absolute_xyz_scale,
            input,
            output,
            clut,
            inverse: inverse_matrix(matrix)?,
            gamma,
        })
    }
    /// Compiled table storage charged to the working-byte budget.
    #[must_use]
    pub const fn working_bytes(&self) -> u64 {
        self.working_bytes
    }

    /// Converts one CMYK8 ink pixel to RGB8, with no alpha channel.
    ///
    /// Zero means no ink and 255 means full ink in each input channel.
    #[must_use]
    pub fn convert_pixel(&self, source: [u8; 4]) -> [u8; 3] {
        let mut lo = [0; 4];
        let mut frac = [0.0; 4];
        for c in 0..4 {
            let value =
                interpolate(f32::from(source[c]) / 255.0, &self.input[c]) * (self.grid - 1) as f32;
            lo[c] = (value as usize).min(self.grid - 2);
            frac[c] = value - lo[c] as f32;
        }
        let mut pcs = [0.0; 3];
        for corner in 0..16 {
            let mut index = 0;
            for (c, low) in lo.iter().enumerate() {
                index = index * self.grid + low + ((corner >> c) & 1);
            }
            let mut weight = 1.0;
            for c in (0..4).rev() {
                weight *= if corner & (1 << c) != 0 {
                    frac[c]
                } else {
                    1.0 - frac[c]
                };
            }
            for (c, value) in pcs.iter_mut().enumerate() {
                *value += self.clut[index * 3 + c] * weight;
            }
        }
        for (c, value) in pcs.iter_mut().enumerate() {
            *value = interpolate(*value, &self.output[c]) * self.lab_scale;
        }
        let lab = [
            pcs[0] * 100.0,
            pcs[1] * 255.0 - 128.0,
            pcs[2] * 255.0 - 128.0,
        ];
        let fy = ((f64::from(lab[0]) + 16.0) / 116.0) as f32;
        let f = [
            (f64::from(lab[1]) / 500.0 + f64::from(fy)) as f32,
            fy,
            (f64::from(fy) - f64::from(lab[2]) / 200.0) as f32,
        ];
        // ICC reference clips negative PCS XYZ before the RGB matrix, and uses
        // the conventional D50 tristimulus values for Lab PCS.
        let xyz = std::array::from_fn::<_, 3, _>(|c| lab_inverse(f[c]) * [0.9642, 1.0, 0.8249][c]);
        // A v4 LUT source handles perceptual PCS, whereas the matrix/TRC
        // destination needs inverse perceptual reference-black adaptation.
        // For v2 sources the matching input/output adjustments cancel.
        let xyz = std::array::from_fn::<_, 3, _>(|c| {
            if !self.perceptual_pcs_adjust {
                return xyz[c];
            }
            let black = [0.00336f64, 0.0034731, 0.00287][c];
            let white = [0.9642f64, 1.0, 0.8249][c];
            let scale = 1.0f32 / (1.0 - black / white) as f32;
            xyz[c] * scale - (black as f32) * scale
        });
        let xyz = std::array::from_fn::<_, 3, _>(|c| xyz[c] * self.absolute_xyz_scale[c]);
        std::array::from_fn(|c| {
            let value = (f64::from(self.inverse[c][0]) * f64::from(xyz[0])
                + f64::from(self.inverse[c][1]) * f64::from(xyz[1])
                + f64::from(self.inverse[c][2]) * f64::from(xyz[2])) as f32;
            (interpolate(value.clamp(0.0, 1.0), &self.gamma[c]) * 255.0 + 0.5).clamp(0.0, 255.0)
                as u8
        })
    }
    /// Converts tightly packed, row-major CMYK8 into opaque RGBA8.
    ///
    /// The input has exactly four ink bytes per pixel and no alpha bytes.
    /// Dimensions, output allocation and compiled-table/output aggregate are
    /// checked before allocation. This does not read a TIFF or CLIP container.
    pub fn convert_cmyk8(&self, cmyk: &[u8], width: u32, height: u32) -> Result<RasterImage> {
        self.convert_ink8::<4>(cmyk, width, height)
    }

    /// Converts tightly packed, row-major CMYKA8 into straight RGBA8.
    ///
    /// Each pixel contains four ink bytes followed by unassociated alpha.
    /// Zero ink means no ink, 255 means full ink, and alpha is copied exactly.
    /// This performs no flattening or premultiplication. RGB is converted even
    /// when alpha is zero. It does not interpret container-specific ink polarity
    /// or transparency channels; callers must decode those into this layout.
    ///
    /// Both input and output must fit the raster byte limit. Compiled tables
    /// plus live RGBA output are charged before allocation; the borrowed input
    /// is excluded from the working budget. No intermediate CMYK buffer is made.
    pub fn convert_cmyka8(&self, cmyka: &[u8], width: u32, height: u32) -> Result<RasterImage> {
        self.convert_ink8::<5>(cmyka, width, height)
    }

    fn convert_ink8<const CHANNELS: usize>(
        &self,
        cmyk: &[u8],
        width: u32,
        height: u32,
    ) -> Result<RasterImage> {
        if width == 0 || height == 0 {
            return Err(unsupported("CMYK dimensions must be non-zero"));
        }
        check_limit(
            "color transform canvas dimension",
            u64::from(width.max(height)),
            u64::from(self.limits.max_canvas_dimension()),
        )?;
        let bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|n| n.checked_mul(4))
            .ok_or(Error::OffsetOverflow)?;
        let input_bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|n| n.checked_mul(CHANNELS as u64))
            .ok_or(Error::OffsetOverflow)?;
        if cmyk.len() as u64 != input_bytes {
            return Err(unsupported("CMYK byte length does not match dimensions"));
        }
        check_limit(
            "color transform raster bytes",
            input_bytes,
            self.limits.max_raster_bytes(),
        )?;
        let total = self
            .working_bytes
            .checked_add(bytes)
            .ok_or(Error::OffsetOverflow)?;
        check_limit(
            "color transform working bytes",
            total,
            self.max_working_bytes,
        )?;
        let capacity = usize::try_from(bytes).map_err(|_| Error::OffsetOverflow)?;
        let mut pixels = Vec::with_capacity(capacity);
        for ink in cmyk.as_chunks::<CHANNELS>().0 {
            let rgb = self.convert_pixel([ink[0], ink[1], ink[2], ink[3]]);
            pixels.extend_from_slice(&[
                rgb[0],
                rgb[1],
                rgb[2],
                if CHANNELS == 5 { ink[4] } else { 255 },
            ]);
        }
        RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_pcs_is_clipped_before_matrix_and_linear_branch_is_continuous() {
        // Conversion-stage rule isolated by the CMYK mixture calibration.
        assert_eq!(lab_inverse(-0.1), 0.0);
        assert_eq!(lab_inverse(0.0), 0.0);
        assert_eq!(lab_inverse(16.0f32 / 116.0), 0.0);
        assert!((lab_inverse(0.2) - 0.007970806).abs() < 1e-8);
        let threshold = 0.20689303;
        assert!((lab_inverse(threshold - 1e-7) - lab_inverse(threshold + 1e-7)).abs() < 1e-6);
        assert_eq!(lab_inverse(1.0), 1.0);
    }

    #[test]
    fn sampled_inverse_curve_retains_endpoints_and_uses_linear_interpolation() {
        // The CMM's inverse uses 2048 sampled bisections, rather than evaluating
        // analytic inverse gamma independently for each destination pixel.
        let table = std::array::from_fn::<_, 2048, _>(|i| inverse_gamma(i as f32 / 2047.0, 2.2));
        assert_eq!(interpolate(-1.0, &table), 0.0);
        assert_eq!(interpolate(2.0, &table), 1.0);
        assert!(table.windows(2).all(|w| w[0] <= w[1]));
        assert!((interpolate(0.25, &table) - 0.53252).abs() < 0.00002);
        assert!((interpolate(0.25, &table) - 0.25).abs() > 0.2);
    }

    #[test]
    fn singular_colorant_matrix_has_no_substitute() {
        assert!(inverse_matrix([[1.0, 0.0, 0.0]; 3]).is_err());
        assert_eq!(
            inverse_matrix([[2.0, 0.0, 0.0], [0.0, 4.0, 0.0], [0.0, 0.0, 8.0]]).unwrap(),
            [[0.5, 0.0, 0.0], [0.0, 0.25, 0.0], [0.0, 0.0, 0.125]]
        );
    }

    #[test]
    fn unqualified_intent_and_profile_budget_fail_before_profile_parsing() {
        assert!(matches!(
            CmykToRgbTransform::new(
                &[],
                &[],
                Limits::default(),
                ColorTransformOptions {
                    intent: ProofRenderingIntent::AbsoluteColorimetric,
                    ..Default::default()
                }
            ),
            Err(Error::UnsupportedColorTransform { .. })
        ));
        assert!(matches!(
            CmykToRgbTransform::new(
                &[0],
                &[],
                Limits::default().with_max_color_settings_bytes(0),
                ColorTransformOptions::default()
            ),
            Err(Error::LimitExceeded {
                resource: "color transform profile bytes",
                value: 1,
                limit: 0
            })
        ));
        for length in 0..132 {
            assert!(
                CmykToRgbTransform::new(
                    &vec![0; length],
                    &[],
                    Limits::default(),
                    ColorTransformOptions::default()
                )
                .is_err()
            );
        }
    }

    fn numeric_alpha_transform() -> CmykToRgbTransform {
        CmykToRgbTransform {
            limits: Limits::default(),
            max_working_bytes: u64::MAX,
            working_bytes: 1000,
            grid: 2,
            lab_scale: 1.0,
            perceptual_pcs_adjust: false,
            absolute_xyz_scale: [1.0; 3],
            input: std::array::from_fn(|_| vec![0.0, 1.0]),
            output: std::array::from_fn(|_| vec![0.0, 1.0]),
            clut: vec![0.5; 48],
            inverse: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            gamma: std::array::from_fn(|_| std::array::from_fn(|i| i as f32 / 2047.0)),
        }
    }

    #[test]
    fn explicit_alpha_layout_preserves_all_bytes_without_flattening() {
        // An API layout invariant, not a stored image or ICC fixture.
        let transform = numeric_alpha_transform();
        let ink = [17, 63, 127, 254];
        let source: Vec<u8> = (0..=255)
            .flat_map(|alpha| [ink[0], ink[1], ink[2], ink[3], alpha])
            .collect();
        let rgb = transform.convert_pixel(ink);
        let converted = transform.convert_cmyka8(&source, 256, 1).unwrap();
        for (alpha, pixel) in converted.pixels().as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(*pixel, [rgb[0], rgb[1], rgb[2], alpha as u8]);
        }
        let opaque = transform.convert_cmyk8(&ink, 1, 1).unwrap();
        assert_eq!(opaque.pixels(), [rgb[0], rgb[1], rgb[2], 255]);
        assert!(transform.convert_cmyka8(&ink, 1, 1).is_err());
        assert!(transform.convert_cmyk8(&source[..5], 1, 1).is_err());
    }

    #[test]
    fn alpha_input_limit_and_output_working_budget_are_distinct() {
        let mut transform = numeric_alpha_transform();
        let pixel = [0, 0, 0, 0, 1];
        transform.limits = Limits::default().with_max_raster_bytes(4);
        assert!(matches!(
            transform.convert_cmyka8(&pixel, 1, 1),
            Err(Error::LimitExceeded {
                resource: "color transform raster bytes",
                value: 5,
                limit: 4
            })
        ));
        transform.limits = Limits::default().with_max_raster_bytes(5);
        transform.max_working_bytes = transform.working_bytes + 3;
        assert!(matches!(
            transform.convert_cmyka8(&pixel, 1, 1),
            Err(Error::LimitExceeded {
                resource: "color transform working bytes",
                value: 1004,
                limit: 1003
            })
        ));
        transform.max_working_bytes += 1;
        assert_eq!(
            transform.convert_cmyka8(&pixel, 1, 1).unwrap().pixels()[3],
            1
        );
        assert!(transform.convert_cmyka8(&[], 0, 1).is_err());
        transform.limits = Limits::default().with_max_canvas_dimension(1);
        assert!(matches!(
            transform.convert_cmyka8(&[0; 10], 2, 1),
            Err(Error::LimitExceeded {
                resource: "color transform canvas dimension",
                value: 2,
                limit: 1
            })
        ));
    }
}
