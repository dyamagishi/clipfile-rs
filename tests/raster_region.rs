#![cfg(feature = "build")]
use clipfile::{
    ClipFile, Error, Limits, PixelFormat, RasterDocumentBuilder, RasterImage, RasterLayerOptions,
    RasterRegion,
};
use std::io::Cursor;
fn fixture() -> (
    ClipFile<Cursor<Vec<u8>>>,
    clipfile::Database,
    clipfile::RasterSource,
) {
    let mut b = RasterDocumentBuilder::new(513, 2, Limits::default()).unwrap();
    let mut pixels = vec![0; 513 * 2 * 4];
    for y in 0..2 {
        for x in 0..513 {
            pixels[(y * 513 + x) * 4..(y * 513 + x + 1) * 4].copy_from_slice(&[
                x as u8,
                y as u8,
                17,
                if x == 512 { 0 } else { 255 },
            ]);
        }
    }
    let id = b
        .add_layer(
            RasterImage::from_pixels(513, 2, PixelFormat::Rgba8, pixels).unwrap(),
            RasterLayerOptions::new("test"),
        )
        .unwrap();
    let mut f = ClipFile::open(Cursor::new(b.build().unwrap())).unwrap();
    let db = f.open_database().unwrap();
    let src = db.layer_raster_source(id).unwrap().unwrap();
    (f, db, src)
}
#[test]
fn region_preserves_boundary_pixels_and_alpha() {
    let (mut f, db, s) = fixture();
    let r = f
        .decode_raster_region(
            &db,
            &s,
            RasterRegion {
                level_width: 513,
                level_height: 2,
                x: 511,
                y: 1,
                width: 2,
                height: 1,
            },
            2_000_000,
            || false,
        )
        .unwrap();
    assert_eq!(r.pixels(), &[255, 1, 17, 255, 255, 255, 255, 0]);
}
#[test]
fn reduced_region_samples_original_coordinates() {
    let (mut f, db, s) = fixture();
    let r = f
        .decode_raster_region(
            &db,
            &s,
            RasterRegion {
                level_width: 3,
                level_height: 1,
                x: 1,
                y: 0,
                width: 2,
                height: 1,
            },
            2_000_000,
            || false,
        )
        .unwrap();
    assert_eq!(r.pixels(), &[171, 0, 17, 255, 86, 0, 17, 255]);
}
#[test]
fn region_rejects_budget_bounds_and_cancellation() {
    let (mut f, db, s) = fixture();
    let mut r = RasterRegion {
        level_width: 513,
        level_height: 2,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    assert!(matches!(
        f.decode_raster_region(&db, &s, r, 1, || false),
        Err(Error::LimitExceeded { .. })
    ));
    assert!(matches!(
        f.decode_raster_region(&db, &s, r, 2_000_000, || true),
        Err(Error::Cancelled)
    ));
    r.x = 513;
    assert!(matches!(
        f.decode_raster_region(&db, &s, r, 2_000_000, || false),
        Err(Error::InvalidRaster { .. })
    ));
}
#[test]
fn regions_match_full_raster_at_edges_and_across_tiles() {
    let (mut f, db, s) = fixture();
    let full = f.decode_raster(&db, &s).unwrap();
    for (x, y, w, h) in [(0, 0, 3, 2), (255, 0, 4, 2), (512, 0, 1, 2)] {
        let r = f
            .decode_raster_region(
                &db,
                &s,
                RasterRegion {
                    level_width: 513,
                    level_height: 2,
                    x,
                    y,
                    width: w,
                    height: h,
                },
                2_000_000,
                || false,
            )
            .unwrap();
        let mut expected = Vec::new();
        for row in y..y + h {
            let start = ((row * 513 + x) * 4) as usize;
            expected.extend_from_slice(&full.pixels()[start..start + (w * 4) as usize]);
        }
        assert_eq!(r.pixels(), expected);
    }
}
#[test]
fn cancellation_during_tile_decode_stops_work() {
    let (mut f, db, s) = fixture();
    let mut polls = 0;
    let result = f.decode_raster_region(
        &db,
        &s,
        RasterRegion {
            level_width: 513,
            level_height: 2,
            x: 0,
            y: 0,
            width: 513,
            height: 2,
        },
        2_000_000,
        || {
            polls += 1;
            polls == 4
        },
    );
    assert!(matches!(result, Err(Error::Cancelled)));
}
#[test]
fn unsampled_corrupt_tile_is_not_decompressed() {
    let (mut f, db, s) = fixture();
    let rec = db
        .external_chunk(s.external_identifier().unwrap())
        .unwrap()
        .unwrap();
    let chunk = f
        .chunks()
        .map(Result::unwrap)
        .find(|c| c.offset() == rec.offset())
        .unwrap();
    let obj = f.inspect_external_chunk(&chunk).unwrap();
    let blocks = f.read_block_data(&obj).unwrap();
    let offset = blocks.blocks()[1].payload().unwrap().offset();
    let mut raw = f.into_inner().into_inner();
    raw[offset as usize] = 0;
    let mut f = ClipFile::open(Cursor::new(raw)).unwrap();
    let r = RasterRegion {
        level_width: 513,
        level_height: 2,
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    assert_eq!(
        f.decode_raster_region(&db, &s, r, 2_000_000, || false)
            .unwrap()
            .pixels(),
        &[0, 0, 17, 255]
    );
    assert!(f.decode_raster(&db, &s).is_err());
}

#[test]
fn builder_saves_full_resolution_root_cache() {
    let (mut f, db, _) = fixture();
    let root = db.layer_raster_source(2).unwrap().unwrap();
    let full = f.decode_raster(&db, &root).unwrap();
    assert!(
        full.data_state().is_present(),
        "saved root external cache is missing"
    );
    assert_eq!(&full.pixels()[..4], &[0, 0, 17, 255]);
    let r = f
        .decode_raster_region(
            &db,
            &root,
            RasterRegion {
                level_width: 513,
                level_height: 2,
                x: 511,
                y: 1,
                width: 2,
                height: 1,
            },
            2_000_000,
            || false,
        )
        .unwrap();
    assert!(r.data_state().is_present());
    assert_eq!(r.pixels(), &[255, 1, 17, 255, 255, 255, 255, 0]);
}
