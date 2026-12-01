use std::collections::{HashMap, HashSet};

use fontdb::{Database, Family, ID, Query};
use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Direction, Face, UnicodeBuffer, shape};
use tiny_skia::{
    FillRule, Paint, Path, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect, Transform,
};

pub(super) struct TextGlyphLayout<'a> {
    pub text: &'a str,
    pub font: &'a str,
    pub postscript: Option<&'a str>,
    pub bounds: [f32; 4],
    pub font_size: f32,
    pub vertical: bool,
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
    layout: TextGlyphLayout<'_>,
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

    let fonts = FontLookup::new(db, layout.font, layout.postscript);
    let block = shape_block(&fonts, &layout);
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
    let mut paint = Paint::default();
    let [r, g, b] = layout.color;
    paint.set_color_rgba8(r, g, b, 255);
    for line in block.lines {
        let [x, y] = line_origin(
            area,
            line.ink,
            scale,
            line.cross_start,
            line.cross_size,
            layout.vertical,
            layout.alignment,
        );
        text_layer.fill_path(
            &line.path,
            &paint,
            FillRule::Winding,
            Transform::from_row(scale, 0.0, 0.0, scale, x, y),
            None,
        );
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

fn lines(mut text: &str) -> impl Iterator<Item = (usize, &str)> {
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

struct FontLookup<'a> {
    db: &'a Database,
    primary: Option<ID>,
    candidates: Vec<ID>,
}

impl<'a> FontLookup<'a> {
    fn new(db: &'a Database, requested: &str, postscript: Option<&str>) -> Self {
        let family = |name| {
            db.query(&Query {
                families: &[Family::Name(name)],
                ..Query::default()
            })
        };
        let primary = postscript
            .and_then(|name| {
                db.faces()
                    .find(|face| face.post_script_name.eq_ignore_ascii_case(name))
            })
            .map(|face| face.id)
            .or_else(|| family(requested))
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
        let preferred = [
            "Meiryo",
            "BIZ UD Gothic",
            "BIZ UDGothic",
            "Yu Mincho",
            "Noto Sans CJK JP",
            "Noto Sans JP",
        ];
        let mut seen = HashSet::new();
        let candidates = primary
            .into_iter()
            .chain(preferred.into_iter().filter_map(family))
            .chain(db.query(&Query {
                families: &[Family::SansSerif],
                ..Query::default()
            }))
            .chain(db.faces().map(|face| face.id))
            .filter(|id| seen.insert(*id))
            .collect();
        Self {
            db,
            primary,
            candidates,
        }
    }

    fn for_char(&self, ch: char) -> Option<ID> {
        self.candidates.iter().copied().find(|id| {
            self.db
                .with_face_data(*id, |data, index| {
                    Face::from_slice(data, index).is_some_and(|face| face.glyph_index(ch).is_some())
                })
                .unwrap_or(false)
        })
    }
}

#[derive(Clone, Copy)]
struct Run {
    start: usize,
    end: usize,
    font: Option<ID>,
    size: f32,
}

struct ShapedLine {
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

fn shape_block(fonts: &FontLookup<'_>, layout: &TextGlyphLayout<'_>) -> ShapedBlock {
    let mut block = ShapedBlock::default();
    let mut cache = HashMap::new();
    let mut cross_start = 0.0_f32;
    for (offset, text) in lines(layout.text) {
        let mut runs: Vec<Run> = Vec::new();
        let mut largest = layout.font_size;
        for (index, ch) in text.char_indices() {
            let end = index + ch.len_utf8();
            let absolute = offset + index;
            let size = value_at(layout.size_runs, absolute).unwrap_or(layout.font_size);
            largest = largest.max(size);
            let font = if is_shaping_control(ch) {
                runs.last().and_then(|run| run.font).or(fonts.primary)
            } else if ch == '\t' {
                None
            } else {
                *cache.entry(ch).or_insert_with(|| fonts.for_char(ch))
            };
            if !ch.is_whitespace() && !is_shaping_control(ch) {
                block.fallback |= font.is_some() && font != fonts.primary;
                block.missing_glyphs += usize::from(font.is_none());
            }
            if let Some(run) = runs
                .last_mut()
                .filter(|run| run.font == font && run.size == size)
            {
                run.end = end;
            } else {
                runs.push(Run {
                    start: index,
                    end,
                    font,
                    size,
                });
            }
        }

        let mut pen = 0.0_f32;
        let mut builder = PathBuilder::new();
        for run in runs {
            let text = &text[run.start..run.end];
            if let Some(id) = run.font {
                fonts.db.with_face_data(id, |data, index| {
                    if let Some(face) = Face::from_slice(data, index) {
                        draw_run(&face, text, run.size, layout, &mut pen, &mut builder);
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
                path,
                ink,
                cross_start,
                cross_size,
            });
        }
        let spacing = value_at(layout.line_spacing_runs, offset).unwrap_or(0.0);
        cross_start += (cross_size + spacing).max(0.0);
    }
    block
}

fn value_at(runs: &[(usize, usize, f32)], byte: usize) -> Option<f32> {
    let index = runs.partition_point(|&(start, _, _)| start <= byte);
    let &(_, end, value) = runs.get(index.checked_sub(1)?)?;
    (byte < end).then_some(value)
}

fn is_shaping_control(ch: char) -> bool {
    matches!(ch, '\u{200c}' | '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

fn draw_run(
    face: &Face<'_>,
    text: &str,
    size: f32,
    layout: &TextGlyphLayout<'_>,
    pen: &mut f32,
    builder: &mut PathBuilder,
) {
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(text);
    if layout.vertical {
        buffer.set_direction(Direction::TopToBottom);
    }
    buffer.guess_segment_properties();
    let glyphs = shape(face, &[], buffer);
    let scale = size / face.units_per_em() as f32;
    for (glyph, position) in glyphs.glyph_infos().iter().zip(glyphs.glyph_positions()) {
        let (x, y, advance) = if layout.vertical {
            (0.0, *pen, -position.y_advance as f32)
        } else {
            (*pen, 0.0, position.x_advance as f32)
        };
        let mut outline = Outline {
            builder,
            x: x + position.x_offset as f32 * scale,
            y: y - position.y_offset as f32 * scale,
            scale,
        };
        face.outline_glyph(GlyphId(glyph.glyph_id as u16), &mut outline);
        *pen += advance * scale;
    }
}

struct Outline<'a> {
    builder: &'a mut PathBuilder,
    x: f32,
    y: f32,
    scale: f32,
}

impl Outline<'_> {
    fn point(&self, x: f32, y: f32) -> (f32, f32) {
        (self.x + x * self.scale, self.y - y * self.scale)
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
