#![cfg(all(feature = "build", feature = "render"))]

use std::io::Cursor;

use clipfile::{
    ClipFile, Error, Limits, PixelFormat, RasterDocumentBuilder, RasterImage, RasterLayerOptions,
    RenderOptions,
};

fn image(width: u32, height: u32, pixels: &[u8]) -> RasterImage {
    RasterImage::from_pixels(width, height, PixelFormat::Rgba8, pixels.to_vec()).unwrap()
}

fn open(builder: &RasterDocumentBuilder) -> ClipFile<Cursor<Vec<u8>>> {
    ClipFile::open(Cursor::new(builder.build().unwrap())).unwrap()
}

#[test]
fn positioned_layers_clip_at_canvas_edges_and_preserve_transparent_background() {
    let mut builder = RasterDocumentBuilder::new(3, 2, Limits::default()).unwrap();
    let mut options = RasterLayerOptions::new("negative offset");
    options.offset = (-1, 0);
    builder
        .add_layer(image(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]), options)
        .unwrap();
    let mut options = RasterLayerOptions::new("positive offset");
    options.offset = (2, 1);
    builder
        .add_layer(image(2, 1, &[0, 0, 255, 255, 255, 0, 0, 255]), options)
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    assert_eq!((result.image.width(), result.image.height()), (3, 2));
    assert_eq!(
        result.image.pixels(),
        &[
            0, 255, 0, 255, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0,
            0, 0, 255, 255,
        ]
    );
    assert_eq!(result.report.canvas_id, 2);
    assert_eq!(result.report.rendered_layers, 2);
}

#[test]
fn insertion_order_and_source_alpha_are_composited_over_opaque_layer() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    builder
        .add_layer(
            image(1, 1, &[255, 0, 0, 255]),
            RasterLayerOptions::new("bottom"),
        )
        .unwrap();
    builder
        .add_layer(
            image(1, 1, &[0, 0, 255, 128]),
            RasterLayerOptions::new("top"),
        )
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    assert_eq!(result.image.pixels(), &[127, 0, 128, 255]);
    assert_eq!(result.report.rendered_layers, 2);
}

#[test]
fn layer_opacity_and_source_alpha_both_affect_output_alpha() {
    let mut builder = RasterDocumentBuilder::new(2, 1, Limits::default()).unwrap();
    let mut options = RasterLayerOptions::new("half opacity");
    options.opacity = 128;
    builder
        .add_layer(image(2, 1, &[240, 80, 20, 255, 40, 120, 200, 128]), options)
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    assert_eq!(result.image.pixels(), &[240, 80, 20, 127, 40, 120, 200, 64]);
}

#[test]
fn nested_folder_opacity_applies_to_the_completed_group() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let outer = builder.add_folder("half opacity group", None, 128).unwrap();
    let inner = builder.add_folder("nested", Some(outer), 256).unwrap();
    let mut options = RasterLayerOptions::new("bottom");
    options.parent = Some(inner);
    builder
        .add_layer(image(1, 1, &[255, 0, 0, 255]), options.clone())
        .unwrap();
    builder
        .add_layer(image(1, 1, &[0, 0, 255, 255]), options)
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    // Applying opacity independently to both children would leave red visible.
    assert_eq!(result.image.pixels(), &[0, 0, 255, 127]);
    assert_eq!(result.report.rendered_layers, 2);
}

#[test]
fn empty_canvas_is_transparent_even_with_an_explicit_opaque_preview() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    builder
        .set_preview(image(1, 1, &[255, 0, 255, 255]))
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    assert_eq!(result.image.pixels(), &[255, 255, 255, 0]);
    assert_eq!(result.report.rendered_layers, 0);
    assert_eq!(result.report.peak_pixel_bytes, 4);
}

#[test]
fn unknown_canvas_and_working_budget_return_specific_diagnostics() {
    let builder = RasterDocumentBuilder::new(3, 2, Limits::default()).unwrap();
    let mut clip = open(&builder);
    assert!(matches!(clip.render_canvas(99, RenderOptions::default()),
        Err(Error::UnsupportedRender { layer_id: None, reason }) if reason == "canvas 99 does not exist"));
    let options = RenderOptions {
        max_working_bytes: 23,
        ..RenderOptions::default()
    };
    assert!(matches!(
        clip.render_canvas(2, options),
        Err(Error::LimitExceeded {
            resource: "render working pixel bytes",
            value: 24,
            limit: 23
        })
    ));
    let result = clip
        .render_canvas(
            2,
            RenderOptions {
                max_working_bytes: 24,
                ..options
            },
        )
        .unwrap();
    assert_eq!(
        result.image.pixels(),
        &[
            255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255,
            0, 255, 255, 255, 0
        ]
    );
}

#[test]
fn nested_group_depth_and_hard_depth_option_are_rejected() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let folder = builder.add_folder("folder", None, 256).unwrap();
    let mut options = RasterLayerOptions::new("child");
    options.parent = Some(folder);
    builder
        .add_layer(image(1, 1, &[20, 40, 60, 255]), options)
        .unwrap();
    let mut clip = open(&builder);
    assert!(matches!(
        clip.render_canvas(
            2,
            RenderOptions {
                max_group_depth: 0,
                ..RenderOptions::default()
            }
        ),
        Err(Error::LimitExceeded {
            resource: "render group depth",
            value: 1,
            limit: 0
        })
    ));
    assert!(
        matches!(clip.render_canvas(2, RenderOptions { max_group_depth: 129, ..RenderOptions::default() }),
        Err(Error::UnsupportedRender { layer_id: None, reason }) if reason.contains("hard limit of 128"))
    );
}

// Mutate only metadata through the public writer; cache pixels still originate
// in the builder and expected pixels below are independent literal values.
fn rewritten(builder: &RasterDocumentBuilder, sql: &str) -> ClipFile<Cursor<Vec<u8>>> {
    let mut clip = open(builder);
    let mut writer = clip.writer().unwrap();
    writer
        .database_mut()
        .connection_mut()
        .execute_batch(sql)
        .unwrap();
    let mut bytes = Vec::new();
    writer.write_to(&mut bytes).unwrap();
    ClipFile::open(Cursor::new(bytes)).unwrap()
}

#[test]
fn clipping_uses_the_base_alpha_and_preserves_transparent_regions() {
    let mut builder = RasterDocumentBuilder::new(2, 1, Limits::default()).unwrap();
    builder
        .add_layer(
            image(2, 1, &[255, 0, 0, 255, 0, 0, 0, 0]),
            RasterLayerOptions::new("base"),
        )
        .unwrap();
    let top = builder
        .add_layer(
            image(2, 1, &[0, 0, 255, 255, 0, 0, 255, 255]),
            RasterLayerOptions::new("clipped"),
        )
        .unwrap();
    let mut clip = rewritten(
        &builder,
        &format!("UPDATE Layer SET LayerClip=1 WHERE MainId={top}"),
    );
    let result = clip.render_canvas(2, RenderOptions::default()).unwrap();
    assert_eq!(result.image.pixels(), &[0, 0, 255, 255, 255, 255, 255, 0]);
    assert_eq!(result.report.rendered_layers, 2);
}

#[test]
fn hidden_folder_does_not_suppress_unknown_state_diagnostics() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let folder = builder.add_folder("hidden", None, 256).unwrap();
    let mut options = RasterLayerOptions::new("unsupported child");
    options.parent = Some(folder);
    let child = builder
        .add_layer(image(1, 1, &[20, 40, 60, 255]), options)
        .unwrap();
    let mut clip = rewritten(
        &builder,
        &format!(
            "UPDATE Layer SET LayerVisibility=0 WHERE MainId={folder}; UPDATE Layer SET LayerComposite=999 WHERE MainId={child}"
        ),
    );
    assert!(matches!(clip.render_canvas(2, RenderOptions::default()),
        Err(Error::UnsupportedRender { layer_id: Some(id), reason }) if id == child && reason == "unknown blend mode 999"));
}

#[test]
fn clipping_without_a_base_has_a_layer_specific_error() {
    let mut builder = RasterDocumentBuilder::new(1, 1, Limits::default()).unwrap();
    let child = builder
        .add_layer(
            image(1, 1, &[20, 40, 60, 255]),
            RasterLayerOptions::new("orphan clip"),
        )
        .unwrap();
    let mut clip = rewritten(
        &builder,
        &format!("UPDATE Layer SET LayerClip=1 WHERE MainId={child}"),
    );
    assert!(matches!(clip.render_canvas(2, RenderOptions::default()),
        Err(Error::UnsupportedRender { layer_id: Some(id), reason }) if id == child && reason == "clipping has no preceding base in this folder"));
}

#[test]
fn negative_vertical_offset_clips_source_rows() {
    let mut builder = RasterDocumentBuilder::new(2, 2, Limits::default()).unwrap();
    let mut options = RasterLayerOptions::new("negative both axes");
    options.offset = (-1, -1);
    builder
        .add_layer(
            image(
                2,
                2,
                &[
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
                ],
            ),
            options,
        )
        .unwrap();
    let result = open(&builder)
        .render_canvas(2, RenderOptions::default())
        .unwrap();
    assert_eq!(
        result.image.pixels(),
        &[
            255, 255, 0, 255, 255, 255, 255, 0, 255, 255, 255, 0, 255, 255, 255, 0,
        ]
    );
}
