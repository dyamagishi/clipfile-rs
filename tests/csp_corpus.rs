//! Explicit external-CSP corpus verification. No artwork or fixture data lives here.
#![cfg(feature = "image")]

use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

use image::RgbaImage;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

type AnyError = Box<dyn std::error::Error>;

#[derive(Debug, PartialEq)]
struct Comparison {
    maximum: [u8; 4],
    failing_pixels: u64,
    first_failure: Option<(u32, u32)>,
}

fn compare(reference: &RgbaImage, actual: &RgbaImage) -> Result<Comparison, AnyError> {
    if reference.dimensions() != actual.dimensions() {
        return Err("canvas dimensions differ".into());
    }
    let mut comparison = Comparison {
        maximum: [0; 4],
        failing_pixels: 0,
        first_failure: None,
    };
    for ((x, y, reference), actual) in reference.enumerate_pixels().zip(actual.pixels()) {
        let mut failing = false;
        for channel in 0..4 {
            // Only RGB with alpha zero in BOTH images is exempt.
            if channel != 3 && reference[3] == 0 && actual[3] == 0 {
                continue;
            }
            let difference = reference[channel].abs_diff(actual[channel]);
            comparison.maximum[channel] = comparison.maximum[channel].max(difference);
            failing |= difference > 1;
        }
        if failing {
            comparison.failing_pixels += 1;
            comparison.first_failure.get_or_insert((x, y));
        }
    }
    Ok(comparison)
}

fn sha256(path: &Path) -> Result<String, AnyError> {
    let mut source = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = source.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn write_differences(
    reference: &RgbaImage,
    actual: &RgbaImage,
    path: &Path,
) -> Result<(), AnyError> {
    let mut rgb = RgbaImage::new(reference.width(), reference.height());
    let mut alpha = image::GrayImage::new(reference.width(), reference.height());
    for ((x, y, reference), actual) in reference.enumerate_pixels().zip(actual.pixels()) {
        let mut difference = [0, 0, 0, 255];
        if reference[3] != 0 || actual[3] != 0 {
            for channel in 0..3 {
                difference[channel] = reference[channel].abs_diff(actual[channel]);
            }
        }
        rgb.put_pixel(x, y, image::Rgba(difference));
        alpha.put_pixel(x, y, image::Luma([reference[3].abs_diff(actual[3])]));
    }
    rgb.save(path.with_extension("rgb-diff.png"))?;
    alpha.save(path.with_extension("alpha-diff.png"))?;
    Ok(())
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, AnyError> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("manifest field {key} must be a string").into())
}

fn image(path: &Path) -> Result<RgbaImage, AnyError> {
    let mut source = image::ImageReader::open(path)?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(clipfile::Limits::default().max_raster_bytes());
    source.limits(limits);
    if source.format() != Some(image::ImageFormat::Png) {
        return Err("comparison input must be a PNG".into());
    }
    let decoded = source.decode()?;
    if decoded.color() != image::ColorType::Rgba8 {
        return Err("comparison input must be eight-bit RGBA; conversion is forbidden".into());
    }
    Ok(decoded.into_rgba8())
}

fn verify_settings(input: &Path, case: &Value) -> Result<(), AnyError> {
    let expected = case["expected_layers"]
        .as_array()
        .filter(|layers| !layers.is_empty())
        .ok_or("case must declare nonempty expected_layers")?;
    let mut clip = clipfile::ClipFile::open(fs::File::open(input)?)?;
    let database = clip.open_database()?;
    if let Some(expected) = case.get("expected_layer_count") {
        let expected = expected
            .as_i64()
            .filter(|count| *count > 0)
            .ok_or("expected_layer_count must be a positive integer")?;
        let canvas = case["canvas_id"].as_i64().ok_or("missing canvas_id")?;
        let actual: i64 = database.connection().query_row(
            "SELECT count(*) FROM Layer WHERE CanvasId = ?1",
            [canvas],
            |row| row.get(0),
        )?;
        if actual != expected {
            return Err(
                format!("layer count mismatch: expected {expected}, found {actual}").into(),
            );
        }
    }
    for layer in expected {
        let id = layer["id"]
            .as_i64()
            .ok_or("expected layer needs an integer id")?;
        let fields = layer
            .as_object()
            .filter(|fields| fields.len() > 1)
            .ok_or("expected layer must specify settings beyond its ID")?;
        let count: i64 = database.connection().query_row(
            "SELECT count(*) FROM Layer WHERE MainId = ?1",
            [id],
            |row| row.get(0),
        )?;
        if count != 1 {
            return Err(format!("expected exactly one layer {id}, found {count}").into());
        }
        for (field, expected) in fields {
            if field == "id" {
                continue;
            }
            // Column names/expressions are fixed by this harness, never by JSON.
            let expression = match field.as_str() {
                "mode" => "LayerComposite",
                "opacity" => "LayerOpacity",
                "kind" => "LayerType",
                "renderer_kind" => "DrawToRenderOffscreenType",
                "effect_flags" => "coalesce(LayerEffectHas1_0_19, 0)",
                "visible" => "LayerVisibility & 1",
                "visibility_flags" => "LayerVisibility",
                "mask_enabled" => "LayerVisibility & 2",
                "mask_present" => "coalesce(LayerLayerMaskMipmap, 0)",
                "folder" => "LayerFolder & 1",
                "first_child" => "coalesce(LayerFirstChildIndex, 0)",
                "next_sibling" => "coalesce(LayerNextIndex, 0)",
                "clipping" => "LayerClip & 1",
                "offset_x" => "LayerOffsetX",
                "offset_y" => "LayerOffsetY",
                "render_offset_x" => "LayerRenderOffscrOffsetX",
                "render_offset_y" => "LayerRenderOffscrOffsetY",
                "mask_offset_x" => "LayerMaskOffsetX",
                "mask_offset_y" => "LayerMaskOffsetY",
                "mask_offscreen_x" => "LayerMaskOffscrOffsetX",
                "mask_offscreen_y" => "LayerMaskOffscrOffsetY",
                _ => return Err(format!("unknown expected setting {field}").into()),
            };
            let raw: i64 = database.connection().query_row(
                &format!("SELECT {expression} FROM Layer WHERE MainId = ?1"),
                [id],
                |row| row.get(0),
            )?;
            let actual = if matches!(
                field.as_str(),
                "visible" | "mask_enabled" | "mask_present" | "folder" | "clipping"
            ) {
                Value::Bool(raw != 0)
            } else {
                Value::from(raw)
            };
            if &actual != expected {
                return Err(format!(
                    "setting mismatch: layer {id} {field}, expected {expected}, found {actual}"
                )
                .into());
            }
        }
    }
    Ok(())
}

fn verify_rejection(
    exit_code: Option<i32>,
    stderr: &[u8],
    output_exists: bool,
    expected: &Value,
) -> Result<(), AnyError> {
    let code = expected["exit_code"]
        .as_i64()
        .filter(|code| *code > 0)
        .ok_or("diagnostic case must specify a positive expected exit_code")?;
    if exit_code.map(i64::from) != Some(code) {
        return Err("renderer did not return the expected diagnostic exit code".into());
    }
    if output_exists {
        return Err("rejected render left an output file".into());
    }
    let patterns = expected["stderr_contains"]
        .as_array()
        .filter(|patterns| !patterns.is_empty())
        .ok_or("diagnostic case needs nonempty stderr_contains")?;
    let stderr = String::from_utf8_lossy(stderr);
    for pattern in patterns {
        let pattern = pattern
            .as_str()
            .filter(|pattern| !pattern.is_empty())
            .ok_or("diagnostic patterns must be nonempty strings")?;
        if !stderr.contains(pattern) {
            return Err(format!("expected diagnostic pattern is absent: {pattern}").into());
        }
    }
    Ok(())
}

#[test]
#[ignore = "UNVERIFIED without an explicitly supplied external CSP corpus and renderer"]
fn external_csp_corpus() -> Result<(), AnyError> {
    let manifest = PathBuf::from(
        env::var_os("CLIPFILE_CSP_MANIFEST")
            .ok_or("UNVERIFIED: set CLIPFILE_CSP_MANIFEST to an external version-1 manifest")?,
    );
    let renderer = env::var_os("CLIPFILE_CSP_RENDERER")
        .ok_or("UNVERIFIED: set CLIPFILE_CSP_RENDERER to the canvas export executable")?;
    let output = PathBuf::from(
        env::var_os("CLIPFILE_CSP_OUTPUT")
            .ok_or("UNVERIFIED: set CLIPFILE_CSP_OUTPUT to a new external results directory")?,
    );
    let renderer_version = env::var("CLIPFILE_CSP_RENDERER_VERSION").map_err(
        |_| "UNVERIFIED: identify the renderer commit with CLIPFILE_CSP_RENDERER_VERSION",
    )?;
    if renderer_version.trim().is_empty() {
        return Err("renderer version must not be empty".into());
    }
    let renderer_hash = sha256(Path::new(&renderer))?;
    let corpus_root = manifest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_owned();
    let data = fs::read(&manifest)?;
    let manifest_hash = format!("{:x}", Sha256::digest(&data));
    let manifest: Value = serde_json::from_slice(&data)?;
    if manifest["version"] != 1 {
        return Err("unsupported external corpus manifest version".into());
    }
    let cases = manifest["cases"].as_array().ok_or("missing cases array")?;
    if cases.is_empty() {
        return Err("UNVERIFIED: external corpus has no cases".into());
    }
    // A fresh directory prevents accidental reuse of a prior renderer's output.
    fs::create_dir(&output)?;
    let mut results = Vec::new();
    let mut missing = 0_u64;
    let mut failed = 0_u64;
    for (index, case) in cases.iter().enumerate() {
        let result = (|| -> Result<Value, AnyError> {
            let id = string(case, "id")?;
            let input = corpus_root.join(string(case, "clip")?);
            let diagnostic = case.get("expected_error");
            let reference = if diagnostic.is_some() && case.get("reference").is_none() {
                None
            } else {
                Some(corpus_root.join(string(case, "reference")?))
            };
            if !input.is_file() || reference.as_ref().is_some_and(|path| !path.is_file()) {
                missing += 1;
                return Err("UNVERIFIED: input or CSP reference is missing".into());
            }
            if sha256(&input)? != string(case, "clip_sha256")?
                || reference
                    .as_ref()
                    .map(|path| -> Result<bool, AnyError> {
                        Ok(sha256(path)? != string(case, "reference_sha256")?)
                    })
                    .transpose()?
                    .unwrap_or(false)
            {
                return Err("immutable snapshot hash mismatch".into());
            }
            verify_settings(&input, case)?;
            let canvas = case["canvas_id"].as_i64().ok_or("missing canvas_id")?;
            let actual = output.join(format!("case-{index:06}.png"));
            let mut command = Command::new(&renderer);
            command.arg(&input).arg(canvas.to_string()).arg(&actual);
            match case.get("paper_policy").map(Value::as_str) {
                None | Some(Some("document")) => {}
                Some(Some("hidden")) => {
                    command.arg("--hide-paper");
                }
                _ => return Err("unknown manifest paper_policy".into()),
            }
            let execution = command.output()?;
            fs::write(
                output.join(format!("case-{index:06}.stderr.log")),
                &execution.stderr,
            )?;
            fs::write(
                output.join(format!("case-{index:06}.stdout.log")),
                &execution.stdout,
            )?;
            if let Some(expected) = diagnostic {
                verify_rejection(
                    execution.status.code(),
                    &execution.stderr,
                    actual.exists(),
                    expected,
                )?;
                return Ok(json!({
                    "id": id,
                    "kind": "diagnostic",
                    "passed": true,
                    "expected_error": expected,
                    "clip_sha256": string(case, "clip_sha256")?,
                }));
            }
            if !execution.status.success() {
                return Err(format!(
                    "renderer failed: {}; {}",
                    execution.status,
                    String::from_utf8_lossy(&execution.stderr)
                )
                .into());
            }
            let reference_image = image(reference.as_ref().ok_or("missing reference")?)?;
            let actual_image = image(&actual)?;
            let comparison = compare(&reference_image, &actual_image)?;
            if comparison.failing_pixels != 0 {
                write_differences(&reference_image, &actual_image, &actual)?;
                failed += 1;
            }
            Ok(json!({
                "id": id,
                "kind": "pixels",
                "paper_policy": case.get("paper_policy").and_then(Value::as_str).unwrap_or("document"),
                "maximum_rgba": comparison.maximum,
                "failing_pixels": comparison.failing_pixels,
                "first_failure": comparison.first_failure,
                "passed": comparison.failing_pixels == 0,
                "actual_sha256": sha256(&actual)?,
                "clip_sha256": string(case, "clip_sha256")?,
                "reference_sha256": string(case, "reference_sha256")?,
            }))
        })();
        match result {
            Ok(result) => results.push(result),
            Err(error) => {
                failed += 1;
                results.push(json!({"index": index, "id": case["id"], "passed": false, "error": error.to_string()}));
            }
        }
    }
    let report = json!({
        "manifest_sha256": manifest_hash,
        "renderer_version": renderer_version,
        "renderer_sha256": renderer_hash,
        "total": cases.len(),
        "pixel_cases": cases.iter().filter(|case| case.get("expected_error").is_none()).count(),
        "diagnostic_cases": cases.iter().filter(|case| case.get("expected_error").is_some()).count(),
        "missing": missing,
        "failed": failed,
        "cases": results,
    });
    fs::write(
        output.join("report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;
    eprintln!(
        "external CSP corpus: {} total, {failed} failed, {missing} missing",
        cases.len()
    );
    if failed != 0 {
        return Err(io::Error::other("external CSP corpus did not pass").into());
    }
    Ok(())
}

#[test]
fn diagnostic_requires_specific_failure_and_no_output() {
    let expected =
        json!({"exit_code": 1, "stderr_contains": ["UnsupportedRender", "unknown state"]});
    assert!(
        verify_rejection(
            Some(1),
            b"UnsupportedRender: unknown state",
            false,
            &expected
        )
        .is_ok()
    );
    assert!(
        verify_rejection(
            Some(0),
            b"UnsupportedRender: unknown state",
            false,
            &expected
        )
        .is_err()
    );
    assert!(verify_rejection(Some(1), b"unrelated failure", false, &expected).is_err());
    assert!(
        verify_rejection(
            Some(1),
            b"UnsupportedRender: unknown state",
            true,
            &expected
        )
        .is_err()
    );
    assert!(verify_rejection(None, b"UnsupportedRender: unknown state", false, &expected).is_err());
}

#[test]
fn comparison_exempts_only_mutually_transparent_rgb() {
    let reference = RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 0]));
    let actual = RgbaImage::from_pixel(1, 1, image::Rgba([255, 128, 64, 0]));
    assert_eq!(compare(&reference, &actual).unwrap().maximum, [0; 4]);
    let actual = RgbaImage::from_pixel(1, 1, image::Rgba([255, 128, 64, 1]));
    let result = compare(&reference, &actual).unwrap();
    assert_eq!(result.maximum, [255, 128, 64, 1]);
    assert_eq!(result.failing_pixels, 1);
    assert_eq!(result.first_failure, Some((0, 0)));
}

#[test]
fn comparison_checks_every_channel_including_alpha() {
    let reference = RgbaImage::from_pixel(2, 1, image::Rgba([20, 40, 60, 80]));
    let mut actual = reference.clone();
    actual.put_pixel(0, 0, image::Rgba([21, 39, 61, 79]));
    assert_eq!(compare(&reference, &actual).unwrap().failing_pixels, 0);
    actual.put_pixel(1, 0, image::Rgba([20, 40, 60, 82]));
    let result = compare(&reference, &actual).unwrap();
    assert_eq!(result.maximum, [1, 1, 1, 2]);
    assert_eq!(result.failing_pixels, 1);
    assert_eq!(result.first_failure, Some((1, 0)));
}

#[test]
fn comparison_rejects_different_dimensions_even_with_equal_pixel_count() {
    let reference = RgbaImage::new(2, 1);
    let actual = RgbaImage::new(1, 2);
    assert!(compare(&reference, &actual).is_err());
}
