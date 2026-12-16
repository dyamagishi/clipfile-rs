use std::collections::{HashMap, HashSet};

use fontdb::{Database, Family, ID, Query};
use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Direction, Face, UnicodeBuffer, shape};
use tiny_skia::{
    FillRule, Paint, Path, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect, Transform,
};

pub(super) struct TextGlyphLayout<'a> {
    pub text: &'a str,
    pub outer_ruby: bool,
    pub ruby_pitch: Option<f32>,
    pub font: &'a str,
    pub postscript: Option<&'a str>,
    pub bounds: [f32; 4],
    pub font_size: f32,
    pub vertical: bool,
    pub style_flags: u32,
    pub font_runs: &'a [(usize, usize, &'a str)],
    pub style_runs: &'a [(usize, usize, u32)],
    pub decoration_runs: &'a [Vec<(usize, usize, bool)>; 2],
    pub anti_alias: bool,
    pub balloon: bool,
    pub alignment: TextAlignment,
    pub color: [u8; 3],
    pub opacity: f32,
    pub line_spacing_runs: &'a [(usize, usize, f32)],
    pub size_runs: &'a [(usize, usize, f32)],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TextAlignment {
    Start,
    Center,
    End,
}

#[derive(Default)]
pub(super) struct TextDraw {
    pub drawn: bool,
    pub substituted_font: bool,
    pub missing_glyphs: usize,
}

pub(super) fn draw_text(
    canvas: &mut PixmapMut<'_>,
    db: &Database,
    mut layout: TextGlyphLayout<'_>,
) -> TextDraw {
    if layout.text.trim().is_empty() || layout.opacity <= 0.0 {
        return TextDraw {
            drawn: true,
            ..TextDraw::default()
        };
    }
    let [left, top, right, bottom] = layout.bounds;
    let Some(bounds) = Rect::from_ltrb(left, top, right, bottom) else {
        return TextDraw::default();
    };
    if !layout.font_size.is_finite() || layout.font_size <= 0.0 || !layout.opacity.is_finite() {
        return TextDraw::default();
    }
    let visible_left = left.floor().max(0.0).min(canvas.width() as f32) as i32;
    let visible_top = top.floor().max(0.0).min(canvas.height() as f32) as i32;
    let visible_right = right.ceil().max(0.0).min(canvas.width() as f32) as i32;
    let visible_bottom = bottom.ceil().max(0.0).min(canvas.height() as f32) as i32;
    if visible_right <= visible_left || visible_bottom <= visible_top {
        return TextDraw {
            drawn: true,
            ..TextDraw::default()
        };
    }

    let fonts = FontLookup::new(
        db,
        layout.font,
        layout.postscript,
        layout.style_flags & 1 != 0 || layout.style_runs.iter().any(|r| r.2 & 1 != 0),
    );
    // A full-width dialogue line can have an integral cell pitch even
    // when point size * dpi / 72 is fractional. Confirm against tag 42.
    let extent = if layout.vertical {
        bounds.height()
    } else {
        bounds.width()
    };
    if layout.ruby_pitch.is_none()
        && (layout.balloon || layout.vertical)
        && layout.size_runs.is_empty()
    {
        layout.font_size = dialogue_size(layout.font_size, extent, layout.text);
        if layout.style_flags & 1 != 0 || layout.text.chars().any(|c| c.is_ascii_alphanumeric()) {
            layout.font_size = layout.font_size.round().max(1.0);
        }
    }
    let (pairs, half) = if layout.vertical && layout.size_runs.is_empty() {
        vertical_cells(layout.text, layout.font_size.round(), extent)
    } else {
        (false, false)
    };
    if pairs || half {
        layout.font_size = layout.font_size.round().max(1.);
    }
    let compact = layout.balloon
        && layout.size_runs.is_empty()
        && compact_punctuation(layout.text, layout.font_size, extent);
    let block = shape_block(&fonts, &layout, compact || half, pairs);
    if block.lines.is_empty() {
        return TextDraw {
            missing_glyphs: block.missing_glyphs,
            ..TextDraw::default()
        };
    }
    let (w, h) = (bounds.width(), bounds.height());
    let padding = (layout.font_size * 0.035).min(w.min(h) / 4.0);
    let Some(area) = Rect::from_ltrb(
        left - visible_left as f32 + padding,
        top - visible_top as f32 + padding,
        right - visible_left as f32 - padding,
        bottom - visible_top as f32 - padding,
    ) else {
        return TextDraw::default();
    };
    let (reading_extent, cross_extent) = if layout.vertical {
        (area.height(), area.width())
    } else {
        (area.width(), area.height())
    };
    let scale = (reading_extent / block.reading_extent)
        .min(cross_extent / block.cross_extent)
        .min(1.0);

    // Keep the temporary surface local to the visible part of the object.
    let Some(mut text_layer) = Pixmap::new(
        (visible_right - visible_left) as u32,
        (visible_bottom - visible_top) as u32,
    ) else {
        return TextDraw::default();
    };
    let mut paint = Paint {
        anti_alias: layout.anti_alias,
        ..Paint::default()
    };
    let [r, g, b] = layout.color;
    paint.set_color_rgba8(r, g, b, 255);
    // Tag 42 describes the longest line, including side bearings. Columns
    // progress right to left. Use the same baseline pitch for shorter lines.
    let longest = block
        .lines
        .iter()
        .map(|line| line.advance)
        .fold(0.0, f32::max);
    let single = !layout.text.contains(['\n', '\r']);
    let trim = if single {
        bracket_inset(layout.text, layout.font_size, longest, extent)
    } else {
        None
    };
    let native = ((layout.balloon && !block.fallback) || layout.vertical)
        && block.missing_glyphs == 0
        && (layout.size_runs.is_empty() || single || layout.vertical)
        && (single || !layout.line_spacing_runs.is_empty())
        && (trim.is_some() || (longest - extent).abs() <= if single { 1.0 } else { 2.0 });
    // A family may have a semibold face but no true bold. CSP can
    // embolden the original outlines horizontally in this case.
    let synthetic = layout.style_runs.is_empty()
        && layout.style_flags & 1 != 0
        && fonts
            .default_face
            .bold_face
            .and_then(|id| db.face(id))
            .is_some_and(|face| face.weight < fontdb::Weight::BOLD);
    let italic = layout.style_flags & 2 != 0 || layout.style_runs.iter().any(|r| r.2 & 2 != 0);
    let last = block.lines.last().unwrap().baseline;
    for line in block.lines {
        let (scale, [x, y]) = if native {
            let x = left - visible_left as f32;
            let y = top - visible_top as f32;
            // Alignment is relative to the longest advance, not the padded
            // object box. The latter can include extra pixels at the end.
            let shift = line_offset(layout.alignment, longest, line.advance) - trim.unwrap_or(0.0);
            if layout.vertical {
                let column = if single && italic {
                    layout.font_size
                } else {
                    w
                };
                // An outer reading can have a tight ink box, narrower than
                // one em. Its right bearing is outside the stored bounds.
                let center = if layout.outer_ruby {
                    w - line.ink.right()
                } else {
                    (column + last) * 0.5 - line.baseline
                };
                (1.0, [x + center, y + shift])
            } else {
                (1.0, [x + shift, y + line.ascent.round() + line.baseline])
            }
        } else {
            (
                scale,
                line_origin(
                    area,
                    line.ink,
                    scale,
                    line.cross_start,
                    line.cross_size,
                    layout.vertical,
                    layout.alignment,
                ),
            )
        };
        // Substituted proportional digits can be much narrower than
        // the original face. Keep a single horizontal line inside the
        // saved ink area without shrinking both axes to fit its height.
        let (sx, x, y) = if block.fallback
            && single
            && !layout.vertical
            && block.missing_glyphs == 0
            && layout.text.trim() == layout.text
            && (0.85..=1.1).contains(&(h / layout.font_size))
            && let Some(placement) = fitted_substitute(area, line.ink, scale)
        {
            placement
        } else {
            (scale, x, y)
        };
        // Decorations span the advance including spaces. Both metrics are
        // measured relative to this line's baseline in font units.
        for mark in line.decorations {
            let top = (y - (mark.offset + mark.thickness * 0.5) * scale).floor();
            if let Some(rect) = Rect::from_xywh(
                x + mark.start * sx,
                top,
                mark.width * sx,
                (mark.thickness * scale).round().max(1.0),
            ) {
                text_layer.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
        let spread = if synthetic {
            (layout.font_size * scale / 32.).floor().clamp(1., 8.) as u32
        } else {
            0
        };
        for offset in 0..=spread {
            text_layer.fill_path(
                &line.path,
                &paint,
                FillRule::Winding,
                Transform::from_row(sx, 0.0, 0.0, scale, x + offset as f32, y),
                None,
            );
        }
    }
    canvas.draw_pixmap(
        visible_left,
        visible_top,
        text_layer.as_ref(),
        &PixmapPaint {
            opacity: layout.opacity.min(1.0),
            ..PixmapPaint::default()
        },
        Transform::identity(),
        None,
    );
    TextDraw {
        drawn: true,
        substituted_font: block.fallback,
        missing_glyphs: block.missing_glyphs,
    }
}

// Some CSP lines omit the outward half-cells of Japanese brackets.
// Only trim when the saved box confirms the reduction from shaped advances.
fn bracket_inset(text: &str, size: f32, advance: f32, extent: f32) -> Option<f32> {
    let leading = text.starts_with(['「', '『', '（', '【', '〈', '《', '［', '〔']);
    let trailing = text.ends_with(['」', '』', '）', '】', '〉', '》', '］', '〕']);
    let half = size * 0.5;
    let reduction = (u8::from(leading) + u8::from(trailing)) as f32 * half;
    (reduction > 0.0 && (advance - extent - reduction).abs() <= 1.0).then_some(if leading {
        half
    } else {
        0.0
    })
}

#[test]
fn dialogue_brackets_follow_saved_extent() {
    assert_eq!(bracket_inset("「えっ…！」", 100., 600., 500.), Some(50.));
    assert_eq!(bracket_inset("「えっ…！」", 100., 600., 600.), None);
    assert_eq!(bracket_inset("（本当？）", 92., 460., 368.), Some(46.));
    assert_eq!(bracket_inset("（本当？）", 92., 460., 460.), None);
    assert_eq!(bracket_inset("本当」", 100., 300., 250.), Some(0.));
    assert_eq!(bracket_inset("本当？", 100., 300., 200.), None);
}

fn compact_punctuation(text: &str, size: f32, extent: f32) -> bool {
    let count = text.matches(['、', '。']).count();
    count > 0
        && !text.contains(['\n', '\r'])
        && ((text.chars().count() as f32 - count as f32 * 0.5) * size - extent).abs() <= 1.0
}

fn dialogue_size(size: f32, extent: f32, text: &str) -> f32 {
    let rounded = size.round();
    let cells = lines(text)
        .map(|(_, row)| row.chars().count())
        .max()
        .unwrap_or(0);
    let advance = rounded * cells as f32;
    if rounded > 0.0
        && !text.ends_with(['\n', '\r'])
        && (extent == advance
            || (text.contains(['\r', '\n']) && (extent - advance).abs() <= 2.0)
            || bracket_inset(text, rounded, advance, extent).is_some()
            || compact_punctuation(text, rounded, extent))
    {
        rounded
    } else {
        size
    }
}

#[test]
fn dialogue_pitch_uses_confirmed_integer_cells() {
    let size = 8.0 * 600.0 / 72.0;
    assert_eq!(dialogue_size(91.666, 368., "『そう？』"), 92.);
    assert_eq!(dialogue_size(83.333, 332., "本当？\r\nそうだよ"), 83.);
    assert!(compact_punctuation("あ、うん。", 83., 332.));
    assert!(!compact_punctuation("あ、うん。", 83., 415.));
    assert_eq!(dialogue_size(size, 335.0, "本当なの？"), 67.0);
    assert_eq!(dialogue_size(size, 333.0, "本当なの？"), size);
    assert_eq!(dialogue_size(size, 201.0, "あ\nい"), size);
}

pub(super) fn lines(mut text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let index = text.find(['\r', '\n']).unwrap_or(text.len());
        let row = (offset, &text[..index]);
        let separator = &text[index..];
        let break_len = if separator.starts_with("\r\n") {
            2
        } else {
            usize::from(!separator.is_empty())
        };
        offset += index + break_len;
        text = &separator[break_len..];
        Some(row)
    })
}

fn line_offset(alignment: TextAlignment, longest: f32, advance: f32) -> f32 {
    let gap = longest - advance;
    match alignment {
        TextAlignment::Start => 0.0,
        TextAlignment::Center => gap * 0.5,
        TextAlignment::End => gap,
    }
}

#[test]
fn alignment_uses_longest_line_without_box_padding() {
    assert_eq!(line_offset(TextAlignment::Start, 460., 276.), 0.);
    assert_eq!(line_offset(TextAlignment::Center, 460., 276.), 92.);
    assert_eq!(line_offset(TextAlignment::End, 460., 276.), 184.);
}

fn fitted_substitute(area: Rect, ink: Rect, scale: f32) -> Option<(f32, f32, f32)> {
    let sx = area.width() / ink.width();
    (0.75..=1.4).contains(&sx).then_some((
        sx,
        area.left() - ink.left() * sx,
        area.top() + (area.height() - (ink.top() + ink.bottom()) * scale) * 0.5,
    ))
}

#[test]
fn proportional_substitute_keeps_both_ink_edges_and_centers_vertically() {
    let area = Rect::from_xywh(12., 4., 100., 40.).unwrap();
    let ink = Rect::from_xywh(4., -30., 80., 32.).unwrap();
    let (sx, x, y) = fitted_substitute(area, ink, 0.75).unwrap();
    assert_eq!(x + ink.left() * sx, area.left());
    assert_eq!(x + ink.right() * sx, area.right());
    assert_eq!(y + (ink.top() + ink.bottom()) * 0.375, 24.);
    assert!(fitted_substitute(area, Rect::from_xywh(0., 0., 8., 30.).unwrap(), 1.).is_none());
}

fn line_origin(
    area: Rect,
    ink: Rect,
    scale: f32,
    cross_start: f32,
    cross_size: f32,
    vertical: bool,
    alignment: TextAlignment,
) -> [f32; 2] {
    let fraction = match alignment {
        TextAlignment::Start => 0.0,
        TextAlignment::Center => 0.5,
        TextAlignment::End => 1.0,
    };
    if vertical {
        [
            area.right() - (cross_start + (cross_size + ink.left() + ink.right()) / 2.0) * scale,
            area.top() + (area.height() - ink.height() * scale) * fraction - ink.top() * scale,
        ]
    } else {
        [
            area.left() + (area.width() - ink.width() * scale) * fraction - ink.left() * scale,
            area.top() + (cross_start + (cross_size - ink.top() - ink.bottom()) / 2.0) * scale,
        ]
    }
}

#[derive(Clone, Copy)]
struct RequestedFace {
    primary: Option<ID>,
    bold_face: Option<ID>,
    substitute: Option<[Option<ID>; 2]>,
}

fn family_id(db: &Database, name: &str) -> Option<ID> {
    db.query(&Query {
        families: &[Family::Name(name)],
        ..Query::default()
    })
}

impl RequestedFace {
    fn resolve(db: &Database, requested: &str, postscript: Option<&str>, bold: bool) -> Self {
        let primary = postscript
            .and_then(|name| {
                db.faces()
                    .find(|face| face.post_script_name.eq_ignore_ascii_case(name))
            })
            .map(|face| face.id)
            .or_else(|| family_id(db, requested))
            .or_else(|| {
                db.faces()
                    .find(|face| {
                        face.post_script_name.eq_ignore_ascii_case(requested)
                            || face
                                .families
                                .iter()
                                .any(|(name, _)| name.eq_ignore_ascii_case(requested))
                    })
                    .map(|face| face.id)
            });
        // The CLIP display name may include a style suffix. fontdb indexes
        // families and PostScript names, but not localized full face names.
        let primary = primary.or_else(|| {
            db.faces().find_map(|face| {
                db.with_face_data(face.id, |bytes, index| {
                    let font = rustybuzz::ttf_parser::Face::parse(bytes, index).ok()?;
                    font.names()
                        .into_iter()
                        .any(|name| {
                            name.name_id == rustybuzz::ttf_parser::name_id::FULL_NAME
                                && name
                                    .to_string()
                                    .is_some_and(|name| name.eq_ignore_ascii_case(requested))
                        })
                        .then_some(face.id)
                })?
            })
        });
        // CSP keeps the regular PostScript name when the user toggles
        // bold. Resolve a heavier face only within that same family.
        let bold_face = primary.map(|id| {
            if !bold {
                return id;
            }
            let Some(face) = db.face(id) else {
                return id;
            };
            let Some((name, _)) = face.families.first() else {
                return id;
            };
            db.query(&Query {
                families: &[Family::Name(name)],
                weight: fontdb::Weight::BOLD,
                style: face.style,
                stretch: face.stretch,
            })
            .filter(|&other| {
                db.face(other)
                    .is_some_and(|f| f.weight >= fontdb::Weight::BOLD && f.weight > face.weight)
            })
            .unwrap_or(id)
        });
        // Japanese comic Antique faces combine Mincho kana with Gothic kanji.
        // Use the installed face whenever available and report substitution
        // through the normal fallback path.
        let substitute = primary
            .is_none()
            .then(|| {
                let ps = postscript.unwrap_or(requested);
                let names = if requested.contains("アンチック") || ps.starts_with("IwaAnt") {
                    ["Yu Gothic", "Yu Mincho"]
                } else if ps.starts_with("Matisse") {
                    ["Yu Mincho"; 2]
                } else if ps.starts_with("azukifont") {
                    ["UD Digi Kyokasho N"; 2]
                } else if requested.starts_with("FOT-") || ps.starts_with("RodinNTLG") {
                    ["BIZ UDGothic"; 2]
                } else {
                    return None;
                };
                let weight = if ps.ends_with("-M") {
                    fontdb::Weight::NORMAL
                } else {
                    fontdb::Weight::BOLD
                };
                Some(names.map(|name| {
                    db.query(&Query {
                        families: &[Family::Name(name)],
                        weight,
                        ..Query::default()
                    })
                }))
            })
            .flatten();
        Self {
            primary,
            bold_face,
            substitute,
        }
    }
}

struct FontLookup<'a> {
    db: &'a Database,
    default_face: RequestedFace,
    candidates: Vec<ID>,
}

impl<'a> FontLookup<'a> {
    fn new(db: &'a Database, requested: &str, postscript: Option<&str>, bold: bool) -> Self {
        let default_face = RequestedFace::resolve(db, requested, postscript, bold);
        let preferred = [
            "Meiryo",
            "BIZ UD Gothic",
            "BIZ UDGothic",
            "Yu Mincho",
            "Noto Sans CJK JP",
            "Noto Sans JP",
        ];
        let mut seen = HashSet::new();
        let candidates = preferred
            .into_iter()
            .filter_map(|name| family_id(db, name))
            .chain(db.query(&Query {
                families: &[Family::SansSerif],
                ..Query::default()
            }))
            .chain(db.faces().map(|face| face.id))
            .filter(|id| seen.insert(*id))
            .collect();
        Self {
            db,
            default_face,
            candidates,
        }
    }

    fn for_char(&self, face: RequestedFace, ch: char, bold: bool) -> Option<ID> {
        face.bold_face
            .filter(|_| bold)
            .into_iter()
            .chain(face.primary)
            .chain(
                face.substitute
                    .and_then(|ids| ids[usize::from(('ぁ'..='ヿ').contains(&ch))]),
            )
            .chain(self.candidates.iter().copied())
            .find(|id| {
                self.db
                    .with_face_data(*id, |data, index| {
                        Face::from_slice(data, index)
                            .is_some_and(|face| face.glyph_index(ch).is_some())
                    })
                    .unwrap_or(false)
            })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Orientation {
    Horizontal,
    Upright,
    Sideways,
    DigitPair,
}

#[derive(Clone, Copy)]
struct Run {
    flags: u32,
    tracking: f32,
    orientation: Orientation,
    start: usize,
    end: usize,
    font: Option<ID>,
    size: f32,
}

struct Decoration {
    start: f32,
    width: f32,
    offset: f32,
    thickness: f32,
}

struct ShapedLine {
    baseline: f32,
    advance: f32,
    decorations: Vec<Decoration>,
    ascent: f32,
    path: Path,
    ink: Rect,
    cross_start: f32,
    cross_size: f32,
}

#[derive(Default)]
struct ShapedBlock {
    lines: Vec<ShapedLine>,
    reading_extent: f32,
    cross_extent: f32,
    fallback: bool,
    missing_glyphs: usize,
}

// For a single pair embedded in Japanese, require the saved height
// to confirm tate-chu-yoko (two horizontal digits in one vertical cell).
fn digit_pair_fits(text: &str, size: f32, height: f32) -> bool {
    !text.is_ascii()
        && !text.contains(['\n', '\r'])
        && (height - (text.chars().count() as f32 - 1.0) * size).abs() <= 1.0
        && text.chars().filter(|c| c.is_ascii_digit()).count() == 2
        && text
            .as_bytes()
            .windows(2)
            .any(|w| w.iter().all(u8::is_ascii_digit))
}

#[test]
fn digit_pair_requires_one_cell_in_a_vertical_line() {
    assert!(digit_pair_fits("第12話", 83., 249.));
    assert!(!digit_pair_fits("第12話", 83., 332.));
    assert!(!digit_pair_fits("1月2日", 83., 249.));
    assert!(!digit_pair_fits("12", 83., 83.));
}

// Tag 42 distinguishes upright punctuation from a horizontal pair
// occupying one vertical cell. Check the longest column after folding.
fn mark_pair(row: &str, index: usize) -> bool {
    let mark = |i: usize| {
        matches!(
            row.as_bytes().get(i),
            Some(b'!' | b'?' | b'0'..=b'9' | b'A'..=b'Z')
        )
    };
    if !mark(index) {
        return false;
    }
    let start = if index > 0 && mark(index - 1) {
        index - 1
    } else {
        index
    };
    (start == 0 || !mark(start - 1)) && mark(start + 1) && !mark(start + 2)
}

fn vertical_cells(text: &str, size: f32, height: f32) -> (bool, bool) {
    if size < 1. {
        return (false, false);
    }
    let mut longest = [0usize; 3];
    let mut any_pair = false;
    for (_, row) in lines(text) {
        let mut plain = 0;
        let mut paired = 0;
        let mut compressed = 0;
        for (i, c) in row.char_indices() {
            let pair = mark_pair(row, i);
            any_pair |= pair;
            plain += 2;
            paired += if pair { 1 } else { 2 };
            compressed += if pair || matches!(c, '、' | '。' | '（' | '）') {
                1
            } else {
                2
            };
        }
        for (width, count) in longest.iter_mut().zip([plain, paired, compressed]) {
            *width = (*width).max(count);
        }
    }
    let fits = |half: usize| (half as f32 * size * 0.5 - height).abs() <= 2.;
    if fits(longest[1]) {
        (any_pair, false)
    } else if !fits(longest[0]) && fits(longest[2]) {
        (any_pair, true)
    } else {
        (false, false)
    }
}

#[test]
fn vertical_marks_share_a_cell_only_when_confirmed_by_the_longest_column() {
    assert_eq!(
        vertical_cells("あいう\r\nあい!?", 100., 300.),
        (true, false)
    );
    assert_eq!(vertical_cells("あい??", 100., 400.), (false, false));
    assert_eq!(vertical_cells("あい!!（字）!?", 100., 600.), (true, true));
    assert_eq!(vertical_cells("あい。", 100., 250.), (false, true));
    assert!(!mark_pair("!!!", 1));
    assert_eq!(vertical_cells("HP", 100., 100.), (true, false));
    assert_eq!(vertical_cells("先頭行\r\n12話", 100., 300.), (true, false));
    assert_eq!(vertical_cells("JKと!?男", 100., 400.), (true, false));
}

fn shape_block(
    fonts: &FontLookup<'_>,
    layout: &TextGlyphLayout<'_>,
    compact: bool,
    pairs: bool,
) -> ShapedBlock {
    let mut block = ShapedBlock::default();
    let ascii_column = !pairs && layout.balloon && layout.vertical && layout.text.is_ascii();
    let inline_pair = layout.balloon
        && layout.vertical
        && digit_pair_fits(
            layout.text,
            layout.font_size,
            layout.bounds[3] - layout.bounds[1],
        );
    let mut cache = HashMap::new();
    let mut faces = HashMap::new();
    let mut baseline = 0.0;
    let mut cross_start = 0.0_f32;
    for (offset, text) in lines(layout.text) {
        let mut runs: Vec<Run> = Vec::new();
        let mut largest = layout.font_size;
        for (index, ch) in text.char_indices() {
            let end = index + ch.len_utf8();
            let absolute = offset + index;
            let mut flags = value_at(layout.style_runs, absolute)
                .map_or(layout.style_flags, |bits| (layout.style_flags & !3) | bits);
            for (mask, ranges) in [4, 8].into_iter().zip(layout.decoration_runs) {
                if let Some(enabled) = value_at(ranges, absolute) {
                    flags = if enabled { flags | mask } else { flags & !mask };
                }
            }
            let bold = flags & 1 != 0;
            let mut size = value_at(layout.size_runs, absolute).unwrap_or(layout.font_size);
            if layout.vertical && !layout.size_runs.is_empty() {
                size = size.round().max(1.);
            }
            largest = largest.max(size);
            let requested = value_at(layout.font_runs, absolute);
            let face = requested.map_or(fonts.default_face, |ps| {
                *faces
                    .entry(ps)
                    .or_insert_with(|| RequestedFace::resolve(fonts.db, ps, Some(ps), true))
            });
            let font = if is_shaping_control(ch) {
                runs.last().and_then(|run| run.font).or(face.primary)
            } else if ch == '\t' {
                None
            } else {
                *cache
                    .entry((ch, bold, requested))
                    .or_insert_with(|| fonts.for_char(face, ch, bold))
            };
            if !ch.is_whitespace() && !is_shaping_control(ch) {
                block.fallback |=
                    font.is_some() && font != face.primary && !(bold && font == face.bold_face);
                block.missing_glyphs += usize::from(font.is_none());
            }
            let orientation = if !layout.vertical {
                Orientation::Horizontal
            } else if ascii_column {
                Orientation::Sideways
            } else if (inline_pair && ch.is_ascii_digit()) || (pairs && mark_pair(text, index)) {
                Orientation::DigitPair
            } else {
                Orientation::Upright
            };
            if let Some(run) = runs.last_mut().filter(|run| {
                run.flags == flags
                    && run.font == font
                    && run.size == size
                    && run.orientation == orientation
            }) {
                run.end = end;
            } else {
                runs.push(Run {
                    flags,
                    tracking: 0.,
                    orientation,
                    start: index,
                    end,
                    font,
                    size,
                });
            }
        }

        // Mixed-size CJK dialogue stores percentage sizes relative to
        // the first character. Quantize each cell before comparing tag 42.
        if layout.balloon
            && !layout.size_runs.is_empty()
            && text == layout.text
            && text.chars().all(full_width)
        {
            let mut advance = 0.;
            let mut bold_cells = 0;
            for run in &mut runs {
                run.size = run.size.round().max(1.);
                let count = text[run.start..run.end].chars().count();
                advance += run.size * count as f32;
                if run.flags & 1 != 0 {
                    bold_cells += count - usize::from(run.end == text.len());
                }
            }
            if !layout.vertical && bold_cells > 0 {
                let adjustment =
                    (layout.bounds[2] - layout.bounds[0] - advance) / bold_cells as f32;
                for run in &mut runs {
                    if run.flags & 1 != 0 && adjustment < 0. && adjustment >= -run.size * 0.04 {
                        run.tracking = adjustment;
                    }
                }
            }
        }

        let mut pen = 0.0_f32;
        let mut ascent = 0.0_f32;
        let mut decorations = Vec::new();
        let mut builder = PathBuilder::new();
        for run in runs {
            let text = &text[run.start..run.end];
            if let Some(id) = run.font {
                fonts.db.with_face_data(id, |data, index| {
                    if let Some(face) = Face::from_slice(data, index) {
                        ascent = ascent
                            .max(face.ascender() as f32 * run.size / face.units_per_em() as f32);
                        let start = pen;
                        draw_run(&face, text, &run, layout, compact, &mut pen, &mut builder);
                        if !layout.vertical && run.flags & 12 != 0 {
                            let px = run.size / face.units_per_em() as f32;
                            for (mask, metrics) in
                                [(4, face.underline_metrics()), (8, face.strikeout_metrics())]
                            {
                                if run.flags & mask != 0
                                    && let Some(m) = metrics
                                {
                                    decorations.push(Decoration {
                                        start,
                                        width: pen - start,
                                        offset: m.position as f32 * px,
                                        thickness: m.thickness as f32 * px,
                                    });
                                }
                            }
                        }
                    }
                });
            } else {
                for ch in text.chars().filter(|&ch| !is_shaping_control(ch)) {
                    let advance = if ch == '\t' {
                        2.0
                    } else if ch == ' ' && !layout.vertical {
                        0.5
                    } else {
                        1.0
                    };
                    pen += run.size * advance;
                }
            }
        }
        let path = builder.finish();
        let mut cross_size = largest;
        if let Some((path, ink)) =
            path.and_then(|path| path.compute_tight_bounds().map(|ink| (path, ink)))
        {
            let (extent, cross_ink) = if layout.vertical {
                (ink.height(), ink.width())
            } else {
                (ink.width(), ink.height())
            };
            cross_size = cross_size.max(cross_ink);
            block.reading_extent = block.reading_extent.max(extent);
            let ink_end = cross_start + (cross_size + cross_ink) / 2.0;
            block.cross_extent = block.cross_extent.max(ink_end);
            block.lines.push(ShapedLine {
                baseline,
                advance: pen,
                decorations,
                ascent,
                path,
                ink,
                cross_start,
                cross_size,
            });
        }
        let spacing = value_at(layout.line_spacing_runs, offset).unwrap_or(0.0);
        baseline += (largest + spacing).round().max(0.0);
        cross_start += (cross_size + spacing).max(0.0);
    }
    block
}

fn value_at<T: Copy>(runs: &[(usize, usize, T)], byte: usize) -> Option<T> {
    let index = runs.partition_point(|&(start, _, _)| start <= byte);
    let &(_, end, value) = runs.get(index.checked_sub(1)?)?;
    (byte < end).then_some(value)
}

fn is_shaping_control(ch: char) -> bool {
    matches!(ch, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

// Some bold faces retain full-size glyphs but use a shorter, evenly
// spaced line. Limit the adjustment to a few percent of the em so that
// punctuation trimming and constrained text boxes keep their own layout.
fn bold_tracking(extent: f32, size: f32, count: usize) -> f32 {
    if count < 2 {
        return 0.0;
    }
    let gap = (extent - size * count as f32) / (count - 1) as f32;
    if gap >= -size * 0.04 && gap < 0.0 {
        gap
    } else {
        0.0
    }
}

#[test]
fn bold_tracking_respects_the_saved_line_width() {
    assert_eq!(bold_tracking(407., 83., 5), -2.);
    assert_eq!(bold_tracking(415., 83., 5), 0.);
    assert_eq!(bold_tracking(332., 83., 5), 0.);
    assert_eq!(bold_tracking(83., 83., 1), 0.);
}

fn full_width(c: char) -> bool {
    matches!(c, '　'..='ヿ' | '㐀'..='鿿' | '！'..='～')
}

fn draw_run(
    face: &Face<'_>,
    text: &str,
    run: &Run,
    layout: &TextGlyphLayout<'_>,
    compact: bool,
    pen: &mut f32,
    builder: &mut PathBuilder,
) {
    let (size, orientation) = (run.size, run.orientation);
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    if orientation == Orientation::Upright {
        buffer.set_direction(Direction::TopToBottom);
    }
    buffer.guess_segment_properties();
    // CSP keeps a fixed pitch for full-width Japanese dialogue. Automatic
    // GPOS kerning in some Mincho faces shortens kana pairs within a line.
    let fixed = layout.balloon
        && matches!(orientation, Orientation::Upright | Orientation::Horizontal)
        && text.chars().all(full_width);
    let features = [rustybuzz::Feature::new(
        rustybuzz::ttf_parser::Tag::from_bytes(if orientation == Orientation::Upright {
            b"vkrn"
        } else {
            b"kern"
        }),
        0,
        ..,
    )];
    let glyphs = shape(face, if fixed { &features } else { &[] }, buffer);
    let scale = size / face.units_per_em() as f32;
    let tracking = if fixed
        && !layout.vertical
        && layout.style_flags & 1 != 0
        && text == layout.text
        && glyphs
            .glyph_positions()
            .iter()
            .all(|p| p.x_advance == face.units_per_em())
    {
        bold_tracking(layout.bounds[2] - layout.bounds[0], size, glyphs.len())
    } else {
        0.0
    };
    let cap = face
        .capital_height()
        .map_or(size * 0.75, |height| height as f32 * scale);
    let start = *pen;
    let width = if orientation == Orientation::DigitPair {
        glyphs
            .glyph_positions()
            .iter()
            .map(|p| p.x_advance as f32 * scale)
            .sum()
    } else {
        0.0
    };
    let horizontal_scale = if orientation == Orientation::DigitPair && width > 0. {
        let available = if text == layout.text && text.is_ascii() {
            layout.bounds[2] - layout.bounds[0]
        } else {
            size
        };
        (available / width).clamp(0.5, if text == layout.text { 1.6 } else { 1. })
    } else {
        1.
    };
    for (glyph, position) in glyphs.glyph_infos().iter().zip(glyphs.glyph_positions()) {
        if *pen > start {
            *pen += tracking;
        }
        let dx = position.x_offset as f32 * scale;
        let dy = -position.y_offset as f32 * scale;
        let advance = if orientation == Orientation::Upright {
            -position.y_advance as f32
        } else {
            position.x_advance as f32
        };
        let (x, y) = match orientation {
            Orientation::Horizontal => (*pen + dx, dy),
            Orientation::Upright => {
                let offset = layout.ruby_pitch.map_or(0., |pitch| (pitch - size) * 0.5);
                (dx, *pen + dy + offset)
            }
            Orientation::Sideways => (-cap * 0.5 - dy, *pen + dx),
            Orientation::DigitPair => (
                (*pen - start - width * 0.5 + dx) * horizontal_scale,
                start + (size + cap) * 0.5 + dy,
            ),
        };
        let y = if compact
            && orientation == Orientation::Upright
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with('（'))
        {
            y - size * 0.5
        } else {
            y
        };
        let mut outline = Outline {
            builder,
            x,
            y,
            scale,
            horizontal_scale,
            sideways: orientation == Orientation::Sideways,
            italic: run.flags & 2 != 0,
        };
        let spread = if !layout.style_runs.is_empty()
            && run.flags & 1 != 0
            && face.weight().to_number() < 700
        {
            (size / 32.).floor().clamp(1., 8.) as u32
        } else {
            0
        };
        for delta in 0..=spread {
            outline.x = x + delta as f32;
            face.outline_glyph(GlyphId(glyph.glyph_id as u16), &mut outline);
        }
        let ascii_space = orientation == Orientation::Upright
            && text.as_bytes().get(glyph.cluster as usize) == Some(&b' ');
        *pen += if orientation == Orientation::Upright
            && let Some(pitch) = layout.ruby_pitch
        {
            if advance == 0. { 0. } else { pitch }
        } else if ascii_space {
            size * 0.25
        } else {
            advance * scale
        } + run.tracking;
        if compact
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with(['、', '。', '（', '）']))
        {
            *pen -= size * 0.5;
        }
    }
    if run.end == layout.text.len() {
        *pen -= run.tracking;
    }
    if orientation == Orientation::DigitPair {
        *pen = start + size;
    }
}

struct Outline<'a> {
    horizontal_scale: f32,
    sideways: bool,
    italic: bool,
    builder: &'a mut PathBuilder,
    x: f32,
    y: f32,
    scale: f32,
}

impl Outline<'_> {
    fn point(&self, x: f32, y: f32) -> (f32, f32) {
        // CSP slants each glyph about its own baseline, also in vertical columns.
        let x = if self.italic { x + y / 6.0 } else { x };
        let (x, y) = if self.sideways { (y, -x) } else { (x, y) };
        (
            self.x + x * self.scale * self.horizontal_scale,
            self.y - y * self.scale,
        )
    }
}

impl OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.point(x, y);
        self.builder.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.point(x, y);
        self.builder.line_to(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (x1, y1) = self.point(x1, y1);
        let (x, y) = self.point(x, y);
        self.builder.quad_to(x1, y1, x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (x1, y1) = self.point(x1, y1);
        let (x2, y2) = self.point(x2, y2);
        let (x, y) = self.point(x, y);
        self.builder.cubic_to(x1, y1, x2, y2, x, y);
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_utf8_offsets_and_empty_lines_across_clip_line_endings() {
        assert_eq!(
            lines("日\r字\r\n\n終").collect::<Vec<_>>(),
            [(0, "日"), (4, "字"), (9, ""), (10, "終")]
        );
    }

    #[test]
    fn vertical_columns_advance_from_right_edge_and_align_downward() {
        let area = tiny_skia::Rect::from_ltrb(0.0, 0.0, 50.0, 90.0).unwrap();
        let ink = tiny_skia::Rect::from_ltrb(-4.0, 2.0, 4.0, 22.0).unwrap();
        assert_eq!(
            line_origin(area, ink, 1.0, 0.0, 10.0, true, TextAlignment::Center),
            [45.0, 33.0]
        );
        assert_eq!(
            line_origin(area, ink, 1.0, 12.0, 10.0, true, TextAlignment::End),
            [33.0, 68.0]
        );
    }

    #[test]
    fn horizontal_lines_advance_downward_and_align_left_to_right() {
        let area = tiny_skia::Rect::from_ltrb(0.0, 0.0, 90.0, 50.0).unwrap();
        let ink = tiny_skia::Rect::from_ltrb(2.0, -6.0, 22.0, 2.0).unwrap();
        assert_eq!(
            line_origin(area, ink, 1.0, 12.0, 10.0, false, TextAlignment::Start),
            [-2.0, 19.0]
        );
    }
}
