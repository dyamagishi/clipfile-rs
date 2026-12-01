use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek, Write},
};

use rusqlite::OptionalExtension;
use serde::Serialize;

use crate::{
    Animation, AnimationTrack, AnimationTrackValue, ClipFile, Database, Error, Limits, Result,
    Timeline,
};

const SIGNATURE: &str = "exchangeDigitalTimeSheet Save Data\n";
const NULL_CELL: &str = "SYMBOL_NULL_CELL";
const HYPHEN: &str = "SYMBOL_HYPHEN";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sheet<'a> {
    time_tables: [TimeTable<'a>; 1],
    version: u8,
    header: Header,
}

#[derive(Serialize)]
struct Header {
    cut: &'static str,
    scene: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TimeTable<'a> {
    duration: i64,
    fields: Vec<Field>,
    name: &'a str,
    time_table_headers: Vec<FieldHeader>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    tracks: Vec<Track>,
    field_id: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FieldHeader {
    names: Vec<String>,
    field_id: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    track_no: usize,
    frames: Vec<Frame>,
}

#[derive(Serialize)]
struct Frame {
    data: [FrameData; 1],
    frame: i64,
}

#[derive(Serialize)]
struct FrameData {
    id: u8,
    values: Vec<String>,
}

impl Frame {
    fn new(frame: i64, values: Vec<String>) -> Self {
        Self {
            data: [FrameData { id: 0, values }],
            frame,
        }
    }

    fn symbol(frame: i64, symbol: &str) -> Self {
        Self::new(frame, vec![symbol.to_owned()])
    }
}

struct Layer {
    name: String,
    first_child: Option<i64>,
    next: Option<i64>,
    branch: Option<i64>,
    animation_folder: bool,
    visible: bool,
}

struct Label {
    frame: i64,
    kind: i64,
    length: u64,
    name: String,
}

impl<R: Read + Seek> ClipFile<R> {
    /// Generates a UTF-8 XDTS v5 time sheet for the enabled timeline.
    ///
    /// An explicit `timeline_id` selects a `TimeLine.MainId`. Returns an error
    /// if the selected timeline does not exist.
    pub fn generate_xdts(&mut self, timeline_id: Option<i64>) -> Result<String> {
        let database = self.open_database()?;
        let limits = self.limits();
        let animation = self.read_animation_for_xdts(&database, timeline_id, limits)?;
        let table = time_table(&database, &animation, limits)?;
        let sheet = Sheet {
            time_tables: [table],
            version: 5,
            header: Header {
                cut: "1",
                scene: "1",
            },
        };
        let mut bytes = SIGNATURE.as_bytes().to_vec();
        sheet
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut bytes,
                XdtsFormatter,
            ))
            .map_err(|error| Error::InvalidAnimation {
                reason: error.to_string(),
            })?;
        String::from_utf8(bytes).map_err(|error| Error::InvalidAnimation {
            reason: error.to_string(),
        })
    }

    /// Writes the selected timeline as UTF-8 XDTS v5.
    pub fn write_xdts(&mut self, timeline_id: Option<i64>, mut output: impl Write) -> Result<()> {
        output.write_all(self.generate_xdts(timeline_id)?.as_bytes())?;
        Ok(())
    }
}

struct XdtsFormatter;

impl serde_json::ser::Formatter for XdtsFormatter {
    fn begin_array_value<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        writer.write_all(if first { b"\n" } else { b",\n" })
    }

    fn end_array<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b"\n]")
    }

    fn begin_object_key<W: Write + ?Sized>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        writer.write_all(if first { b"\n" } else { b",\n" })
    }

    fn end_object<W: Write + ?Sized>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b"\n}")
    }
}

fn time_table<'a>(
    database: &Database,
    animation: &'a Animation,
    limits: Limits,
) -> Result<TimeTable<'a>> {
    let timeline = animation.timeline();
    let start = display_frame(timeline.start_frame())?;
    let end = display_frame(timeline.end_frame())?;
    let (layers, layer_order) = load_layers(database, limits)?;
    let labels = load_labels(database, timeline.id(), limits)?;
    let mut cel_tracks = Vec::new();
    let mut sound_tracks = Vec::new();
    let mut camera_tracks = Vec::new();
    let mut frame_count = 0;
    let tracks_by_layer: BTreeMap<_, _> = animation
        .animation_tracks()
        .iter()
        .filter_map(|track| track.layer_id().map(|id| (id, track)))
        .collect();
    let image_track_layers: BTreeSet<_> = tracks_by_layer
        .iter()
        .filter_map(|(&id, track)| track.kind().is_image_cel().then_some(id))
        .collect();
    let legacy_audio = if start < 0 {
        dialogue_tracks(
            &layers,
            &layer_order,
            &tracks_by_layer,
            timeline,
            start,
            end,
        )?
    } else {
        BTreeMap::new()
    };
    for id in layer_order {
        let layer = &layers[&id];
        if !layer.animation_folder || !layer.visible {
            continue;
        }
        let track = tracks_by_layer.get(&id).copied();
        if start < 0 && !image_track_layers.is_empty() && !image_track_layers.contains(&id) {
            continue;
        }
        if start < 0
            && layer.branch.is_some_and(|branch| !layers[&branch].visible)
            && !legacy_audio.contains_key(&id)
        {
            continue;
        }
        if let Some(events) = legacy_audio.get(&id) {
            let mut frames = Vec::new();
            for &(left, right, name) in events {
                append_sound(&mut frames, left, right, name, &mut frame_count, limits)?;
            }
            sound_tracks.push((layer.name.clone(), frames));
            continue;
        }
        let children = child_names(layer, &layers);
        let track_labels = track.and_then(|track| labels.get(&track.id()));
        let mut frames = cel_frames(track, &children, timeline, start, end)?;
        for label in track_labels.into_iter().flatten() {
            let symbol = match label.kind {
                1 => "SYMBOL_TICK_1",
                2 => "SYMBOL_TICK_2",
                _ => continue,
            };
            frames.push(Frame::symbol(label.frame, symbol));
        }
        frames.sort_by_key(|frame| frame.frame);
        count_items(&mut frame_count, frames.len() as u64, limits, "XDTS frames")?;
        cel_tracks.push((layer.name.clone(), frames));
    }

    for track in animation.animation_tracks() {
        let layer = track.layer_id().and_then(|id| layers.get(&id));
        if track.kind().is_camera_2d() {
            let name = layer.filter(|layer| !layer.name.is_empty()).map_or_else(
                || format!("カメラ {}", camera_tracks.len() + 1),
                |layer| layer.name.clone(),
            );
            let frames = camera_frames(
                database,
                track,
                labels.get(&track.id()),
                &mut frame_count,
                limits,
            )?;
            camera_tracks.push((name, frames));
        }
    }

    let mut fields = Vec::new();
    let mut time_table_headers = Vec::new();
    for (field_id, entries) in [(0, cel_tracks), (3, sound_tracks), (5, camera_tracks)] {
        if entries.is_empty() {
            continue;
        }
        let mut names = Vec::with_capacity(entries.len());
        let mut tracks = Vec::with_capacity(entries.len());
        for (track_no, (name, frames)) in entries.into_iter().enumerate() {
            names.push(name);
            tracks.push(Track { track_no, frames });
        }
        fields.push(Field { tracks, field_id });
        time_table_headers.push(FieldHeader { names, field_id });
    }
    Ok(TimeTable {
        duration: end,
        fields,
        name: timeline.name().unwrap_or("タイムライン"),
        time_table_headers,
    })
}

fn load_layers(database: &Database, limits: Limits) -> Result<(BTreeMap<i64, Layer>, Vec<i64>)> {
    if database.schema().table("Layer").is_none() {
        return Ok((BTreeMap::new(), Vec::new()));
    }
    let column = |name| {
        if database.schema().has_column("Layer", name) {
            name
        } else {
            "NULL"
        }
    };
    let sql = format!(
        "SELECT MainId, {}, {}, {}, {}, {}, {} FROM Layer ORDER BY rowid",
        column("LayerName"),
        column("LayerFirstChildIndex"),
        column("LayerNextIndex"),
        column("LayerFolder"),
        column("AnimationFolder"),
        column("LayerVisibility"),
    );
    let mut statement = database.connection().prepare(&sql)?;
    let mut rows = statement.query([])?;
    let mut layers = BTreeMap::new();
    let mut row_order = Vec::new();
    let mut referenced = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let id = row.get(0)?;
        let first_child = row.get::<_, Option<i64>>(2)?.filter(|&id| id != 0);
        let next = row.get::<_, Option<i64>>(3)?.filter(|&id| id != 0);
        referenced.extend(first_child);
        referenced.extend(next);
        let folder = row.get::<_, Option<i64>>(4)?.unwrap_or_default() != 0;
        layers.insert(
            id,
            Layer {
                name: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                first_child,
                next,
                branch: None,
                animation_folder: folder && row.get::<_, Option<i64>>(5)?.unwrap_or_default() != 0,
                visible: row.get::<_, Option<i64>>(6)?.unwrap_or(1) != 0,
            },
        );
        row_order.push(id);
        if row_order.len() as u64 > limits.max_layers() {
            return Err(Error::LimitExceeded {
                resource: "XDTS source layers",
                value: row_order.len() as u64,
                limit: limits.max_layers(),
            });
        }
    }

    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    for root in row_order.iter().filter(|id| !referenced.contains(id)) {
        let mut pending = vec![(*root, None)];
        while let Some((id, branch)) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let Some(layer) = layers.get_mut(&id) else {
                continue;
            };
            layer.branch = branch;
            pending.extend(layer.next.map(|next| {
                (
                    next,
                    branch.map(|branch| if branch == id { next } else { branch }),
                )
            }));
            if layer.animation_folder {
                order.push(id);
            } else {
                pending.extend(
                    layer
                        .first_child
                        .map(|child| (child, branch.or(Some(child)))),
                );
            }
        }
    }
    let ordered: BTreeSet<_> = order.iter().copied().collect();
    order.extend(
        row_order
            .into_iter()
            .filter(|id| layers[id].animation_folder && !ordered.contains(id)),
    );
    Ok((layers, order))
}

fn child_names<'a>(folder: &Layer, layers: &'a BTreeMap<i64, Layer>) -> Vec<&'a str> {
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    let mut child = folder.first_child;
    while let Some(id) = child.filter(|id| seen.insert(*id)) {
        let Some(layer) = layers.get(&id) else { break };
        names.push(layer.name.as_str());
        child = layer.next;
    }
    names
}

fn load_labels(
    database: &Database,
    timeline_id: i64,
    limits: Limits,
) -> Result<BTreeMap<i64, Vec<Label>>> {
    let mut labels = BTreeMap::<i64, Vec<Label>>::new();
    if database.schema().table("TimeLineLabel").is_none() {
        return Ok(labels);
    }
    let mut statement = database.connection().prepare(
        "SELECT TrackId, LabelFrame, LabelType, LabelLength, LabelName FROM TimeLineLabel
         WHERE ItemId = ?1 AND LabelType IN (1, 2, 3) ORDER BY rowid",
    )?;
    let mut rows = statement.query([timeline_id])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count_items(&mut count, 1, limits, "XDTS labels")?;
        labels.entry(row.get(0)?).or_default().push(Label {
            frame: display_frame(row.get::<_, Option<f64>>(1)?.unwrap_or_default())?,
            kind: row.get(2)?,
            length: display_frame(row.get::<_, Option<f64>>(3)?.unwrap_or(1.0))?.max(0) as u64,
            name: row
                .get::<_, Option<String>>(4)?
                .unwrap_or_else(|| "SL".to_owned()),
        });
    }
    Ok(labels)
}

fn cel_frames(
    track: Option<&AnimationTrack>,
    children: &[&str],
    timeline: &Timeline,
    start: i64,
    end: i64,
) -> Result<Vec<Frame>> {
    if children.is_empty() {
        return Ok(vec![Frame::symbol(start.max(0), NULL_CELL)]);
    }
    let Some(track) = track.filter(|track| track.kind().is_image_cel()) else {
        let first = children
            .iter()
            .copied()
            .min_by_key(|name| cel_sort_key(name))
            .unwrap_or(NULL_CELL);
        return if start < 0 && children.len() == 1 {
            Ok(vec![
                Frame::symbol(start, first),
                Frame::symbol(0, NULL_CELL),
            ])
        } else {
            Ok(vec![Frame::symbol(0, first)])
        };
    };
    let range = select_range(&track.exposure_ranges, timeline, start, end);
    let fps = if timeline.frame_rate() == 30.0
        && range.is_some_and(|(left, right)| {
            track.exposure_ranges.iter().any(|&(a, b)| {
                (b - a) / 2.0 != (right - left) as f64
                    && frame_at_rate(b - a, 24.0) == (right - left) as f64
            })
        }) {
        24.0
    } else {
        timeline.frame_rate()
    };
    let mut events = curve_events(track, "ImageCelName", fps)?;
    if start < 0
        && events.is_empty()
        && children.len() == 1
        && range.is_none_or(|(_, right)| right <= 6)
    {
        return Ok(vec![
            Frame::symbol(start, children[0]),
            Frame::symbol(0, NULL_CELL),
        ]);
    }
    if events.is_empty() && !track.action_mixer_present() {
        let first = children
            .iter()
            .copied()
            .min_by_key(|name| cel_sort_key(name))
            .unwrap_or(NULL_CELL);
        return Ok(vec![Frame::symbol(0, first)]);
    }
    if start < 0
        && events.first().is_some_and(|(frame, _)| *frame <= 0)
        && events.iter().all(|(_, name)| *name == events[0].1)
        && range.is_none_or(|(_, right)| right <= 6)
    {
        return Ok(vec![
            Frame::symbol(start, events[0].1),
            Frame::symbol(0, NULL_CELL),
        ]);
    }
    if start < 0 {
        events.retain(|(frame, _)| *frame <= end);
        if events
            .first()
            .is_some_and(|(_, name)| events.iter().all(|(_, other)| name == other))
        {
            events.truncate(1);
        }
    }
    let track_start = range.map_or(start, |range| range.0);
    let track_start = if start < 0
        && track_start > 30
        && events.first().is_some_and(|(frame, _)| *frame <= 0)
        && events.last().is_some_and(|(frame, _)| *frame > track_start)
    {
        0
    } else {
        track_start
    };
    let mut transitions = BTreeMap::new();
    if track_start > start {
        transitions.insert(start.max(0), NULL_CELL);
    }
    if let Some((first, _)) = events.first() {
        let offset =
            if *first < 0 || (track_start > 0 && *first <= 1) || (track_start == 0 && *first > 0) {
                track_start
                    .checked_sub(*first)
                    .ok_or(Error::OffsetOverflow)?
            } else {
                0
            };
        for (frame, value) in events.drain(..) {
            let frame = frame.checked_add(offset).ok_or(Error::OffsetOverflow)?;
            let value = if value.is_empty() { NULL_CELL } else { value };
            let entry = transitions.entry(frame).or_insert(value);
            if *entry == NULL_CELL {
                *entry = value;
            }
        }
    }
    if let Some((_, track_end)) = range {
        transitions.insert(track_end, NULL_CELL);
    }
    if transitions.is_empty() {
        transitions.insert(start.max(0), NULL_CELL);
    }
    Ok(transitions
        .into_iter()
        .map(|(frame, value)| Frame::symbol(frame, value))
        .collect())
}

fn cel_sort_key(name: &str) -> (u64, &str) {
    let start = name
        .find(|ch: char| ch.is_ascii_digit())
        .unwrap_or(name.len());
    let digits = &name[start..];
    let end = digits
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(digits.len());
    (digits[..end].parse().unwrap_or(u64::MAX), name)
}

fn curve_events<'a>(
    track: &'a AnimationTrack,
    kind: &str,
    fps: f64,
) -> Result<Vec<(i64, &'a str)>> {
    let mut events = track
        .curves()
        .iter()
        .filter(|curve| curve.kind() == kind)
        .flat_map(|curve| curve.keyframes())
        .filter_map(|key| {
            let tag = key.tag()?;
            Some(
                display_frame(frame_at_rate(f64::from(key.time_60hz()), fps))
                    .map(|frame| (frame, tag)),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    events.sort_by_key(|(frame, _)| *frame);
    Ok(events)
}

fn append_sound(
    frames: &mut Vec<Frame>,
    start: i64,
    end: i64,
    tag: &str,
    frame_count: &mut u64,
    limits: Limits,
) -> Result<()> {
    let mut values = vec![tag.to_owned()];
    if let Some((speaker, dialogue)) = tag.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        values = vec![speaker.to_owned()];
        if !dialogue.is_empty() {
            values.push(dialogue.to_owned());
        }
    }
    let next = start.checked_add(1).ok_or(Error::OffsetOverflow)?;
    let end = end.max(next);
    count_items(frame_count, end.abs_diff(start), limits, "XDTS frames")?;
    frames.push(Frame::new(start, values));
    frames.extend((next..end).map(|frame| Frame::symbol(frame, HYPHEN)));
    Ok(())
}

fn camera_frames(
    database: &Database,
    track: &AnimationTrack,
    labels: Option<&Vec<Label>>,
    frame_count: &mut u64,
    limits: Limits,
) -> Result<Vec<Frame>> {
    let mut frames = Vec::new();
    let labels = labels.into_iter().flatten().filter(|label| label.kind == 3);
    let (center_x, center_y) = if let Some(id) = track.layer_id().filter(|_| {
        [
            "Camera2DOriginalFrameCenterX",
            "Camera2DOriginalFrameCenterY",
        ]
        .iter()
        .all(|name| database.schema().has_column("Layer", name))
    }) {
        database.connection().query_row(
            "SELECT Camera2DOriginalFrameCenterX, Camera2DOriginalFrameCenterY FROM Layer WHERE MainId = ?1",
            [id],
            |row| Ok((row.get::<_, Option<f64>>(0)?.unwrap_or_default(), row.get::<_, Option<f64>>(1)?.unwrap_or_default())),
        ).optional()?.unwrap_or_default()
    } else {
        (0.0, 0.0)
    };
    let (width, height) = if ["CropFrameInnerWidth", "CropFrameInnerHeight"]
        .iter()
        .all(|name| database.schema().has_column("Canvas", name))
    {
        database.connection().query_row(
            "SELECT CropFrameInnerWidth, CropFrameInnerHeight FROM Canvas ORDER BY rowid LIMIT 1",
            [],
            |row| Ok((row.get::<_, Option<f64>>(0)?.unwrap_or_default(), row.get::<_, Option<f64>>(1)?.unwrap_or_default())),
        ).optional()?.unwrap_or_default()
    } else {
        (0.0, 0.0)
    };
    let values = [center_x, center_y, 100.0, 0.0, width / 2.0, height / 2.0]
        .map(|value| format!("{value:.1}"));
    for label in labels {
        count_items(frame_count, label.length, limits, "XDTS frames")?;
        for offset in 0..label.length {
            let frame = label
                .frame
                .checked_add(i64::try_from(offset).map_err(|_| Error::OffsetOverflow)?)
                .ok_or(Error::OffsetOverflow)?;
            let symbol = if offset == 0 { &label.name } else { HYPHEN };
            frames.push(Frame::new(
                frame,
                std::iter::once(symbol.to_owned())
                    .chain(values.iter().cloned())
                    .collect(),
            ));
        }
    }
    Ok(frames)
}

fn display_frame(value: f64) -> Result<i64> {
    if !value.is_finite() || value < i64::MIN as f64 || value >= i64::MAX as f64 {
        return Err(Error::InvalidAnimation {
            reason: "XDTS frame number is out of range".into(),
        });
    }
    Ok(value.round_ties_even() as i64)
}

fn count_items(count: &mut u64, amount: u64, limits: Limits, resource: &'static str) -> Result<()> {
    *count = count.checked_add(amount).ok_or(Error::OffsetOverflow)?;
    let limit = limits.max_animation_items();
    if *count > limit {
        return Err(Error::LimitExceeded {
            resource,
            value: *count,
            limit,
        });
    }
    Ok(())
}

pub(crate) fn exposure_ranges(mixer: &[u8], limits: Limits) -> Result<Vec<(f64, f64)>> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut count = 0;
    // The mixer stores TimeClip start and end as fields 36 and 37.
    for record in mixer.windows(20) {
        let values = match record[..12] {
            [36, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0] => &mut starts,
            [37, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0] => &mut ends,
            _ => continue,
        };
        let value = &record[12..];
        let ticks = f64::from_le_bytes([
            value[0], value[4], value[5], value[6], value[7], value[1], value[2], value[3],
        ]);
        if (0.0..=1_000_000.0).contains(&ticks) {
            count_items(&mut count, 1, limits, "XDTS exposure boundaries")?;
            values.push(ticks);
        }
    }
    Ok(starts
        .into_iter()
        .zip(ends)
        .filter(|(start, end)| start <= end)
        .collect())
}

fn frame_at_rate(ticks: f64, fps: f64) -> f64 {
    (ticks * fps / 60.0).round_ties_even()
}

fn select_range(
    ranges: &[(f64, f64)],
    timeline: &Timeline,
    start: i64,
    end: i64,
) -> Option<(i64, i64)> {
    let fps = timeline.frame_rate();
    ranges
        .iter()
        .copied()
        .map(|(left, right)| {
            (
                frame_at_rate(left, fps) as i64,
                frame_at_rate(right, fps) as i64,
            )
        })
        .min_by_key(|&(left, right)| (left < start || right > end, left <= start, right != end))
}

pub(crate) fn mixer_cel_names(strings: &[String]) -> Vec<String> {
    let Some(index) = strings.iter().position(|value| value == "ImageCelName") else {
        return Vec::new();
    };
    let mut size = 0;
    let tokens: Vec<_> = strings[index..]
        .iter()
        .take_while(|value| {
            size += value.len() + 1;
            size <= 512
        })
        .collect();
    let is_control = |name: &str| {
        matches!(
            name,
            "ImageCelName"
                | "ImageAspectScale"
                | "ImageCenter"
                | "ImagePosition"
                | "ImageRotation"
                | "Opacity"
                | "Tag"
                | "FCurve"
                | "Type"
                | "Frame"
                | "Value"
                | "LeftSlope"
                | "RightSlope"
                | "Interp"
                | "Constant"
                | "ReviseConstant"
        )
    };
    let mut names = Vec::new();
    if let Some(tag) = tokens
        .windows(2)
        .find(|pair| pair[0] == "Tag")
        .map(|pair| pair[1])
    {
        if !is_control(tag) {
            names.push(tag.clone());
        }
    }
    if let Some(index) = tokens
        .iter()
        .position(|value| value.as_str() == "ReviseConstant")
        .or_else(|| tokens.iter().position(|value| value.as_str() == "Constant"))
    {
        names.extend(
            tokens[index + 1..]
                .iter()
                .filter(|name| !is_control(name))
                .map(|name| (*name).clone()),
        );
    }
    names
}

fn dialogue_names(track: &AnimationTrack) -> Vec<&str> {
    let mut names: Vec<_> = track.dialogue_names.iter().map(String::as_str).collect();
    let value = track.values().iter().find_map(|entry| match entry.value() {
        AnimationTrackValue::IndexedText { text, .. }
            if entry.name() == "ImageCelName" && !text.is_empty() =>
        {
            Some(text.as_str())
        }
        _ => None,
    });
    if let Some(value) = value {
        if let Some(first) = names.first_mut() {
            *first = value;
        } else {
            names.push(value);
        }
    }
    names
}

type DialogueEvent<'a> = (i64, i64, &'a str);

fn dialogue_tracks<'a>(
    layers: &BTreeMap<i64, Layer>,
    order: &[i64],
    tracks: &BTreeMap<i64, &'a AnimationTrack>,
    timeline: &Timeline,
    start: i64,
    end: i64,
) -> Result<BTreeMap<i64, Vec<DialogueEvent<'a>>>> {
    let mut branches = BTreeMap::<i64, Vec<(i64, &AnimationTrack)>>::new();
    let mut branch_order = Vec::new();
    for &id in order {
        let Some(track) = tracks.get(&id).filter(|track| track.kind().is_image_cel()) else {
            continue;
        };
        let branch = layers[&id].branch.unwrap_or(id);
        let entries = branches.entry(branch).or_default();
        if entries.is_empty() {
            branch_order.push(branch);
        }
        entries.push((id, track));
    }
    let mut sound_branches = BTreeSet::new();
    let mut sheet_tracks = BTreeSet::new();
    let mut candidate_branch = None;
    for branch in branch_order {
        let tracks = &branches[&branch];
        for &(id, track) in tracks {
            let range = select_range(&track.exposure_ranges, timeline, start, end);
            let sheet = dialogue_names(track).len() == 1
                && track.exposure_ranges.len() <= 1
                && range.is_none_or(|(left, right)| left == 0 && right <= 8)
                && branch == id;
            if sheet {
                sound_branches.extend(candidate_branch);
                sheet_tracks.insert(id);
            }
        }
        if tracks.iter().any(|(_, track)| track.value_map_bytes > 70) {
            candidate_branch = Some(branch);
        }
    }

    let mut selected = BTreeMap::new();
    for candidate in sound_branches {
        for &(id, track) in &branches[&candidate] {
            if sheet_tracks.contains(&id) {
                continue;
            }
            let events = curve_events(track, "ImageCelName", timeline.frame_rate())?;
            let names = dialogue_names(track);
            if names.is_empty() {
                continue;
            }
            let range = select_range(&track.exposure_ranges, timeline, start, end);
            let partial = range.is_some_and(|(left, right)| left > 0 || right < end);
            if !partial
                && !track.exposure_ranges.is_empty()
                && names.len() <= events.len()
                && branches[&candidate].len() > 1
            {
                continue;
            }
            let names = if names.len() == events.len() {
                events.iter().map(|(_, name)| *name).collect()
            } else {
                names
            };
            let ranges: Vec<_> = track
                .exposure_ranges
                .iter()
                .step_by(2)
                .map(|&(left, right)| {
                    (
                        frame_at_rate(left, timeline.frame_rate()) as i64,
                        frame_at_rate(right, timeline.frame_rate()) as i64,
                    )
                })
                .collect();
            let mut dialogue = Vec::new();
            if ranges.len() >= names.len() {
                dialogue.extend(
                    ranges
                        .into_iter()
                        .zip(names)
                        .map(|((left, right), name)| (left, right, name)),
                );
            } else if events.len() == names.len() {
                for (index, ((left, _), name)) in events.iter().zip(names).enumerate() {
                    let right = events
                        .get(index + 1)
                        .map(|event| event.0)
                        .or_else(|| range.map(|range| range.1));
                    if let Some(right) = right {
                        dialogue.push((*left, right, name));
                    }
                }
            } else if !events.is_empty() {
                continue;
            }
            dialogue.retain(|(left, _, name)| *left >= 0 && !name.is_empty() && *name != NULL_CELL);
            selected.insert(id, dialogue);
        }
    }
    Ok(selected)
}
