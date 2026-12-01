#![cfg(feature = "xdts")]

use std::io::{Cursor, Write};

use clipfile::{ClipFile, Error};
use flate2::{Compression, write::ZlibEncoder};
use rusqlite::{Connection, MAIN_DB, params};
use serde_json::{Value, json};

fn mixer(keys: &[(f32, &str)], start: f64, end: f64) -> Vec<u8> {
    let mut bytes = b"cmt 0100binc\0\0\0\0".to_vec();
    let types = [
        "FCurve",
        "Type",
        "ImageCelName",
        "Frame",
        "Single[]",
        "Value",
        "Tag",
        "String[]",
    ];
    let count = keys.len() as u32;
    bytes.extend_from_slice(&(types.len() as u32 + count).to_le_bytes());
    for value in types.into_iter().chain(keys.iter().map(|(_, name)| *name)) {
        bytes.push(value.len() as u8);
        bytes.extend_from_slice(value.as_bytes());
    }
    let frame_values = keys.iter().map(|(frame, _)| frame.to_bits());
    let cel_values = (0..count).map(|index| (index as f32).to_bits());
    let tag_values = 8..8 + count;
    for word in [0_u32, 0, 1, 1, 2, 3]
        .into_iter()
        .chain([3, 4, count].into_iter().chain(frame_values).chain([0, 0]))
        .chain([5, 4, count].into_iter().chain(cel_values).chain([0, 0]))
        .chain([6, 7, count].into_iter().chain(tag_values).chain([0, 0]))
    {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    for (field, ticks) in [(36_u32, start), (37, end)] {
        for word in [field, 8, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        let v = ticks.to_le_bytes();
        bytes.extend_from_slice(&[v[0], v[5], v[6], v[7], v[1], v[2], v[3], v[4]]);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&bytes).unwrap();
    let compressed = encoder.finish().unwrap();
    let mut body = (compressed.len() as u32).to_le_bytes().to_vec();
    body.extend_from_slice(&compressed);
    body
}

fn push_chunk(bytes: &mut Vec<u8>, tag: &[u8; 8], payload: &[u8]) {
    bytes.extend_from_slice(tag);
    bytes.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    bytes.extend_from_slice(payload);
}

fn synthetic_clip() -> ClipFile<Cursor<Vec<u8>>> {
    let mut database = Connection::open_in_memory().unwrap();
    database.execute_batch(
        "CREATE TABLE TimeLine (MainId, BankId, TimeLineName, FrameRate, StartFrame, EndFrame, FirstTrack);
         INSERT INTO TimeLine VALUES (3, 1, '予備', 24, 0, 5, 24), (7, 1, '架空のカット', 24, -4, 48, 20);
         CREATE TABLE AnimationCutBank (MainId, FirstTimeLine, Enable);
         INSERT INTO AnimationCutBank VALUES (1, 7, 1);
         CREATE TABLE Layer (
             MainId, LayerName, LayerFolder, AnimationFolder, LayerFirstChildIndex,
             LayerNextIndex, LayerVisibility, Camera2DOriginalFrameCenterX,
             Camera2DOriginalFrameCenterY, LayerUuid
         );
         INSERT INTO Layer VALUES
             (1, 'root', 1, 0, 2, 0, 1, NULL, NULL, NULL),
             (2, '主線', 1, 1, 3, 4, 1, NULL, NULL, NULL),
             (3, 'A', 0, 0, 0, 0, 1, NULL, NULL, NULL),
             (4, 'dialogue', 1, 0, 5, 7, 1, NULL, NULL, NULL),
             (5, 'セリフ', 1, 1, 6, 0, 1, NULL, NULL, NULL),
             (6, '声', 0, 0, 0, 0, 1, NULL, NULL, NULL),
             (7, '表紙', 1, 1, 8, 9, 1, NULL, NULL, NULL),
             (8, '表紙1', 0, 0, 0, 0, 1, NULL, NULL, NULL),
             (9, 'カメラ', 1, 0, 0, 10, 1, 40, 20, NULL),
             (10, '空フォルダー', 1, 1, 0, 0, 1, NULL, NULL, NULL);
         UPDATE Layer SET LayerUuid = printf('%032x', MainId);
         CREATE TABLE Track (
             MainId, BankId, TrackKind, TrackActionMixer, LayerUuidWithTrack,
             TrackNextIndex, TrackValueMap
         );
         INSERT INTO Track VALUES
             (20, 1, 2000, NULL, printf('%032x', 2), 21, NULL),
             (21, 1, 2000, NULL, printf('%032x', 5), 22, NULL),
             (22, 1, 2000, NULL, printf('%032x', 7), 23, NULL),
             (23, 1, 2005, NULL, printf('%032x', 9), 0, NULL),
             (24, 1, 2000, NULL, printf('%032x', 10), 0, NULL);
         CREATE TABLE TimeLineLabel (ItemId, TrackId, LabelFrame, LabelType, LabelLength, LabelName);
         INSERT INTO TimeLineLabel VALUES (7, 20, 24, 2, NULL, NULL), (7, 23, 9, 3, 2, 'PAN');
         CREATE TABLE Canvas (CropFrameInnerWidth, CropFrameInnerHeight);
         INSERT INTO Canvas VALUES (100, 60);
         CREATE TABLE ExternalChunk (ExternalID, Offset);
         ",
    ).unwrap();

    let speech = "[案内役]ここからテストを始めます";
    let mut value_map = Vec::new();
    for word in [8_u32, 1, 0, "ImageCelName".len() as u32] {
        value_map.extend_from_slice(&word.to_be_bytes());
    }
    for unit in "ImageCelName".encode_utf16() {
        value_map.extend_from_slice(&unit.to_be_bytes());
    }
    value_map.extend_from_slice(&(speech.encode_utf16().count() as u32).to_be_bytes());
    for unit in speech.encode_utf16() {
        value_map.extend_from_slice(&unit.to_be_bytes());
    }
    value_map.extend_from_slice(&2_u32.to_be_bytes());
    value_map.extend_from_slice(&0_u32.to_be_bytes());
    let record_size = (value_map.len() - 8) as u32;
    value_map[8..12].copy_from_slice(&record_size.to_be_bytes());
    database
        .execute(
            "UPDATE Track SET TrackValueMap = ?1 WHERE MainId = 21",
            [value_map],
        )
        .unwrap();

    let mut bytes = b"CSFCHUNK".to_vec();
    bytes.extend_from_slice(&0_u64.to_be_bytes());
    bytes.extend_from_slice(&24_u64.to_be_bytes());
    let mut header = Vec::new();
    header.extend_from_slice(&256_u64.to_be_bytes());
    header.extend_from_slice(&0_u64.to_be_bytes());
    header.extend_from_slice(&16_u64.to_be_bytes());
    header.extend_from_slice(&[0; 16]);
    push_chunk(&mut bytes, b"CHNKHead", &header);
    for (id, identifier, data) in [
        (
            20,
            "extrnlid00000000000000000000000000000020",
            mixer(&[(0.0, "A"), (60.0, "B")], 0.0, 120.0),
        ),
        (
            21,
            "extrnlid00000000000000000000000000000021",
            mixer(&[(0.0, speech)], 15.0, 30.0),
        ),
        (
            22,
            "extrnlid00000000000000000000000000000022",
            mixer(&[(0.0, "表紙1")], 0.0, 5.0),
        ),
    ] {
        database
            .execute(
                "INSERT INTO ExternalChunk VALUES (?1, ?2)",
                params![identifier, bytes.len() as i64],
            )
            .unwrap();
        database
            .execute(
                "UPDATE Track SET TrackActionMixer = ?1 WHERE MainId = ?2",
                params![identifier, id],
            )
            .unwrap();
        let mut external = (identifier.len() as u64).to_be_bytes().to_vec();
        external.extend_from_slice(identifier.as_bytes());
        external.extend_from_slice(&(data.len() as u64).to_be_bytes());
        external.extend_from_slice(&data);
        push_chunk(&mut bytes, b"CHNKExta", &external);
    }
    let sqlite_offset = bytes.len() as u64;
    push_chunk(
        &mut bytes,
        b"CHNKSQLi",
        &database.serialize(MAIN_DB).unwrap(),
    );
    push_chunk(&mut bytes, b"CHNKFoot", &[]);
    let length = bytes.len() as u64;
    bytes[8..16].copy_from_slice(&length.to_be_bytes());
    bytes[48..56].copy_from_slice(&sqlite_offset.to_be_bytes());
    ClipFile::open(Cursor::new(bytes)).unwrap()
}

fn parse_sheet(text: &str) -> Value {
    let (signature, json) = text.split_once('\n').unwrap();
    assert_eq!(signature, "exchangeDigitalTimeSheet Save Data");
    serde_json::from_str(json).unwrap()
}

fn frame(number: i64, values: &[&str]) -> Value {
    json!({ "data": [{"id": 0, "values": values}], "frame": number })
}

#[test]
fn exports_cel_timing_dialogue_and_camera_labels() {
    let sheet = parse_sheet(&synthetic_clip().generate_xdts(None).unwrap());
    assert_eq!(sheet["version"], 5);
    assert_eq!(sheet["header"], json!({"cut":"1","scene":"1"}));
    let table = &sheet["timeTables"][0];
    assert_eq!(table["duration"], 48);
    assert_eq!(table["name"], "架空のカット");
    assert_eq!(
        table["timeTableHeaders"],
        json!([
            {"fieldId": 0, "names": ["主線", "表紙"]},
            {"fieldId": 3, "names": ["セリフ"]},
            {"fieldId": 5, "names": ["カメラ"]}
        ])
    );
    let fields = &table["fields"];
    assert_eq!(fields[0]["fieldId"], 0);
    let cels = &fields[0]["tracks"];
    assert_eq!(cels[0]["trackNo"], 0);
    assert_eq!(
        cels[0]["frames"],
        json!([
            frame(0, &["A"]),
            frame(24, &["B"]),
            frame(24, &["SYMBOL_TICK_2"]),
            frame(48, &["SYMBOL_NULL_CELL"])
        ])
    );
    assert_eq!(cels[1]["trackNo"], 1);
    assert_eq!(
        cels[1]["frames"],
        json!([frame(-4, &["表紙1"]), frame(0, &["SYMBOL_NULL_CELL"])])
    );
    assert_eq!(fields[1]["fieldId"], 3);
    let dialogue = &fields[1]["tracks"][0];
    assert_eq!(dialogue["trackNo"], 0);
    let mut expected = vec![frame(6, &["案内役", "ここからテストを始めます"])];
    expected.extend((7..12).map(|number| frame(number, &["SYMBOL_HYPHEN"])));
    assert_eq!(dialogue["frames"], json!(expected));
    assert_eq!(fields[2]["fieldId"], 5);
    assert_eq!(
        fields[2]["tracks"][0]["frames"],
        json!([
            frame(9, &["PAN", "40.0", "20.0", "100.0", "0.0", "50.0", "30.0"]),
            frame(
                10,
                &[
                    "SYMBOL_HYPHEN",
                    "40.0",
                    "20.0",
                    "100.0",
                    "0.0",
                    "50.0",
                    "30.0"
                ]
            )
        ])
    );
}

#[test]
fn selects_explicit_main_id_and_rejects_an_unknown_id_before_writing() {
    let mut clip = synthetic_clip();
    let mut output = Vec::new();
    assert!(matches!(
        clip.write_xdts(Some(42), &mut output),
        Err(Error::InvalidAnimation { .. })
    ));
    assert!(output.is_empty());

    clip.write_xdts(Some(3), &mut output).unwrap();
    let sheet = parse_sheet(&String::from_utf8(output).unwrap());
    let table = &sheet["timeTables"][0];
    assert_eq!(table["name"], "予備");
    assert_eq!(table["duration"], 5);
    assert_eq!(table["fields"].as_array().unwrap().len(), 1);
    assert_eq!(
        table["fields"][0]["tracks"][3]["frames"],
        json!([frame(0, &["SYMBOL_NULL_CELL"])])
    );
}
