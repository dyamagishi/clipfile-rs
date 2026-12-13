//! Creates raster documents from PNG files, using clip-file-compatible metadata.
use clipfile::{Limits, RasterDocumentBuilder, RasterImage, RasterLayerOptions};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

const USAGE: &str = "usage: cargo run --features build --example build_raster -- <input.png|directory> <new-output.clip> [--canvas-size auto|WIDTHxHEIGHT] [--metadata metadata.json] [--preview preview.png] [--order name|natural] [--pattern '*.png']";
type AnyError = Box<dyn std::error::Error>;

struct Input {
    path: PathBuf,
    offset: (i32, i32),
    opacity: u16,
    folder: Option<i64>,
}

fn pair(value: &Value) -> Result<(i32, i32), AnyError> {
    let values = value.as_array().ok_or("expected a two-integer array")?;
    if values.len() != 2 {
        return Err("expected a two-integer array".into());
    }
    Ok((
        i32::try_from(values[0].as_i64().ok_or("expected an integer")?)?,
        i32::try_from(values[1].as_i64().ok_or("expected an integer")?)?,
    ))
}
fn opacity(value: &Value) -> Result<u16, AnyError> {
    let value = value.get("source_opacity").or_else(|| value.get("opacity"));
    let value = value
        .map(|value| value.as_u64().ok_or("opacity must be an integer"))
        .transpose()?
        .unwrap_or(256);
    if value > 256 {
        return Err("opacity must be in 0..=256".into());
    }
    Ok(value as u16)
}
fn folder_chain(id: i64, folders: &BTreeMap<i64, Value>) -> Result<Vec<i64>, AnyError> {
    let mut chain = Vec::new();
    let mut current = Some(id);
    while let Some(id) = current {
        if chain.contains(&id) {
            return Err("folder parent cycle".into());
        }
        chain.push(id);
        let folder = folders.get(&id).ok_or("missing folder")?;
        current = folder
            .get("parent_id")
            .filter(|value| !value.is_null())
            .map(|value| value.as_i64().ok_or("invalid parent id"))
            .transpose()?;
    }
    chain.reverse();
    Ok(chain)
}
fn slug(folder: &Value) -> String {
    if let Some(slug) = folder.get("slug").and_then(Value::as_str) {
        return slug.to_owned();
    }
    let name = folder
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("folder");
    let mut slug = String::new();
    for character in name.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character);
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let slug = slug.trim_matches('_');
    if slug.is_empty() {
        "folder".to_owned()
    } else {
        slug.to_owned()
    }
}
fn load(path: &Path) -> Result<RasterImage, AnyError> {
    let mut reader = image::ImageReader::open(path)?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(Limits::default().max_raster_bytes());
    limits.max_image_width = Some(Limits::default().max_canvas_dimension());
    limits.max_image_height = Some(Limits::default().max_canvas_dimension());
    reader.limits(limits);
    Ok(RasterImage::try_from_dynamic_image(
        image::DynamicImage::ImageRgba8(reader.decode()?.into_rgba8()),
    )?)
}
fn natural_key(value: &str) -> Vec<(u8, String)> {
    let mut parts = Vec::new();
    let mut digits = false;
    let mut part = String::new();
    for character in value.to_lowercase().chars() {
        if !part.is_empty() && character.is_ascii_digit() != digits {
            parts.push(sort_part(&part, digits));
            part.clear();
        }
        digits = character.is_ascii_digit();
        part.push(character);
    }
    if !part.is_empty() {
        parts.push(sort_part(&part, digits));
    }
    parts
}
fn sort_part(part: &str, digits: bool) -> (u8, String) {
    if digits {
        let trimmed = part.trim_start_matches('0');
        (0, format!("{:020}:{trimmed}", trimmed.len()))
    } else {
        (1, part.to_owned())
    }
}

fn main() -> Result<(), AnyError> {
    run(env::args_os().skip(1))
}

fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<(), AnyError> {
    let mut args = args.into_iter();
    let source = PathBuf::from(args.next().ok_or(USAGE)?);
    let output = PathBuf::from(args.next().ok_or(USAGE)?);
    let mut canvas = None;
    let mut metadata = None;
    let mut preview = None;
    let mut order = "name".to_owned();
    let mut pattern = "*.png".to_owned();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(USAGE)?;
        match flag.to_str().ok_or(USAGE)? {
            "--canvas-size" => {
                let text = value.to_str().ok_or(USAGE)?;
                if text != "auto" {
                    let (w, h) = text.split_once('x').ok_or(USAGE)?;
                    canvas = Some((w.parse::<u32>()?, h.parse::<u32>()?));
                }
            }
            "--metadata" => metadata = Some(PathBuf::from(value)),
            "--preview" => preview = Some(PathBuf::from(value)),
            "--order" => order = value.to_str().ok_or(USAGE)?.to_owned(),
            "--pattern" => pattern = value.to_str().ok_or(USAGE)?.to_owned(),
            _ => return Err(USAGE.into()),
        }
    }
    if order != "name" && order != "natural" {
        return Err("order must be name or natural".into());
    }
    let mut folders = BTreeMap::new();
    let mut inputs = Vec::new();
    let metadata = metadata.or_else(|| {
        source
            .is_dir()
            .then(|| source.join("metadata.json"))
            .filter(|path| path.is_file())
    });
    if source.is_file() {
        inputs.push(Input {
            path: source.clone(),
            offset: (0, 0),
            opacity: 256,
            folder: None,
        });
    } else if let Some(path) = metadata {
        let metadata: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let upper = metadata.get("CANVAS_SIZE").map(pair).transpose()?;
        let lower = metadata.get("canvas_size").map(pair).transpose()?;
        if upper.is_some() && lower.is_some() && upper != lower {
            return Err("canvas size metadata keys disagree".into());
        }
        if canvas.is_none() {
            let (w, h) = upper.or(lower).unwrap_or((1024, 768));
            canvas = Some((u32::try_from(w)?, u32::try_from(h)?));
        }
        let entries: Vec<(String, Value)> = if metadata.get("version") == Some(&Value::from(2)) {
            if let Some(raw) = metadata.get("folders") {
                for folder in raw.as_array().ok_or("folders must be an array")? {
                    let id = folder
                        .get("id")
                        .and_then(Value::as_i64)
                        .filter(|id| *id > 0)
                        .ok_or("invalid folder id")?;
                    if folders.insert(id, folder.clone()).is_some() {
                        return Err("duplicate folder id".into());
                    }
                }
            }
            metadata
                .get("layers")
                .and_then(Value::as_array)
                .ok_or("missing layers array")?
                .iter()
                .map(|value| {
                    Ok((
                        value
                            .get("file")
                            .and_then(Value::as_str)
                            .ok_or("missing layer file")?
                            .to_owned(),
                        value.clone(),
                    ))
                })
                .collect::<Result<_, AnyError>>()?
        } else {
            if metadata.get("version").is_some() {
                return Err("unsupported metadata version".into());
            }
            metadata
                .as_object()
                .ok_or("metadata must be an object")?
                .iter()
                .filter(|(key, _)| key.as_str() != "CANVAS_SIZE" && key.as_str() != "canvas_size")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        };
        for id in folders.keys() {
            folder_chain(*id, &folders)?;
            opacity(&folders[id])?;
        }
        for (file, info) in entries {
            let folder = info
                .get("folder_id")
                .filter(|value| !value.is_null())
                .map(|value| value.as_i64().ok_or("invalid folder id"))
                .transpose()?;
            let mut path = source.clone();
            if let Some(id) = folder {
                for id in folder_chain(id, &folders)? {
                    path.push(slug(&folders[&id]));
                }
            }
            path.push(file);
            if let Some(size) = info.get("size") {
                let expected = pair(size)?;
                let actual = image::image_dimensions(&path)?;
                if (i64::from(expected.0), i64::from(expected.1))
                    != (i64::from(actual.0), i64::from(actual.1))
                {
                    return Err("metadata image size mismatch".into());
                }
            }
            inputs.push(Input {
                path,
                offset: pair(info.get("offset").ok_or("missing offset")?)?,
                opacity: opacity(&info)?,
                folder,
            });
        }
    } else {
        let mut paths = glob::glob(source.join(&pattern).to_str().ok_or("non-UTF8 glob path")?)?
            .collect::<Result<Vec<_>, _>>()?;
        paths.retain(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        });
        paths.sort_by_key(|path| {
            if order == "natural" {
                natural_key(&path.file_name().unwrap_or_default().to_string_lossy())
            } else {
                vec![(
                    1,
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_lowercase(),
                )]
            }
        });
        inputs = paths
            .into_iter()
            .map(|path| Input {
                path,
                offset: (0, 0),
                opacity: 256,
                folder: None,
            })
            .collect();
    }
    if inputs.is_empty() {
        return Err("no PNG inputs".into());
    }
    let images = inputs
        .iter()
        .map(|input| load(&input.path))
        .collect::<Result<Vec<_>, _>>()?;
    let (width, height) = canvas.unwrap_or((
        images.iter().map(RasterImage::width).max().unwrap(),
        images.iter().map(RasterImage::height).max().unwrap(),
    ));
    let mut builder = RasterDocumentBuilder::new(width, height, Limits::default())?;
    let mut folder_ids = BTreeMap::new();
    for (input, image) in inputs.iter().zip(images) {
        if let Some(id) = input.folder {
            let mut parent = None;
            for id in folder_chain(id, &folders)? {
                if let std::collections::btree_map::Entry::Vacant(entry) = folder_ids.entry(id) {
                    entry.insert(
                        builder.add_folder(
                            folders[&id]
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("folder"),
                            parent,
                            opacity(&folders[&id])?,
                        )?,
                    );
                }
                parent = Some(folder_ids[&id]);
            }
        }
        let mut options = RasterLayerOptions::new(if source.is_file() {
            "layer_01".to_owned()
        } else {
            input
                .path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        options.offset = input.offset;
        options.opacity = input.opacity;
        options.parent = input.folder.map(|id| folder_ids[&id]);
        builder.add_layer(image, options)?;
    }
    if let Some(preview) = preview {
        builder.set_preview(load(&preview)?)?;
    }
    builder.write_to_path(&output)?;
    println!(
        "wrote {}x{} document with {} raster layers: {}",
        width,
        height,
        inputs.len(),
        output.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clipfile::{ClipFile, Document};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = env::temp_dir().join(format!(
                "clipfile-cli-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn png(&self, name: &str, width: u32, height: u32, color: [u8; 4]) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            image::RgbaImage::from_pixel(width, height, image::Rgba(color))
                .save(path)
                .unwrap();
        }
        fn build(
            &self,
            source: &str,
            output: &str,
            options: &[&str],
        ) -> (ClipFile<std::fs::File>, Document) {
            let args = [
                self.0.join(source).into_os_string(),
                self.0.join(output).into_os_string(),
            ]
            .into_iter()
            .chain(options.iter().map(std::ffi::OsString::from));
            run(args).unwrap();
            let mut clip =
                ClipFile::open(std::fs::File::open(self.0.join(output)).unwrap()).unwrap();
            let document = clip.read_document().unwrap();
            (clip, document)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn names(document: &Document) -> Vec<&str> {
        document
            .layers()
            .iter()
            .skip(1)
            .map(|layer| layer.name().unwrap())
            .collect()
    }
    fn canvas(document: &Document) -> (f64, f64) {
        let canvas = &document.canvases()[0];
        (canvas.width(), canvas.height())
    }

    #[cfg(feature = "render")]
    fn assert_render(
        clip: &mut ClipFile<std::fs::File>,
        document: &Document,
        expected: &[[u8; 4]],
    ) {
        let result = clip
            .render_canvas(
                document.canvases()[0].id(),
                clipfile::RenderOptions::default(),
            )
            .unwrap();
        assert_eq!(
            (result.image.width() as f64, result.image.height() as f64),
            canvas(document)
        );
        assert_eq!(result.image.pixels(), expected.concat());
    }

    #[test]
    fn directory_discovery_respects_name_natural_and_glob_without_special_names() {
        let f = Fixture::new();
        for name in [
            "layer_tiles.png",
            "layer_grid.png",
            "combine.png",
            "c10.png",
            "c2.png",
            "c1.png",
        ] {
            f.png(name, 2, 3, [1, 2, 3, 255]);
        }
        let (_, d) = f.build(".", "name.clip", &[]);
        assert_eq!(
            names(&d),
            ["c1", "c10", "c2", "combine", "layer_grid", "layer_tiles"]
        );
        let (_, d) = f.build(".", "natural.clip", &["--order", "natural"]);
        assert_eq!(
            names(&d),
            ["c1", "c2", "c10", "combine", "layer_grid", "layer_tiles"]
        );
        let (_, d) = f.build(".", "pattern.clip", &["--pattern", "c1*.png"]);
        assert_eq!(names(&d), ["c1", "c10"]);
    }

    #[test]
    fn single_mixed_dimensions_and_preview_override() {
        let f = Fixture::new();
        f.png("c2.png", 3, 2, [11, 22, 33, 255]);
        f.png("c10.png", 1, 3, [44, 55, 66, 128]);
        let (mut clip, d) = f.build("c2.png", "single.clip", &[]);
        assert_eq!(canvas(&d), (3.0, 2.0));
        assert_eq!(names(&d), ["layer_01"]);
        #[cfg(feature = "render")]
        assert_render(&mut clip, &d, &[[11, 22, 33, 255]; 6]);
        let db = clip.open_database().unwrap();
        let source = db.layer_raster_source(d.layers()[1].id()).unwrap().unwrap();
        let decoded = clip.decode_raster(&db, &source).unwrap();
        assert_eq!(&decoded.pixels()[..4], &[11, 22, 33, 255]);
        #[allow(unused_mut, unused_variables)]
        let (mut clip, d) = f.build(".", "mixed.clip", &["--order", "natural"]);
        assert_eq!(canvas(&d), (3.0, 3.0));
        assert_eq!(names(&d), ["c2", "c10"]);
        // 不透明な下層11/22/33に上層44/55/66をalpha128/255で重ねる。
        // 各色は round((下層 * 127 + 上層 * 128) / 255) = 28/39/50。
        // 入力範囲外は透明白、上層だけの座標は入力RGBAを保持する。
        #[cfg(feature = "render")]
        assert_render(
            &mut clip,
            &d,
            &[
                [28, 39, 50, 255],
                [11, 22, 33, 255],
                [11, 22, 33, 255],
                [28, 39, 50, 255],
                [11, 22, 33, 255],
                [11, 22, 33, 255],
                [44, 55, 66, 128],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
            ],
        );
        f.png("preview.png", 2, 1, [70, 80, 90, 255]);
        let preview_path = f.0.join("preview.png");
        let (mut clip, d) = f.build(
            "c2.png",
            "preview.clip",
            &[
                "--canvas-size",
                "2x3",
                "--preview",
                preview_path.to_str().unwrap(),
            ],
        );
        assert_eq!(canvas(&d), (2.0, 3.0));
        #[cfg(feature = "render")]
        assert_render(
            &mut clip,
            &d,
            &[
                [11, 22, 33, 255],
                [11, 22, 33, 255],
                [11, 22, 33, 255],
                [11, 22, 33, 255],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
            ],
        );
        let preview = clip
            .open_database()
            .unwrap()
            .canvas_preview(d.canvases()[0].id(), Limits::default())
            .unwrap()
            .unwrap();
        let decoded = image::load_from_memory(preview.data())
            .unwrap()
            .into_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.into_raw(), [70, 80, 90, 255].repeat(2));
    }

    #[test]
    fn legacy_metadata_offsets_opacity_and_explicit_canvas() {
        let f = Fixture::new();
        f.png("a.png", 3, 2, [90, 60, 30, 128]);
        std::fs::write(f.0.join("metadata.json"), r#"{"CANVAS_SIZE":[3,3],"a.png":{"size":[3,2],"offset":[-2,1],"source_opacity":77,"opacity":200}}"#).unwrap();
        let (mut clip, d) = f.build(".", "metadata.clip", &[]);
        assert_eq!(canvas(&d), (3.0, 3.0));
        let db = clip.open_database().unwrap();
        let row: (i64, i64, i64) = db
            .connection()
            .query_row(
                "SELECT LayerOffsetX,LayerOffsetY,LayerOpacity FROM Layer WHERE LayerName='a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (-2, 1, 77));
        // alpha = floor(128 * 77 / 256) = 38。
        #[cfg(feature = "render")]
        assert_render(
            &mut clip,
            &d,
            &[
                [255, 255, 255, 0],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
                [90, 60, 30, 38],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
                [90, 60, 30, 38],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
            ],
        );
        #[allow(unused_mut, unused_variables)]
        let (mut clip, d) = f.build(".", "explicit.clip", &["--canvas-size", "2x2"]);
        assert_eq!(canvas(&d), (2.0, 2.0));
        #[cfg(feature = "render")]
        assert_render(
            &mut clip,
            &d,
            &[
                [255, 255, 255, 0],
                [255, 255, 255, 0],
                [90, 60, 30, 38],
                [255, 255, 255, 0],
            ],
        );
    }

    #[test]
    fn nested_metadata_folder_paths_and_links() {
        let f = Fixture::new();
        f.png("outer/inner/a.png", 2, 2, [10, 20, 30, 255]);
        std::fs::write(f.0.join("metadata.json"), r#"{"version":2,"canvas_size":[3,2],"folders":[{"id":1,"name":"Outer","slug":"outer","opacity":128},{"id":2,"name":"Inner","slug":"inner","parent_id":1}],"layers":[{"file":"a.png","folder_id":2,"offset":[1,-1],"opacity":154}]}"#).unwrap();
        #[allow(unused_mut, unused_variables)]
        let (mut clip, d) = f.build(".", "nested.clip", &[]);
        assert_eq!(canvas(&d), (3.0, 2.0));
        // alpha = floor(floor(255 * 154 / 256) * 128 / 256) = 76。
        #[cfg(feature = "render")]
        assert_render(
            &mut clip,
            &d,
            &[
                [255, 255, 255, 0],
                [10, 20, 30, 76],
                [10, 20, 30, 76],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
                [255, 255, 255, 0],
            ],
        );
        assert_eq!(names(&d), ["Outer", "Inner", "a"]);
        let layers = d.layers();
        for pair in layers.windows(2) {
            assert_eq!(pair[0].first_child_id(), Some(pair[1].id()));
        }
        assert_eq!(layers[1].opacity_fraction(), 0.5);
        assert_eq!(layers[3].opacity_fraction(), 154.0 / 256.0);
    }
}
