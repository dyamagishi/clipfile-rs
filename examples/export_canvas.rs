//! Strict experimental static canvas reconstruction.
use clipfile::{ClipFile, PaperPolicy, RenderOptions};
use image::{
    ExtendedColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{BufWriter, Read, Write},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    const USAGE: &str = "usage: export_canvas input.clip canvas-id new-output.png [--font path.ttf]... [--hide-paper] [--source-only] [--compact] [--omit-drafts] [--omit-text] [--working-mib N] [--comp ID] [--show ID] [--hide ID] [--embed-icc [--rgb-profile working-rgb.icc]]";
    if args.len() < 3 {
        return Err(USAGE.into());
    }
    let (mut hide_paper, mut embed_icc) = (false, false);
    let mut compact = false;
    let mut fonts = clipfile::FontDatabase::new();
    let mut rgb_profile = None;
    let mut state = clipfile::RenderState {
        allow_caches: true,
        ..Default::default()
    };
    let mut working_bytes = None;
    let mut flags = args[3..].iter();
    while let Some(argument) = flags.next() {
        match argument.to_str() {
            Some("--working-mib") => {
                working_bytes = Some(
                    flags
                        .next()
                        .and_then(|s| s.to_str())
                        .ok_or(USAGE)?
                        .parse::<u64>()?
                        .checked_mul(1024 * 1024)
                        .ok_or(USAGE)?,
                );
            }
            Some("--compact") => compact = true,
            Some("--omit-text") => state.omit_text = true,
            Some("--omit-drafts") => state.omit_drafts = true,
            Some("--source-only") => state.allow_caches = false,
            Some(flag @ ("--show" | "--hide" | "--comp")) => {
                let id = flags
                    .next()
                    .and_then(|s| s.to_str())
                    .ok_or(USAGE)?
                    .parse()?;
                if flag == "--comp" {
                    state.comp = Some(id);
                } else {
                    state.visibility.insert(id, flag == "--show");
                }
            }
            Some("--font") => {
                let path = flags.next().ok_or(USAGE)?;
                let before = fonts.len();
                fonts.load_font_file(path)?;
                if fonts.len() == before {
                    return Err(format!("No usable font in {path:?}").into());
                }
            }
            Some("--hide-paper") if !hide_paper => hide_paper = true,
            Some("--embed-icc") if !embed_icc => embed_icc = true,
            Some("--rgb-profile") if rgb_profile.is_none() => {
                let path = flags.next().ok_or(USAGE)?;
                if path.to_str().is_some_and(|path| path.starts_with("--")) {
                    return Err(USAGE.into());
                }
                rgb_profile = Some(path);
            }
            _ => return Err(USAGE.into()),
        }
    }
    if rgb_profile.is_some() && !embed_icc {
        return Err(USAGE.into());
    }
    let canvas_id = args[1]
        .to_str()
        .ok_or("canvas ID must be an integer")?
        .parse()?;
    let mut clip = ClipFile::open(File::open(&args[0])?)?;
    let mut options = RenderOptions::default();
    if let Some(limit) = working_bytes {
        options.max_working_bytes = limit;
    }
    if hide_paper {
        options.paper = PaperPolicy::Hidden;
    }
    let profile = if let Some(path) = rgb_profile {
        Some(read_rgb_profile(
            File::open(path)?,
            clip.limits().max_color_settings_bytes(),
        )?)
    } else if embed_icc {
        let limits = clip.limits();
        let database = clip.open_database()?;
        let settings = database
            .canvas_color_settings(canvas_id, limits)?
            .ok_or("canvas color settings are unavailable")?;
        // RGB assignments have a stored destination tag. CMYK PNG exports can
        // instead use an external working RGB profile, even when the stored
        // preview source is different; require that profile explicitly.
        let bytes = rgb_profile_for_export(
            settings.simulation_source_profile().bytes(),
            settings.simulation_destination_profile().bytes(),
        )?;
        Some(bytes.to_vec())
    } else {
        None
    };
    let timing = std::env::var_os("CLIPFILE_TIMINGS").is_some();
    let render_start = std::time::Instant::now();
    let rendered = if state.omit_text
        || state.omit_drafts
        || !state.allow_caches
        || state.comp.is_some()
        || !state.visibility.is_empty()
    {
        fonts.load_system_fonts();
        clip.render_state(canvas_id, options, &state, Some(&fonts))?
    } else if fonts.is_empty() {
        clip.render_canvas(canvas_id, options)?
    } else {
        fonts.load_system_fonts();
        clip.render_canvas_with_fonts(canvas_id, options, &fonts)?
    };
    let render_time = render_start.elapsed();
    let export_start = std::time::Instant::now();
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args[2])?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let mut output = BufWriter::new(output);
        // Reduce channel count only for opaque neutrals without an RGB
        // profile. The decoded RGBA values must be identical for every pixel.
        let rgba = rendered.image.pixels();
        let gray;
        let (pixels, format) = if compact
            && profile.is_none()
            && rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|&[r, g, b, a]| r == g && g == b && a == 255)
        {
            gray = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .map(|p| p[0])
                .collect::<Vec<_>>();
            (gray.as_slice(), ExtendedColorType::L8)
        } else {
            (rgba, ExtendedColorType::Rgba8)
        };
        let mut encoder = if compact {
            PngEncoder::new_with_quality(
                &mut output,
                CompressionType::Default,
                FilterType::NoFilter,
            )
        } else {
            PngEncoder::new(&mut output)
        };
        if let Some(profile) = profile {
            encoder.set_icc_profile(profile)?;
        }
        encoder.write_image(
            pixels,
            rendered.image.width(),
            rendered.image.height(),
            format,
        )?;
        output.flush()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&args[2]);
    }
    result?;
    if timing {
        eprintln!(
            "render_us={} png_us={}",
            render_time.as_micros(),
            export_start.elapsed().as_micros()
        );
    }
    eprintln!(
        "experimental canvas reconstruction; input-specific CSP equivalence UNVERIFIED; see docs/compositing.md for the validated finite matrix; {:?}",
        rendered.report
    );
    Ok(())
}

// Structural checks only: embedding preserves the profile and RGB values and
// does not evaluate ICC tags, transform colors, or search the host's profiles.
fn rgb_profile_for_export<'a>(
    source: Option<&'a [u8]>,
    destination: Option<&'a [u8]>,
) -> Result<&'a [u8], &'static str> {
    let source = source.ok_or("stored canvas RGB profile bytes are unavailable")?;
    const INVALID: &str = "stored canvas profile has an unsupported RGB ICC structure";
    if !is_rgb_icc_payload(source) {
        return Err(INVALID);
    }
    match destination {
        Some(bytes) if bytes.get(16..20) == Some(b"RGB ") => {
            if !is_rgb_icc_payload(bytes) {
                return Err(INVALID);
            }
            Ok(bytes)
        }
        _ => Err(
            "stored RGB destination profile bytes are unavailable; provide --rgb-profile for the RGB working profile",
        ),
    }
}

fn read_rgb_profile(input: impl Read, limit: u64) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    input
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err("explicit RGB profile exceeds the color-settings byte limit".into());
    }
    if !is_rgb_icc_payload(&bytes) {
        return Err("explicit profile has an unsupported RGB ICC structure".into());
    }
    Ok(bytes)
}

fn is_rgb_icc_payload(bytes: &[u8]) -> bool {
    if bytes.len() < 132
        || u32::from_be_bytes(bytes[..4].try_into().unwrap()) as u64 != bytes.len() as u64
        || &bytes[16..20] != b"RGB "
        || &bytes[36..40] != b"acsp"
    {
        return false;
    }
    let count = u32::from_be_bytes(bytes[128..132].try_into().unwrap()) as u64;
    let table_end = 132 + count * 12;
    if table_end > bytes.len() as u64 {
        return false;
    }
    bytes[132..table_end as usize]
        .as_chunks::<12>()
        .0
        .iter()
        .all(|tag| {
            let offset = u64::from(u32::from_be_bytes(tag[4..8].try_into().unwrap()));
            let size = u64::from(u32::from_be_bytes(tag[8..12].try_into().unwrap()));
            offset >= table_end
                && offset % 4 == 0
                && size >= 8
                && offset + size <= bytes.len() as u64
        })
}

#[cfg(test)]
mod tests {
    use super::{is_rgb_icc_payload, read_rgb_profile, rgb_profile_for_export};

    #[test]
    fn rgb_destination_tag_wins_but_cmyk_requires_a_working_rgb_profile() {
        // Distinct synthetic headers test tag selection without native data.
        let mut source = vec![0; 132];
        source[..4].copy_from_slice(&132_u32.to_be_bytes());
        source[16..20].copy_from_slice(b"RGB ");
        source[36..40].copy_from_slice(b"acsp");
        let mut destination = source.clone();
        destination[80] = 1;
        assert_eq!(
            rgb_profile_for_export(Some(&source), Some(&destination)),
            Ok(destination.as_slice())
        );
        destination[16..20].copy_from_slice(b"CMYK");
        assert!(
            rgb_profile_for_export(Some(&source), Some(&destination))
                .unwrap_err()
                .contains("--rgb-profile")
        );
        assert!(rgb_profile_for_export(Some(&source), None).is_err());
        destination[16..20].copy_from_slice(b"RGB ");
        destination[128..132].copy_from_slice(&1_u32.to_be_bytes());
        assert!(rgb_profile_for_export(Some(&source), Some(&destination)).is_err());
        assert!(rgb_profile_for_export(Some(&destination), Some(&source)).is_err());
        assert!(rgb_profile_for_export(None, Some(&source)).is_err());
    }

    #[test]
    fn explicit_rgb_profile_read_is_bounded_and_structurally_validated() {
        let mut bytes = vec![0; 132];
        bytes[..4].copy_from_slice(&132_u32.to_be_bytes());
        bytes[16..20].copy_from_slice(b"RGB ");
        bytes[36..40].copy_from_slice(b"acsp");
        assert_eq!(read_rgb_profile(bytes.as_slice(), 132).unwrap(), bytes);
        assert!(
            read_rgb_profile(bytes.as_slice(), 131)
                .unwrap_err()
                .to_string()
                .contains("byte limit")
        );
        bytes[16..20].copy_from_slice(b"CMYK");
        assert!(read_rgb_profile(bytes.as_slice(), 132).is_err());
        bytes[16..20].copy_from_slice(b"RGB ");
        bytes[128..132].copy_from_slice(&1_u32.to_be_bytes());
        assert!(read_rgb_profile(bytes.as_slice(), 132).is_err());
    }

    #[test]
    fn rgb_profile_structure_rejects_wrong_space_and_out_of_bounds_tags() {
        // Synthetic header and one opaque tag, with no native profile data.
        let mut bytes = vec![0; 152];
        bytes[..4].copy_from_slice(&152_u32.to_be_bytes());
        bytes[16..20].copy_from_slice(b"RGB ");
        bytes[36..40].copy_from_slice(b"acsp");
        bytes[128..132].copy_from_slice(&1_u32.to_be_bytes());
        bytes[136..140].copy_from_slice(&144_u32.to_be_bytes());
        bytes[140..144].copy_from_slice(&8_u32.to_be_bytes());
        assert!(is_rgb_icc_payload(&bytes));
        for length in 0..bytes.len() {
            assert!(!is_rgb_icc_payload(&bytes[..length]));
        }
        bytes[16..20].copy_from_slice(b"CMYK");
        assert!(!is_rgb_icc_payload(&bytes));
        bytes[16..20].copy_from_slice(b"RGB ");
        bytes[140..144].copy_from_slice(&9_u32.to_be_bytes());
        assert!(!is_rgb_icc_payload(&bytes));
        bytes[128..132].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(!is_rgb_icc_payload(&bytes));
    }
}
