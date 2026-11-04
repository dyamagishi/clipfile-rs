//! Explicit RGB8/RGBA8 conversion with caller-supplied source and destination ICC.
use clipfile::{ColorTransformOptions, Limits, ProofRenderingIntent, RgbToRgbTransform};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::Path,
};

fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let file = File::open(path)?;
    if file.metadata()?.len() > limit {
        return Err("input exceeds byte limit".into());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("input exceeds byte limit".into());
    }
    Ok(bytes)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let flags = args.get(7..).ok_or("usage: convert_rgb input-rgb8.raw width height source.icc target.icc new-output.png intent(1..4) [--alpha]")?;
    let alpha = flags.len() == 1 && flags[0] == "--alpha";
    if !flags.is_empty() && !alpha {
        return Err("unknown or repeated conversion flag".into());
    }
    let intent = match args[6].to_str() {
        Some("1") => ProofRenderingIntent::Perceptual,
        Some("2") => ProofRenderingIntent::Saturation,
        Some("3") => ProofRenderingIntent::RelativeColorimetric,
        Some("4") => ProofRenderingIntent::AbsoluteColorimetric,
        _ => return Err("intent must be 1, 2, 3 or 4".into()),
    };
    let options = ColorTransformOptions {
        intent,
        ..Default::default()
    };
    let width: u32 = args[1]
        .to_str()
        .ok_or("width must be an integer")?
        .parse()?;
    let height: u32 = args[2]
        .to_str()
        .ok_or("height must be an integer")?
        .parse()?;
    let limits = Limits::default();
    if width == 0 || height == 0 || width.max(height) > limits.max_canvas_dimension() {
        return Err("dimensions are outside the configured limits".into());
    }
    let expected = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|n| n.checked_mul(if alpha { 4 } else { 3 }))
        .ok_or("RGB dimensions overflow")?;
    if expected > limits.max_raster_bytes() {
        return Err("RGB raster exceeds byte limit".into());
    }
    let source = read_bounded(Path::new(&args[3]), limits.max_color_settings_bytes())?;
    let target = read_bounded(Path::new(&args[4]), limits.max_color_settings_bytes())?;
    let transform = RgbToRgbTransform::new(&source, &target, limits, options)?;
    let rgb = read_bounded(Path::new(&args[0]), expected)?;
    let converted = if alpha {
        transform.convert_rgba8(&rgb, width, height)?
    } else {
        transform.convert_rgb8(&rgb, width, height)?
    };
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args[5])?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let mut output = BufWriter::new(output);
        let mut encoder = PngEncoder::new(&mut output);
        // The pixels have actually been transformed into this destination space.
        encoder.set_icc_profile(target)?;
        encoder.write_image(converted.pixels(), width, height, ExtendedColorType::Rgba8)?;
        output.flush()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&args[5]);
    }
    result?;
    eprintln!(
        "experimental matrix/TRC RGB8 conversion; output ICC tagged; CSP import qualification pending"
    );
    Ok(())
}
