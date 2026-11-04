//! Explicit CMYK8 ink conversion with caller-supplied source and destination ICC.
use clipfile::{CmykToRgbTransform, ColorTransformMode, ColorTransformOptions, Limits};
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
    let flags = args.get(6..).ok_or("usage: convert_cmyk input-inks8.raw width height source-cmyk.icc target-rgb.icc new-output.png [--csp-import] [--alpha] [--intent=1..4]")?;
    let csp_import = flags.iter().any(|flag| flag == "--csp-import");
    let alpha = flags.iter().any(|flag| flag == "--alpha");
    let intent_arg = flags.iter().find_map(|flag| {
        flag.to_str()
            .and_then(|value| value.strip_prefix("--intent="))
    });
    let intent = match intent_arg.unwrap_or("1") {
        "1" => clipfile::ProofRenderingIntent::Perceptual,
        "2" => clipfile::ProofRenderingIntent::Saturation,
        "3" => clipfile::ProofRenderingIntent::RelativeColorimetric,
        "4" => clipfile::ProofRenderingIntent::AbsoluteColorimetric,
        _ => return Err("intent must be1,2,3,or4".into()),
    };
    if flags.len()
        != usize::from(csp_import) + usize::from(alpha) + usize::from(intent_arg.is_some())
    {
        return Err("unknown or repeated conversion flag".into());
    }
    let options = ColorTransformOptions {
        intent,
        mode: if csp_import {
            ColorTransformMode::CspImport
        } else {
            ColorTransformMode::Icc
        },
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
        .and_then(|n| n.checked_mul(if alpha { 5 } else { 4 }))
        .ok_or("CMYK dimensions overflow")?;
    if expected > limits.max_raster_bytes() {
        return Err("CMYK raster exceeds byte limit".into());
    }
    let source = read_bounded(Path::new(&args[3]), limits.max_color_settings_bytes())?;
    let target = read_bounded(Path::new(&args[4]), limits.max_color_settings_bytes())?;
    let transform = CmykToRgbTransform::new(&source, &target, limits, options)?;
    let cmyk = read_bounded(Path::new(&args[0]), expected)?;
    let converted = if alpha {
        transform.convert_cmyka8(&cmyk, width, height)?
    } else {
        transform.convert_cmyk8(&cmyk, width, height)?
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
        "unqualified experimental intent CMYK8/CMYKA8 conversion; output ICC tagged; see docs/compositing.md for qualification limits"
    );
    Ok(())
}
