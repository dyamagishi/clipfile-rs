use std::collections::{HashMap, HashSet};

use fontdb::{Database, Family, ID, Query};
use rustybuzz::ttf_parser::{GlyphId, OutlineBuilder};
use rustybuzz::{Direction, Face, UnicodeBuffer, shape};
use tiny_skia::{
    FillRule, Paint, Path, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Rect, Transform,
};

pub(super) struct TextGlyphLayout<'a> {
    pub transform: Transform,
    pub text: &'a str,
    pub outer_ruby: bool,
    pub tight_ruby: bool,
    pub ruby_pitch: Option<f32>,
    pub font: &'a str,
    pub postscript: Option<&'a str>,
    pub auxiliary_font: Option<&'a str>,
    pub bounds: [f32; 4],
    pub font_size: f32,
    pub vertical: bool,
    pub style_flags: u32,
    pub font_runs: &'a [(usize, usize, &'a str)],
    pub folded_style: u32,
    pub style_runs: &'a [(usize, usize, u32)],
    pub decoration_runs: &'a [Vec<(usize, usize, bool)>; 2],
    pub anti_alias: bool,
    pub balloon: bool,
    pub alignment: TextAlignment,
    pub color: [u8; 3],
    pub opacity: f32,
    pub width_runs: &'a [(usize, usize, f32)],
    pub tracking_runs: &'a [(usize, usize, f32)],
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

// Converted vertical dialogue tightens the space on both sides of
// small kana and corner brackets. The glyph moves up within its own cell before the next
// character advances by the reduced distance.
pub(super) fn converted_spacing(ch: char, size: f32) -> (f32, f32) {
    match ch {
        // A centered interpunct keeps its ink centered in a narrow
        // advance. Both adjacent glyphs lose the same side bearing.
        '・' => ((size * 0.3575).round(), (size * 0.715).round()),
        'っ' | 'ッ' => ((size * 0.17).round(), (size * 0.28).round()),
        // A lenticular bracket keeps a narrow side bearing at the
        // outside edge. The two insets sum to one advance reduction.
        '【' | '】' => {
            let reduction = (size * 0.625).round();
            let bearing = (size * 0.045).round();
            (
                if ch == '【' {
                    reduction - bearing
                } else {
                    bearing
                },
                reduction,
            )
        }
        '「' => ((size * 0.62).round(), (size * 0.62).round()),
        '」' | '、' | '。' => (0., (size * 0.62).round()),
        'ゃ' | 'ゅ' | 'ょ' => ((size * 0.13).round(), (size * 0.21).round()),
        'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ' => ((size * 0.09).round(), (size * 0.16).round()),
        'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ャ' | 'ュ' | 'ョ' => {
            ((size * 0.15).round(), (size * 0.25).round())
        }
        _ => (0., 0.),
    }
}

fn expanded_after_opening(spacing: &[(usize, usize, f32)]) -> bool {
    matches!(spacing, [(0, end, 0.), (start, _, gap), ..] if end == start && *gap > 0.)
}

// A single converted katakana column can retain its original height
// even when the substitute face has different small-kana bearings.
fn seal_yu_spacing(text: &str, size: f32, height: f32) -> Option<(f32, f32)> {
    let mut cells = 0;
    let mut small = 0;
    for ch in text.chars() {
        match ch {
            'ュ' => small += 1,
            'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ッ' | 'ャ' | 'ョ' | 'ヮ' => return None,
            'ア'..='ン' | '…' => (),
            _ => return None,
        }
        cells += 1;
    }
    if small == 0 || cells == small {
        return None;
    }
    let trim = (size * cells as f32 - height) / small as f32;
    (0.30..=0.45)
        .contains(&(trim / size))
        .then(|| ((trim * 0.55).round(), trim))
}

#[test]
fn seal_yu_uses_remaining_column_height_only_for_uniform_katakana() {
    assert_eq!(seal_yu_spacing("キュリュ", 100., 320.), Some((22., 40.)));
    for text in ["キュ\nリュ", "キャリュ", "キュリア", "キリ"] {
        assert_eq!(seal_yu_spacing(text, 100., 320.), None);
    }
}

fn layout_cell_spacing(
    layout: &TextGlyphLayout<'_>,
    before: &str,
    ch: char,
    size: f32,
    full: bool,
    heavy: bool,
    imported_antique: bool,
) -> (f32, f32) {
    // Imported GA reserves about 45% of an em for a centered dot.
    // The folded suffix fit and the actual pen must use the same trim.
    if imported_antique && full && ch == '・' {
        let trim = (size * 0.55).round();
        return ((trim * 0.5).round(), trim);
    }
    // Converted Antique corner quotes have mirrored side bearings.
    // Rounding the two bearings separately can move the following text.
    if imported_antique && full && matches!(ch, '「' | '」') {
        let trim = (size * 0.48).round();
        let bearing = (size * 0.065).round();
        return (if ch == '「' { trim - bearing } else { bearing }, trim);
    }
    if ch == 'ュ'
        && layout.font == "CRＣ＆Ｇ半古印"
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && let Some(spacing) =
            seal_yu_spacing(layout.text, size, layout.bounds[3] - layout.bounds[1])
    {
        return spacing;
    }
    // In imported Antique with mixed leading the corner brackets leave
    // slightly over a third of an em. Uniform columns use normal spacing.
    if matches!(ch, '「' | '」')
        && !full
        && layout.font == "ＤＦＧ極太明朝体"
        && layout.auxiliary_font == Some("I-OTFアンチックStd B")
        && expanded_after_opening(layout.line_spacing_runs)
    {
        let trim = (size * 0.635).round();
        return (if ch == '「' { trim } else { 0. }, trim);
    }
    vertical_cell_spacing(before, ch, size, full, layout.font, heavy)
}

// A small katakana A in a heavy Mincho run has unequal side bearings.
// Use the same reduction for line fitting and glyph placement.
fn vertical_cell_spacing(
    before: &str,
    ch: char,
    size: f32,
    full_kana: bool,
    family: &str,
    heavy_mincho: bool,
) -> (f32, f32) {
    // In converted Antique, a vertical parenthesis occupies a third
    // of a cell. Explicit full-kana runs retain about half a cell.
    if family == "ComicStudio-GA" && matches!(ch, '（' | '）') {
        let trim = (size * if full_kana { 0.465 } else { 2. / 3. }).round();
        let bearing = (size * 0.05).round();
        return (if ch == '（' { trim - bearing } else { bearing }, trim);
    }
    // A small U in the Gothic substitute is taller than other small
    // vowels. Round its inset and trim independently across repetitions.
    if ch == 'ゥ'
        && !full_kana
        && !heavy_mincho
        && matches!(
            family,
            "HGP重ね角ｺﾞｼｯｸH" | "HGS重ね角ｺﾞｼｯｸH" | "ＤＦＧ極太明朝体"
        )
    {
        return ((size * 0.10).round(), (size * 0.185).round());
    }
    // In a compact vertical Antique column the low horizontal bars of
    // small katakana E leave a larger trailing than leading bearing.
    if !full_kana && family == "ComicStudio-GA" && ch == 'ェ' {
        return ((size * 0.20).round(), (size * 0.38).round());
    }
    // Proportional Antique gives small hiragana e a shorter cell
    // than the generic small vowels. Round each bearing separately.
    if !full_kana && family == "ComicStudio-PGA" && ch == 'ぇ' {
        return ((size * 0.12).round(), (size * 0.22).round());
    }
    // In converted Antique the small katakana Ya and Yu have
    // distinct vertical bearings. Retain the full-kana override.
    if !full_kana && matches!(family, "ComicStudio-GA" | "ComicStudio-PGA") {
        match ch {
            // Double corner brackets share a short advance. Their
            // leading and trailing bearings are mirrored in the cell.
            '『' | '』' => {
                let trim = (size * 0.585).round();
                let inset = (size * if ch == '『' { 0.535 } else { 0.05 }).round();
                return (inset, trim);
            }
            'ャ' => return ((size * 0.13).round(), (size * 0.21).round()),
            'ュ' => return ((size * 0.215).round(), (size * 0.38).round()),
            _ => {}
        }
    }
    // Converted HG Mincho keeps a two-thirds space inside a column
    // even with full-size kana. Preserve full-width indentation.
    if ch == '　'
        && (family == "HG明朝B" || (family == "ComicStudio-GA" && !full_kana))
        && !before.trim().is_empty()
    {
        return (0., (size / 3.).round());
    }
    // After full-width Latin letters the converted Gothic substitute
    // keeps a two-thirds space. The extra-bold serif uses half a cell.
    if ch == '　'
        && family == "ＤＦＧ極太明朝体"
        && before.ends_with(|c| matches!(c, 'Ａ'..='Ｚ' | 'ａ'..='ｚ'))
    {
        return (0., (size / if heavy_mincho { 2. } else { 3. }).round());
    }
    // The small A already includes the following long vowel's
    // reduction. An independent long vowel has its own narrow cell.
    if heavy_mincho && ch == 'ー' && !before.ends_with('ァ') {
        return ((size * 0.05).round(), (size * 0.10).round());
    }
    if heavy_mincho && ch == 'ァ' {
        return ((size * 0.14).round(), (size * 0.32).round());
    }
    if heavy_mincho && full_kana && ch == 'ぁ' {
        return ((size * 0.10).round(), (size * 0.21).round());
    }
    // Converted Mincho uses distinct bearings for small katakana.
    // The short horizontal bars of Yu leave more room to trim.
    if family == "ＤＦＧ極太明朝体" && !full_kana && !heavy_mincho {
        match ch {
            'ォ' => {
                let bearing = (size * 0.10).round();
                return (bearing, bearing * 2.);
            }
            'ィ' => return ((size * 0.12).round(), (size * 0.225).round()),
            'ュ' => return ((size * 0.225).round(), (size * 0.385).round()),
            _ => {}
        }
    }
    legacy_cell_spacing(ch, size, full_kana, family)
}

#[test]
fn converted_mincho_distinguishes_small_katakana_bearings() {
    let cell =
        |ch, full, heavy| vertical_cell_spacing("", ch, 120., full, "ＤＦＧ極太明朝体", heavy);
    assert_eq!(cell('ォ', false, false), (12., 24.));
    assert_eq!(cell('ォ', true, false), (0., 0.));
    assert_eq!(cell('ォ', false, true), (18., 30.));
    assert_eq!(cell('オ', false, false), (0., 0.));
    assert_eq!(cell('ィ', false, false), (14., 27.));
    assert_eq!(cell('ュ', false, false), (27., 46.));
    assert_eq!(cell('ュ', true, false), (0., 0.));
}

#[test]
fn vertical_latin_separator_preserves_leading_spaces_and_non_latin_runs() {
    let trim = |prefix, heavy| {
        vertical_cell_spacing(prefix, '　', 150., heavy, "ＤＦＧ極太明朝体", heavy).1
    };
    assert_eq!(trim("Ａ", false), 50.);
    assert_eq!(trim("Ａｂ", true), 75.);
    for prefix in ["", "Ａ　", "A", "字"] {
        assert_eq!(trim(prefix, false), 0.);
        assert_eq!(trim(prefix, true), 0.);
    }
}

#[test]
fn converted_antique_parentheses_keep_outer_bearings() {
    let cell = |ch, full| vertical_cell_spacing("", ch, 120., full, "ComicStudio-GA", false);
    assert_eq!(cell('（', false), (74., 80.));
    assert_eq!(cell('）', false), (6., 80.));
    assert_eq!(cell('（', true), (50., 56.));
    assert_eq!(cell('）', true), (6., 56.));
    assert_eq!(cell('(', false), (0., 0.));
    assert_eq!(
        vertical_cell_spacing("", '（', 120., false, "Other", false),
        (0., 0.)
    );
}

#[test]
fn converted_antique_double_brackets_trim_both_advances() {
    for family in ["ComicStudio-GA", "ComicStudio-PGA"] {
        let cell = |ch, full| vertical_cell_spacing("", ch, 200., full, family, false);
        assert_eq!(cell('『', false), (107., 117.));
        assert_eq!(cell('』', false), (10., 117.));
        assert_eq!(cell('『', true), (0., 0.));
        assert_eq!(cell('「', false), (124., 124.));
    }
    assert_eq!(
        vertical_cell_spacing("", '』', 200., false, "Other", false),
        (0., 0.)
    );
}

#[test]
fn proportional_antique_small_e_only_shortens_converted_cells() {
    let cell = |ch, family, full| vertical_cell_spacing("", ch, 150., full, family, false);
    assert_eq!(cell('ぇ', "ComicStudio-PGA", false), (18., 33.));
    assert_eq!(cell('ぇ', "ComicStudio-PGA", true), (0., 0.));
    assert_eq!(
        cell('ぇ', "ComicStudio-GA", false),
        converted_spacing('ぇ', 150.)
    );
    assert_eq!(
        cell('ぃ', "ComicStudio-PGA", false),
        converted_spacing('ぃ', 150.)
    );
}

#[test]
fn converted_small_katakana_advance_uses_the_requested_face() {
    let cell = |ch, family, full| vertical_cell_spacing("", ch, 200., full, family, false);
    assert_eq!(cell('ュ', "ComicStudio-GA", false), (43., 76.));
    assert_eq!(cell('ャ', "ComicStudio-PGA", false), (26., 42.));
    assert_eq!(cell('ュ', "ComicStudio-GA", true), (0., 0.));
    assert_eq!(cell('ュ', "HG明朝B", false), (30., 50.));
}

#[test]
fn converted_faces_shorten_vertical_ideographic_spaces() {
    let spacing = |font| vertical_cell_spacing("空", '　', 116., false, font, false);
    assert_eq!(spacing("ComicStudio-GA"), (0., 39.));
    assert_eq!(spacing("ComicStudio-PGA"), (0., 39.));
    assert_eq!(spacing("HG明朝B"), (0., 39.));
    assert_eq!(
        vertical_cell_spacing("", '　', 116., false, "ComicStudio-GA", false),
        (0., 0.)
    );
}

#[test]
fn converted_mincho_keeps_indentation_and_shortens_inline_spaces() {
    for full in [false, true] {
        let cell = |prefix| vertical_cell_spacing(prefix, '　', 108., full, "HG明朝B", false);
        assert_eq!(cell(""), (0., 0.));
        assert_eq!(cell("　"), (0., 0.));
        assert_eq!(cell("文"), (0., 36.));
    }
    assert_eq!(
        vertical_cell_spacing("文", '　', 108., true, "ComicStudio-GA", false),
        (0., 0.)
    );
}

#[test]
fn extra_bold_mincho_small_katakana_has_a_shorter_vertical_advance() {
    let spacing = |ch, heavy| vertical_cell_spacing("", ch, 150., true, "ＤＦＧ極太明朝体", heavy);
    assert_eq!(spacing('ァ', true), (21., 48.));
    assert_eq!(spacing('ー', true), (8., 15.));
    assert_eq!(
        vertical_cell_spacing("ファ", 'ー', 150., true, "ＤＦＧ極太明朝体", true),
        (0., 0.)
    );
    assert_eq!(spacing('ー', false), (0., 0.));
    assert_eq!(spacing('ア', true), (0., 0.));
    assert_eq!(spacing('ァ', false), (0., 0.));
    assert_eq!(spacing('っ', true), (57., 57.));
}

fn legacy_cell_spacing(ch: char, size: f32, full_kana: bool, family: &str) -> (f32, f32) {
    if !full_kana && ch == 'ェ' && matches!(family, "HGP重ね角ｺﾞｼｯｸH" | "HGS重ね角ｺﾞｼｯｸH")
    {
        return ((size * 0.19).round(), (size * 0.37).round());
    }
    // Proportional Antique leaves roughly two thirds of a vertical
    // cell for an ideographic space, even between full-pitch runs.
    if ch == '　' && family == "ComicStudio-PGA" {
        return (0., (size * 0.34).round());
    }
    // Imported Antique with full-width kana retains half a cell for
    // punctuation. The opening quote keeps a small leading bearing.
    if full_kana
        && family == "ComicStudio-GA"
        && matches!(ch, '「' | '」' | '【' | '】' | '、' | '。')
    {
        let inset = match ch {
            '「' | '【' => (size * 0.4).round(),
            '】' => (size * 0.1).round(),
            _ => 0.,
        };
        return (inset, (size * 0.5).round());
    }
    let heavy = full_kana && family == "HGS重ね角ｺﾞｼｯｸH";
    // Heavy Gothic corner brackets retain a wider advance than
    // dialogue punctuation. The opening bracket also shifts inward.
    if heavy && matches!(ch, '「' | '」') {
        let trim = (size * 0.38).round();
        return (if ch == '「' { trim } else { 0. }, trim);
    }
    // An explicit extra-bold Mincho run keeps the small tsu near
    // the leading edge and advances about 62% of a full cell.
    if full_kana && family == "ＤＦＧ極太明朝体" && ch == 'っ' {
        let trim = (size * 0.38).round();
        return (trim, trim);
    }
    if full_kana && ch != '・' && ('ぁ'..='ヿ').contains(&ch) {
        (0., 0.)
    } else {
        converted_spacing(ch, size)
    }
}

// An auxiliary Antique face leaves a narrow outside bearing while
// preserving the advance of the following upright glyph.
fn mincho_corner_offset(ch: char, size: f32, family: &str, auxiliary: Option<&str>) -> f32 {
    if family != "ＤＦＧ極太明朝体" || auxiliary != Some("I-OTFアンチックStd B") {
        return 0.;
    }
    let bearing = (size * 0.045).round();
    match ch {
        '「' => -bearing,
        '」' => bearing,
        _ => 0.,
    }
}

#[cfg(test)]
fn vertical_spacing_layout() -> TextGlyphLayout<'static> {
    static EMPTY: [Vec<(usize, usize, bool)>; 2] = [Vec::new(), Vec::new()];
    TextGlyphLayout {
        transform: Transform::identity(),
        text: "字\n「字」",
        outer_ruby: false,
        tight_ruby: false,
        ruby_pitch: None,
        font: "ＤＦＧ極太明朝体",
        postscript: None,
        auxiliary_font: Some("I-OTFアンチックStd B"),
        bounds: [0., 0., 500., 600.],
        font_size: 200.,
        vertical: true,
        style_flags: 0,
        font_runs: &[],
        folded_style: 0,
        style_runs: &[],
        decoration_runs: &EMPTY,
        anti_alias: false,
        balloon: false,
        alignment: TextAlignment::Start,
        color: [0; 3],
        opacity: 1.,
        width_runs: &[],
        tracking_runs: &[],
        size_runs: &[],
        line_spacing_runs: &[(0, 4, 0.), (4, 13, 60.)],
    }
}

#[test]
fn imported_antique_dot_keeps_equal_bearings_in_a_short_cell() {
    let layout = TextGlyphLayout {
        font: "ComicStudio-GA",
        text: "甲・乙",
        auxiliary_font: None,
        line_spacing_runs: &[],
        ..vertical_spacing_layout()
    };
    let dot =
        |full, imported| layout_cell_spacing(&layout, "甲", '・', 200., full, false, imported);
    assert_eq!(dot(true, true), (55., 110.));
    assert_eq!(dot(false, true), converted_spacing('・', 200.));
    assert_eq!(dot(true, false), converted_spacing('・', 200.));
}

#[test]
fn imported_antique_corner_quotes_share_the_same_advance() {
    let layout = TextGlyphLayout {
        font: "ComicStudio-GA",
        text: "「字」",
        auxiliary_font: None,
        line_spacing_runs: &[],
        ..vertical_spacing_layout()
    };
    let cell = |ch, size| layout_cell_spacing(&layout, "", ch, size, true, false, true);
    assert_eq!(cell('「', 200.), (83., 96.));
    assert_eq!(cell('」', 200.), (13., 96.));
    for size in [87., 108., 116.] {
        let (a, trim) = cell('「', size);
        let (b, end) = cell('」', size);
        assert_eq!(trim, end);
        assert_eq!(a + b, trim);
    }
    assert_eq!(cell('【', 200.), (80., 100.));
}

#[test]
fn mixed_leading_shortens_both_mincho_corner_cells() {
    let mut layout = vertical_spacing_layout();
    let cell = |l: &TextGlyphLayout<'_>, ch| {
        layout_cell_spacing(l, "", ch, l.font_size, false, false, false)
    };
    assert_eq!(cell(&layout, '「'), (127., 127.));
    assert_eq!(cell(&layout, '」'), (0., 127.));
    layout.line_spacing_runs = &[(0, 13, 60.)];
    assert_eq!(cell(&layout, '「'), (124., 124.));
}

#[test]
fn compact_mincho_brackets_keep_mirrored_bearings() {
    let aux = Some("I-OTFアンチックStd B");
    let offset = |c, aux| mincho_corner_offset(c, 200., "ＤＦＧ極太明朝体", aux);
    assert_eq!(offset('「', aux), -9.);
    assert_eq!(offset('」', aux), 9.);
    assert_eq!(offset('あ', aux), 0.);
    assert_eq!(offset('「', None), 0.);
    assert_eq!(mincho_corner_offset('「', 200., "ComicStudio-GA", aux), 0.);
}

#[test]
fn full_pitch_antique_lenticular_brackets_share_one_cell() {
    let spacing = |ch, full| legacy_cell_spacing(ch, 200., full, "ComicStudio-GA");
    assert_eq!(spacing('【', true), (80., 100.));
    assert_eq!(spacing('】', true), (20., 100.));
    assert_eq!(spacing('【', false), (116., 125.));
    assert_eq!(spacing('】', false), (9., 125.));
}

#[test]
fn compact_antique_small_e_shortens_only_its_own_vertical_cell() {
    let cell = |ch, full| vertical_cell_spacing("", ch, 108., full, "ComicStudio-GA", false);
    assert_eq!(cell('ェ', false), (22., 41.));
    assert_eq!(cell('ェ', true), (0., 0.));
    assert_eq!(cell('エ', false), (0., 0.));
    assert_eq!(cell('ァ', false), (16., 27.));
}

#[test]
fn heavy_serif_substitution_retains_its_own_small_vowel_pitch() {
    let spacing = |heavy| vertical_cell_spacing("ウ", 'ゥ', 200., false, "ＤＦＧ極太明朝体", heavy);
    assert_eq!(spacing(false), (20., 37.));
    assert_eq!(spacing(true), (30., 50.));
}

#[test]
fn small_gothic_u_keeps_its_tall_cell_across_repetitions() {
    for family in ["ＤＦＧ極太明朝体", "HGP重ね角ｺﾞｼｯｸH", "HGS重ね角ｺﾞｼｯｸH"]
    {
        let spacing = |before, full| vertical_cell_spacing(before, 'ゥ', 160., full, family, false);
        assert_eq!(spacing("", false), (16., 30.));
        assert_eq!(spacing("ゥ", false), (16., 30.));
        assert_eq!(spacing("", true), (0., 0.));
    }
    assert_eq!(
        vertical_cell_spacing("", 'ゥ', 160., false, "ComicStudio-GA", false),
        (24., 40.)
    );
}

#[test]
fn small_katakana_e_has_a_shorter_proportional_gothic_cell() {
    let family = "HGP重ね角ｺﾞｼｯｸH";
    assert_eq!(legacy_cell_spacing('ェ', 100., false, family), (19., 37.));
    assert_eq!(
        legacy_cell_spacing('ェ', 100., false, "HGS重ね角ｺﾞｼｯｸH"),
        (19., 37.)
    );
    assert_eq!(legacy_cell_spacing('ァ', 100., false, family), (15., 25.));
    assert_eq!(legacy_cell_spacing('ェ', 100., true, family), (0., 0.));
    assert_eq!(
        legacy_cell_spacing('ェ', 100., false, "ComicStudio-GA"),
        (15., 25.)
    );
}

#[test]
fn full_width_antique_punctuation_retains_a_half_cell() {
    let measure = |ch| legacy_cell_spacing(ch, 108., true, "ComicStudio-GA");
    assert_eq!(measure('「'), (43., 54.));
    for ch in ['」', '、', '。'] {
        assert_eq!(measure(ch), (0., 54.));
    }
    assert_eq!(measure('っ'), (0., 0.));
    assert_eq!(
        legacy_cell_spacing('「', 108., false, "ComicStudio-GA"),
        converted_spacing('「', 108.)
    );
    assert_eq!(
        legacy_cell_spacing('。', 108., true, "HG明朝B"),
        converted_spacing('。', 108.)
    );
}

#[test]
fn proportional_space_does_not_shorten_fixed_antique_text() {
    assert_eq!(
        legacy_cell_spacing('　', 100., false, "ComicStudio-PGA"),
        (0., 34.)
    );
    assert_eq!(
        legacy_cell_spacing('　', 100., false, "ComicStudio-GA"),
        (0., 0.)
    );
}

#[test]
fn explicit_mincho_run_trims_small_tsu_only() {
    let face = "ＤＦＧ極太明朝体";
    assert_eq!(legacy_cell_spacing('っ', 100., true, face), (38., 38.));
    assert_eq!(legacy_cell_spacing('つ', 100., true, face), (0., 0.));
    assert_eq!(legacy_cell_spacing('っ', 100., false, face), (17., 28.));
}

#[test]
fn imported_full_pitch_kana_still_trim_brackets() {
    let heavy = "HGS重ね角ｺﾞｼｯｸH";
    assert_eq!(legacy_cell_spacing('「', 100., true, heavy), (38., 38.));
    assert_eq!(legacy_cell_spacing('」', 100., true, heavy), (0., 38.));
    assert_eq!(
        legacy_cell_spacing('ッ', 100., true, "ComicStudio-GA"),
        (0., 0.)
    );
    assert_eq!(
        legacy_cell_spacing('ッ', 100., false, "ComicStudio-GA"),
        (17., 28.)
    );
    assert_eq!(
        legacy_cell_spacing('「', 100., true, "ComicStudio-GA"),
        (40., 50.)
    );
    assert_eq!(
        legacy_cell_spacing('「', 100., false, "ComicStudio-GA"),
        (62., 62.)
    );
}

#[test]
fn small_kana_move_within_the_shortened_cell() {
    assert_eq!(converted_spacing('ゃ', 100.), (13., 21.));
    assert_eq!(converted_spacing('ぃ', 100.), (9., 16.));
    assert_eq!(converted_spacing('・', 150.), (54., 107.));
    assert_eq!(
        legacy_cell_spacing('・', 150., true, "ComicStudio-GA"),
        (54., 107.)
    );
    assert_eq!(converted_spacing('ア', 100.), (0., 0.));
    assert_eq!(converted_spacing('ァ', 100.), (15., 25.));
    assert_eq!(converted_spacing('っ', 100.), (17., 28.));
}

#[test]
fn converted_brackets_trim_the_outer_bearings() {
    assert_eq!(converted_spacing('【', 200.), (116., 125.));
    assert_eq!(converted_spacing('】', 200.), (9., 125.));
    assert_eq!(converted_spacing('「', 100.), (62., 62.));
    assert_eq!(converted_spacing('」', 100.), (0., 62.));
}

pub(super) fn uses_legacy_gothic_fallback(name: &str) -> bool {
    matches!(
        name,
        "ComicStudio-GA"
            | "ComicStudio-PGA"
            | "ComicStudio-GT"
            | "CRＣ＆Ｇ半古印"
            | "HGS重ね角ｺﾞｼｯｸH"
            | "HGP重ね角ｺﾞｼｯｸH"
            | "HGP創英角ｺﾞｼｯｸUB"
            | "HGS創英角ｺﾞｼｯｸUB"
            | "HG重ね角ｺﾞｼｯｸH"
            | "HG明朝B"
            | "HGP明朝B"
            | "ＤＦＧ極太明朝体"
    )
}

impl TextGlyphLayout<'_> {
    // Legacy proportional Gothic headings use proportional Latin
    // advances when the named face isn't installed.
    fn legacy_heading(&self) -> bool {
        !self.vertical
            && uses_legacy_gothic_fallback(self.font)
            && (self.font.starts_with("HGP")
                || (self.font.starts_with("HGS") && !self.text.contains(['\n', '\r'])))
    }

    fn converted_vertical(&self) -> bool {
        self.vertical
            && self.ruby_pitch.is_none()
            && self.postscript.is_none()
            && uses_legacy_gothic_fallback(self.font)
    }
}

// Blank vertical paragraphs have no glyph outlines but still occupy
// a cell and receive their own pitch. Check the full span before
// assigning positions to the nonempty columns.
fn spaced_columns(
    text: &str,
    width: f32,
    size: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let cell = (size * 1.04).ceil();
    let fit = |cell: f32, tolerance: f32| {
        let mut used = cell;
        let mut blank = false;
        let mut positions = Vec::new();
        for (byte, line) in lines(text) {
            if byte > 0 {
                let pitch = 1. + value_at(spacing, byte).unwrap_or(0.) / size;
                if !(0.5..=4.).contains(&pitch) {
                    return None;
                }
                used += (cell * pitch).round();
            }
            if line.trim().is_empty() {
                blank = true;
            } else {
                positions.push(used - cell * 0.5);
            }
        }
        if !blank || used <= 0. || (used - width).abs() > tolerance {
            return None;
        }
        for x in &mut positions {
            *x = width * (1. - *x / used);
        }
        Some(positions)
    };
    // A one-pixel difference in the rounded cell accumulates across
    // long paragraphs. Only accept the larger cell on an exact fit.
    fit(cell, size * 0.06).or_else(|| fit(cell + 1., 0.))
}

// A size change after a blank column belongs to the new column.
// The incoming spacing multiplies the preceding cell, including when
// that cell was empty. The final cell has no following pitch.
fn mixed_blank_centers(
    text: &str,
    width: f32,
    size: f32,
    sizes: &[(usize, usize, f32)],
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let mut used = 0.;
    let mut previous = 0.;
    let mut centers = Vec::new();
    let mut blank = false;
    let mut mixed = false;
    for (byte, line) in lines(text) {
        let em = value_at(sizes, byte).unwrap_or(size);
        if line
            .char_indices()
            .any(|(offset, _)| value_at(sizes, byte + offset).unwrap_or(size) != em)
        {
            return None;
        }
        // Include the end pixel even for an integral scaled em.
        let cell = (em * 1.04).floor() + 1.;
        if byte != 0 {
            let pitch = 1. + value_at(spacing, byte).unwrap_or(0.) / size;
            if !(0.5..=4.).contains(&pitch) {
                return None;
            }
            used += (previous * pitch).round();
            mixed |= previous != cell;
        }
        if line.trim().is_empty() {
            blank = true;
        } else {
            centers.push(width - used - cell * 0.5);
        }
        previous = cell;
    }
    (blank && mixed && used + previous == width).then_some(centers)
}

#[test]
fn mixed_blank_uses_previous_cell_and_incoming_spacing() {
    let centers = |width, end| {
        mixed_blank_centers("A\r\n\r\nBC", width, 100., &[(5, end, 50.)], &[(3, 7, 50.)])
    };
    assert_eq!(centers(369., 7), Some(vec![316.5, 26.5]));
    assert_eq!(centers(370., 7), None);
    assert_eq!(centers(369., 6), None);
}

#[test]
fn rounded_blank_cells_require_an_exact_span() {
    let text = "A\n\n\n\n\n\nB";
    let x = spaced_columns(text, 735., 100., &[]).unwrap();
    assert!((x[0] - 682.5).abs() < 0.001 && (x[1] - 52.5).abs() < 0.001);
    assert!(spaced_columns(text, 736., 100., &[]).is_none());
}

#[test]
fn blank_middle_column_keeps_incoming_pitch_and_has_no_ink() {
    let text = "A\n\nB";
    let spacing = [(2, 3, 25.)];
    let x = spaced_columns(text, 338., 100., &spacing).unwrap();
    assert_eq!(x.len(), 2);
    assert!((x[0] - 286.).abs() < 0.001 && (x[1] - 52.).abs() < 0.001);
    assert!(spaced_columns(text, 208., 100., &spacing).is_none());
}

// With a leading line break the unstyled blank column may have a
// different face. Anchor the styled columns at the opposite edge.
fn left_anchored_columns(metrics: &[(f32, f32)], cell_factor: f32) -> Vec<f32> {
    let mut left = 0.;
    let mut positions = Vec::with_capacity(metrics.len());
    for &(size, pitch) in metrics.iter().rev() {
        let cell = size * cell_factor;
        positions.push(left + cell * 0.5);
        left += cell * pitch;
    }
    positions.reverse();
    positions
}

#[test]
fn blank_leading_column_does_not_redistribute_text() {
    let centers = left_anchored_columns(&[(100., 1.), (100., 1.3)], 1.05);
    assert!((centers[0] - 189.).abs() < 0.01);
    assert!((centers[1] - 52.5).abs() < 0.01);
}

// Imported proportional captions use a single em per row, even
// when the row contains an ellipsis. Leading belongs to the next row.
fn proportional_mincho_rows(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let mut positions = Vec::new();
    let mut top = 0.;
    for (offset, line) in lines(text) {
        if line.trim().is_empty() {
            return None;
        }
        if offset > 0 {
            let step = size + value_at(spacing, offset)?;
            if !(size * 0.5..=size * 4.).contains(&step) {
                return None;
            }
            top += step.round();
        }
        positions.push(top + (size * 0.88).round());
    }
    (positions.len() > 1 && (height - top - size.floor()).abs() <= 1.).then_some(positions)
}

#[test]
fn proportional_mincho_validates_the_whole_caption_height() {
    let rows = |text, height| proportional_mincho_rows(text, 100., height, &[(6, 12, 20.)]);
    assert_eq!(rows("字…\r\n次", 220.), Some(vec![88., 208.]));
    assert!(rows("字…\r\n次", 200.).is_none());
    assert!(rows("字…\n\n次", 320.).is_none());
    assert!(rows("字", 100.).is_none());
}

// Converted HG captions can retain a Latin-height line box for the
// terminating break, even when all visible letters are Japanese.
fn hg_caption_baselines(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    if let Some((_, row)) = lines(text).next()
        && !row.is_empty()
        && row.len() < text.len()
        && lines(text).count() == 1
        && row.chars().all(|ch| !ch.is_ascii() && ch != '…')
        && (height - size.floor() * 1.115).abs() <= 2.
    {
        return Some(vec![(height * 0.875).round()]);
    }
    mincho_baselines(text, size, height, spacing)
}

#[test]
fn hg_caption_keeps_the_terminal_break_in_the_line_height() {
    let rows = |s| hg_caption_baselines(s, 100., 112., &[]);
    assert_eq!(rows("甲乙\r\n"), Some(vec![98.]));
    assert_eq!(rows("甲乙"), None);
    assert_eq!(rows("甲!"), Some(vec![90.]));
    assert_eq!(rows("甲\n乙"), None);
}

// Imported horizontal Mincho frames use a whole-pixel em. Latin marks
// and the ellipsis reserve a taller cell, including its extra leading
// when calculating the distance to the next row.
fn mincho_baselines(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let em = size.floor().max(1.);
    let mut positions = Vec::new();
    let mut span = 0.;
    let mut previous = 0.;
    for (offset, line) in lines(text) {
        if line.trim().is_empty() {
            return None;
        }
        let pitch = 1. + value_at(spacing, offset).unwrap_or(0.) / size;
        if !(0.5..=4.).contains(&pitch) {
            return None;
        }
        span += (previous * pitch).round();
        let mixed = line.chars().any(|ch| ch.is_ascii() || ch == '…');
        let cell = if mixed { (em * 1.115).round() } else { em };
        let baseline = if mixed {
            (em * 0.897).round()
        } else {
            (em * 0.859375).round()
        };
        positions.push(span + baseline);
        previous = cell;
    }
    let residual = height - span - previous;
    if residual.abs() > 2. {
        return None;
    }
    if positions.len() > 1 {
        *positions.last_mut()? += residual;
    }
    Some(positions)
}

#[test]
fn mixed_mincho_leading_belongs_to_the_previous_row() {
    assert_eq!(mincho_baselines("文字", 100., 100., &[]), Some(vec![86.]));
    assert_eq!(mincho_baselines("A…", 100., 112., &[]), Some(vec![90.]));
    assert_eq!(
        mincho_baselines("A…\n文字", 100., 246., &[(5, 11, 30.)]),
        Some(vec![90., 232.])
    );
    assert!(mincho_baselines("A…", 100., 100., &[]).is_none());
    assert!(mincho_baselines("A…\n\n文字", 100., 312., &[]).is_none());
}

// Some converted Gothic captions include the taller line-break cell
// in every pitch but end with a plain Japanese cell. Only use this
// layout when the saved height accounts for the entire pitched span.
fn gothic_caption_baselines(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let em = size.round().max(1.);
    let cell = (em * 1.115).round();
    // The Japanese baseline is at 55/64 em, including on the last row.
    let descent = (em * (9. / 64.)).ceil();
    let mut ys = Vec::new();
    let mut span = 0.;
    for (offset, line) in lines(text) {
        if line.trim().is_empty() || line.chars().any(|ch| ch.is_ascii()) {
            return None;
        }
        if offset != 0 {
            let pitch = 1. + value_at(spacing, offset).unwrap_or(0.) / size;
            if !(0.5..=4.).contains(&pitch) {
                return None;
            }
            span += (cell * pitch).round();
        }
        ys.push(span + cell - descent);
    }
    if ys.len() < 2 || (span + em - height).abs() > 1. {
        return None;
    }
    *ys.last_mut()? = height - descent;
    Some(ys)
}

// A parenthesized caption can define the alignment span but start
// at the visible left edge of the opening mark. Keep all rows on
// the same axis by accounting for that bearing once for the block.
fn caption_left_bearing(text: &str, left: f32, em: f32) -> f32 {
    if text.starts_with('（') && text.ends_with('）') && (0.0..em * 0.25).contains(&left) {
        left.floor()
    } else {
        0.
    }
}

#[test]
fn caption_bearing_requires_paired_parentheses_and_a_narrow_margin() {
    assert_eq!(caption_left_bearing("（甲）", 15.5, 100.), 15.);
    assert_eq!(caption_left_bearing("（甲", 15.5, 100.), 0.);
    assert_eq!(caption_left_bearing("（甲）", 30., 100.), 0.);
}

#[test]
fn gothic_caption_short_last_row_uses_incoming_pitch() {
    let text = "一二\r\n（三）";
    let pitch = [(8, text.len(), 30.)];
    assert_eq!(
        gothic_caption_baselines(text, 100., 246., &pitch),
        Some(vec![97., 231.])
    );
    assert_eq!(gothic_caption_baselines(text, 100., 246., &[]), None);
}

#[test]
fn gothic_captions_leave_a_short_last_row() {
    let rows = |h| gothic_caption_baselines("甲\r\n乙\r\n丙", 100., h, &[(5, 13, 25.)]);
    assert_eq!(rows(380.), Some(vec![97., 237., 365.]));
    assert_eq!(rows(350.), None);
    assert_eq!(gothic_caption_baselines("甲\n\n乙", 100., 324., &[]), None);
}

// Imported seal-style captions use a taller line box for an ellipsis.
// When all rows have the same metrics, recover that box from the saved
// height and incoming line pitches, including any extra leading.
fn seal_baselines(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let tall = text.contains('…');
    let em = size.floor().max(1.);
    let mut rows = Vec::new();
    let mut units = 0.;
    for (offset, line) in lines(text) {
        if line.trim().is_empty() || line.contains('…') != tall {
            return None;
        }
        if offset > 0 {
            let pitch = 1. + value_at(spacing, offset).unwrap_or(0.) / size;
            if !(0.5..=4.).contains(&pitch) {
                return None;
            }
            units += pitch;
        }
        rows.push(units);
    }
    let cell = height / (1. + units);
    let baseline = if tall && (1.10..=1.16).contains(&(cell / em)) {
        // Measured baseline within the expanded box, in canvas pixels.
        (cell.round() * 0.8125 - 1.5).round()
    } else if !tall && (cell - em).abs() <= 1. {
        (em * 0.859375).round()
    } else {
        return None;
    };
    for row in &mut rows {
        *row = (*row * cell).round() + baseline;
    }
    Some(rows)
}

#[test]
fn seal_caption_recovers_equal_cells_from_the_pitched_span() {
    let pitch = [(7, 13, 30.)];
    assert_eq!(
        seal_baselines("甲…\n乙…", 100., 258., &pitch),
        Some(vec![90., 236.])
    );
    assert_eq!(seal_baselines("甲", 100., 100., &[]), Some(vec![86.]));
    assert!(seal_baselines("甲…\n乙", 100., 258., &pitch).is_none());
    assert!(seal_baselines("甲…", 100., 100., &[]).is_none());
}

// A single converted caption containing a Latin ellipsis reserves
// the mixed face's descender. The shaped width is checked separately.
fn antique_single_baseline(text: &str, em: f32, height: f32) -> Option<f32> {
    (text.contains('…')
        && !text.contains(['\n', '\r'])
        && (height - (em * 1.11).round()).abs() <= 1.)
        .then(|| height - (em.round() * 0.21).round())
}

#[test]
fn antique_single_row_requires_a_mixed_line_box() {
    let baseline = |s, h| antique_single_baseline(s, 100., h);
    assert_eq!(baseline("朝…夕", 112.), Some(91.));
    assert_eq!(baseline("朝…夕", 100.), None);
    assert_eq!(baseline("朝…\n夕", 111.), None);
    assert_eq!(baseline("朝夕", 111.), None);
}

// Legacy Antique paragraphs reserve extra vertical space for the
// typeface. Use the incoming pitch for each row, including blank rows
// that produced no outline. The saved frame can omit the last leading.
fn antique_rows(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
    proportional: bool,
) -> Option<Vec<f32>> {
    let cell = (size * 1.11).round();
    let mut span = 0.;
    let mut centers = Vec::new();
    for (byte, row) in lines(text) {
        if byte > 0 {
            let pitch = 1. + value_at(spacing, byte).unwrap_or(0.) / size;
            if !(0.5..=4.).contains(&pitch) {
                return None;
            }
            span += (cell * pitch).round();
        }
        if !row.trim().is_empty() {
            if proportional {
                // Use the line box, not each row's ink height, for the baseline.
                // MS PGothic descends 36/256 em below it. A Latin row
                // reserves additional room for the mixed face's descenders.
                let em = size.round();
                let mixed = row.chars().any(|c| c.is_ascii_alphanumeric() || c == '…');
                let descent = if mixed {
                    (em * 0.21).round()
                } else {
                    (em * (36. / 256.)).round()
                };
                centers.push((span + cell).min(height) - descent);
            } else {
                centers.push((span + cell * 0.55).min(height - size * 0.5));
            }
        }
    }
    let last = height - span;
    (span > 0. && ((last - cell).abs() <= 1. || (last - size).abs() <= 1.)).then_some(centers)
}

#[test]
fn antique_paragraph_preserves_empty_row_and_first_line_origin() {
    let text = "A\r\n\r\nB";
    let spacing = [(3, 6, 30.)];
    let ys = antique_rows(text, 100., 399., &spacing, false).unwrap();
    assert_eq!(ys.len(), 2);
    assert!((ys[0] - 61.05).abs() < 0.001);
    assert_eq!(ys[1], 349.);
    assert!(antique_rows(text, 100., 320., &spacing, false).is_none());
}

// A new row's paragraph settings specify its distance from the
// preceding row. The first line has no preceding gap.
fn row_centers(height: f32, size: f32, pitches: impl Iterator<Item = f32>) -> Option<Vec<f32>> {
    let mut centers = vec![size * 0.5];
    let mut span = 0.;
    for pitch in pitches.skip(1) {
        span += pitch * size;
        centers.push(size * 0.5 + span);
    }
    if span <= 0. || (span + size - height).abs() > size * 0.1 {
        return None;
    }
    for y in &mut centers {
        *y += (height - size - span) * (*y - size * 0.5) / span;
    }
    Some(centers)
}

#[test]
fn paragraph_spacing_belongs_to_the_incoming_row() {
    let ys = row_centers(375., 100., [1., 1.25, 1.5].into_iter()).unwrap();
    assert_eq!(ys, vec![50., 175., 325.]);
    assert!(row_centers(450., 100., [1., 1.25, 1.5].into_iter()).is_none());
}

// A two-size Mincho title reserves full cells at the outside edges.
// Keep the intervening leading out of the two ink boxes.
fn mincho_title_centers(height: f32, title: f32, subtitle: f32, pitch: f32) -> Option<[f32; 2]> {
    (title > subtitle && pitch > 1. && (height - title * pitch - subtitle).abs() <= title * 0.08)
        .then_some([title * 0.5, height - subtitle * 0.47])
}

#[test]
fn mincho_title_keeps_the_smaller_row_at_the_bottom() {
    assert_eq!(
        mincho_title_centers(225., 100., 75., 1.5),
        Some([50., 189.75])
    );
    assert!(mincho_title_centers(190., 100., 75., 1.5).is_none());
    assert!(mincho_title_centers(250., 100., 100., 1.5).is_none());
}

fn antique_caption_centers(
    text: &str,
    size: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<Vec<f32>> {
    let mut centers = row_centers(
        height,
        size,
        lines(text).map(|(offset, _)| 1. + value_at(spacing, offset).unwrap_or_default() / size),
    )?;
    // The mixed Mincho/Gothic baseline sits just above the standard
    // display face baseline. Keep the correction independent of pitch.
    for center in &mut centers {
        *center -= size * 0.012;
    }
    Some(centers)
}

#[test]
fn antique_caption_uses_only_matching_full_cell_spans() {
    let rows = |h| antique_caption_centers("字\r\nかな", 100., h, &[(5, 11, 25.)]);
    let centers = rows(225.).unwrap();
    assert!((centers[0] - 48.8).abs() < 0.01);
    assert!((centers[1] - centers[0] - 125.).abs() < 0.01);
    assert!(rows(250.).is_none());
}

// A pair of horizontal capitals may be wider than the preceding
// Japanese column. Keep the preceding pitch and center the capitals
// in the residual span only if it fits a wide Latin pair.
fn mincho_capital_centers(
    text: &str,
    width: f32,
    height: f32,
    em: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<(Vec<f32>, f32)> {
    let mut rows = lines(text);
    let (_, first) = rows.next()?;
    let (offset, last) = rows.next()?;
    if rows.next().is_some()
        || first.is_empty()
        || first.chars().any(|c| c.is_ascii())
        || !last
            .char_indices()
            .any(|(i, _)| folded_capital_pair("HG明朝B", last, i))
        || em < 1.
    {
        return None;
    }
    let pitch = 1. + value_at(spacing, offset)? / em;
    let wide = em.floor() * 1.33;
    let tail = width - wide * pitch;
    if pitch <= 1. || !(1.4..=1.5).contains(&(tail / em)) {
        return None;
    }
    // Each horizontal pair, including the final punctuation, reserves
    // the same leading. Reject partial pairs and mixed Latin words.
    let mut cells = 0;
    let mut pairs = 0;
    for (i, ch) in last.char_indices() {
        if ch.is_ascii() {
            if !mark_pair(last, i) {
                return None;
            }
            pairs += 1;
        } else {
            cells += 1;
        }
    }
    let pairs = pairs / 2;
    let gap = (height - em.floor() * (cells + pairs) as f32) / pairs as f32;
    if (gap - em * 0.15).abs() > 1. {
        return None;
    }
    let bearing = (em / 128.).round();
    Some((vec![width - wide * 0.5, tail * 0.5 - bearing], gap))
}

#[test]
fn mincho_capitals_reserve_the_remaining_wide_column() {
    let place = |text, width| mincho_capital_centers(text, width, 315., 100., &[(0, 100, 30.)]);
    let (pos, gap) = place("右\n字AB列", 318.).unwrap();
    assert!((pos[1] - 71.55).abs() < 0.01);
    assert_eq!(gap, 15.);
    assert!(place("右\n字AB列", 280.).is_none());
    assert!(place("右\n字ABC列", 318.).is_none());
}

// A leading digit pair in the last Mincho column can determine both
// the width of that column and the advance to the first upright glyph.
// Require the saved dimensions to agree before overriding the em.
fn mincho_digit_columns(
    text: &str,
    width: f32,
    height: f32,
    source_em: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<(Vec<f32>, f32)> {
    let mut rows = lines(text).peekable();
    let em = source_em.floor();
    if em < 1. {
        return None;
    }
    let wide = 1.33 * em;
    let mut right = width;
    let mut centers = Vec::new();
    while let Some((_, row)) = rows.next() {
        if let Some(&(offset, _)) = rows.peek() {
            if row.is_empty() || row.chars().any(|c| c.is_ascii()) {
                return None;
            }
            let pitch = 1. + value_at(spacing, offset)? / source_em;
            if pitch <= 1. {
                return None;
            }
            centers.push(right - wide * 0.5);
            right -= wide * pitch;
        } else {
            let rest = row
                .strip_prefix(|c: char| c.is_ascii_digit())?
                .strip_prefix(|c: char| c.is_ascii_digit())?;
            if centers.is_empty() || rest.is_empty() || rest.chars().any(|c| c.is_ascii()) {
                return None;
            }
            let cell = height - em * rest.chars().count() as f32;
            if (cell - em * 1.15).abs() > 1. || (right - cell).abs() > 2. {
                return None;
            }
            centers.push(right * 0.5);
            return Some((centers, cell - em));
        }
    }
    None
}

#[test]
fn mincho_digits_require_matching_height_and_column_span() {
    let place = |s, w, h| mincho_digit_columns(s, w, h, 100., &[(0, 100, 30.)]);
    let (centers, gap) = place("甲乙\n12月", 288., 215.).unwrap();
    assert_eq!(centers.len(), 2);
    assert!((centers[1] - 57.55).abs() < 0.01);
    assert_eq!(gap, 15.);
    assert!(place("甲乙\n12月", 300., 215.).is_none());
    assert!(place("甲乙\n12月", 288., 200.).is_none());
    assert!(place("甲乙\n123月", 288., 215.).is_none());
}

// Vertical Antique digits use a wider horizontal cell than the
// paired punctuation at the end of the next column. Recover the
// first cell from the incoming pitch and the final cell's bearings.
fn antique_digit_columns(text: &str, width: f32, columns: &[(f32, f32)]) -> Option<Vec<f32>> {
    let &[(em, _), (last, pitch)] = columns else {
        return None;
    };
    if em != last || pitch <= 1. || em <= 0. {
        return None;
    }
    let final_cell = em * 1.02;
    let wide = (width - final_cell) / pitch;
    if (wide - 1.14 * em).abs() > 1. {
        return None;
    }
    let mut rows = lines(text);
    let first = rows.next()?.1;
    let tail = rows.next()?.1;
    if !first
        .as_bytes()
        .windows(2)
        .any(|pair| pair.iter().all(u8::is_ascii_digit))
        || tail.len() - tail.trim_end_matches(['!', '?']).len() != 2
    {
        return None;
    }
    Some(vec![width - wide * 0.5, final_cell * 0.5])
}

#[test]
fn antique_digits_keep_extra_bearing_in_the_first_column() {
    let centers = |text, width| antique_digit_columns(text, width, &[(80., 1.), (80., 1.25)]);
    assert_eq!(centers("第23回\n終了!?", 195.6), Some(vec![150., 40.8]));
    assert!(centers("第23回\n終了!?", 210.).is_none());
    assert!(centers("第3回\n終了!!", 195.).is_none());
    assert!(centers("第23回\n終了", 195.).is_none());
}

// Mixed-size columns are centered on the largest glyph in each.
// Adjacent cells contribute half of their own width to the pitch.
fn mixed_centers(width: f32, columns: &[(f32, f32)]) -> Option<Vec<f32>> {
    let first = columns.first()?.0;
    let last = columns.last()?.0;
    let gap = |p: &[(f32, f32)]| (p[0].0 + p[1].0) * 0.5 * p[1].1;
    let span = columns.windows(2).map(gap).sum::<f32>();
    let available = width - (first + last) * 0.5;
    if span <= 0. || (available - span).abs() > first * 0.05 {
        return None;
    }
    let mut x = width - first * 0.5;
    let mut centers = vec![x];
    for pair in columns.windows(2) {
        x -= gap(pair) * available / span;
        centers.push(x);
    }
    Some(centers)
}

// A compressed final column can still reserve the full cross-axis
// bearing of folded punctuation. Check the saved width against the
// preceding pitch before keeping that pitch for the regular columns.
fn folded_tail_centers(width: f32, em: f32, columns: &[(f32, f32)]) -> Option<Vec<f32>> {
    let (&(last, pitch), regular) = columns.split_last()?;
    let &(base, _) = regular.first()?;
    if regular.len() < 2 || pitch >= 1. || last <= base || regular.iter().any(|c| c.0 != base) {
        return None;
    }
    let step = regular.last()?.1;
    if step <= 1. {
        return None;
    }
    let mut centers = vec![width - base * 0.52];
    let mut used = 0.;
    for &(_, incoming) in &regular[1..] {
        used += em * 1.04 * incoming;
        centers.push(width - base * 0.52 - used);
    }
    let tail = base * 1.33;
    if (width - used - em * 1.04 * step - tail).abs() > base * 0.05 {
        return None;
    }
    centers.push(tail * 0.5);
    Some(centers)
}

#[test]
fn folded_tail_keeps_the_regular_pitch_and_its_own_bearing() {
    let mut columns = [(100., 1.), (100., 1.25), (110., 0.9)];
    assert_eq!(
        folded_tail_centers(393., 100., &columns),
        Some(vec![341., 211., 66.5])
    );
    assert!(folded_tail_centers(350., 100., &columns).is_none());
    columns[2].1 = 1.;
    assert!(folded_tail_centers(393., 100., &columns).is_none());
}

#[test]
fn mixed_column_spacing_uses_both_sizes_and_the_incoming_pitch() {
    let cols = [(80., 1.), (120., 1.25), (160., 1.5)];
    assert_eq!(mixed_centers(455., &cols), Some(vec![415., 290., 80.]));
    assert_eq!(mixed_centers(700., &cols), None);
}

// Some mixed-size paragraphs advance by the full preceding em
// times the incoming pitch. Validate the entire span before using
// that metric. A rounded point size and a rounded pitch can each
// account for a pixel of residual per interval.
fn pitched_em_centers(width: f32, columns: &[(f32, f32)]) -> Option<Vec<f32>> {
    let mut edge = width;
    let mut centers = Vec::with_capacity(columns.len());
    for (i, &(size, _)) in columns.iter().enumerate() {
        centers.push(edge - size * 0.5);
        if let Some(&(_, pitch)) = columns.get(i + 1) {
            if !(0.5..=4.).contains(&pitch) {
                return None;
            }
            edge -= (size * pitch).round();
        }
    }
    let delta = (edge - columns.last()?.0).abs();
    (delta <= 2. * (columns.len() - 1) as f32 && centers.last().is_some_and(|x| *x > 0.))
        .then_some(centers)
}

#[test]
fn variable_column_pitch_uses_the_preceding_em_when_the_span_matches() {
    let columns = [(80., 1.), (120., 1.25), (160., 1.5)];
    assert_eq!(
        pitched_em_centers(440., &columns),
        Some(vec![400., 280., 80.])
    );
    assert!(pitched_em_centers(455., &columns).is_none());
    assert!(pitched_em_centers(0., &[]).is_none());
}

// A mixed-size display paragraph reserves the widest em in each
// column. Only use these widths when they account for the saved box.
fn display_column_centers(width: f32, columns: &[(f32, f32)]) -> Option<Vec<f32>> {
    if !columns.windows(2).any(|pair| pair[0].0 != pair[1].0) {
        return None;
    }
    pitched_em_centers(width, columns)
}

// A paragraph break can retain a larger type size than any visible
// glyph in its column. Use that size for the cross axis only, and only
// if the visible sizes alone cannot explain the saved paragraph width.
fn display_paragraph_centers(
    width: f32,
    text: &str,
    sizes: &[(usize, usize, f32)],
    columns: &mut [(f32, f32)],
) -> Option<Vec<f32>> {
    if let Some(centers) = display_column_centers(width, columns) {
        return Some(centers);
    }
    let mut rows = lines(text);
    for (em, _) in columns.iter_mut() {
        let (offset, row) = rows.next()?;
        if row.trim().is_empty() {
            return None;
        }
        let end = offset + row.len();
        if end < text.len()
            && let Some(size) = value_at(sizes, end)
        {
            *em = em.max(size.round());
        }
    }
    if rows.next().is_some() {
        return None;
    }
    display_column_centers(width, columns)
}

#[test]
fn styled_break_sets_column_width_without_an_extra_cell() {
    let columns = [(100., 1.25), (80., 1.25), (60., 1.25)];
    for sep in ["\r\n", "\r", "\n"] {
        let text = format!("春{sep}夏{sep}秋");
        let end = "春夏".len() + sep.len();
        let sizes = [(end, end + sep.len(), 100.)];
        let centers = |width| {
            let mut metrics = columns;
            display_paragraph_centers(width, &text, &sizes, &mut metrics)
        };
        assert_eq!(centers(310.), Some(vec![260., 135., 30.]));
        assert_eq!(centers(285.), Some(vec![235., 120., 30.]));
        assert!(centers(350.).is_none());
    }
}

#[test]
fn display_columns_keep_their_own_centers_when_the_last_column_is_wider() {
    let columns = [(100., 1.2), (80., 1.2), (140., 1.2)];
    assert_eq!(
        display_column_centers(356., &columns),
        Some(vec![306., 196., 70.])
    );
    assert!(display_column_centers(320., &columns).is_none());
    assert!(display_column_centers(220., &[(100., 1.2); 2]).is_none());
}

// The saved span uses the truncated em, but the inter-column pitch
// uses the nearest whole em. Keep the leftmost column anchored.
fn antique_column_pitch(centers: &mut [f32], metrics: &[(f32, f32)], em: f32) {
    let delta = em.round() - em.floor();
    if delta == 0. || metrics.iter().any(|&(size, _)| size != em.floor()) {
        return;
    }
    let mut shift = 0.;
    for (center, &(_, pitch)) in centers.iter_mut().zip(metrics).rev() {
        *center += shift;
        shift += delta * 1.04 * pitch;
    }
}

#[test]
fn antique_pitch_accumulates_from_the_left_without_moving_the_anchor() {
    let mut centers = [300., 180., 60.];
    let metrics = [(100., 1.), (100., 1.25), (100., 1.5)];
    antique_column_pitch(&mut centers, &metrics, 100.25);
    assert_eq!(centers, [300., 180., 60.]);
    antique_column_pitch(&mut centers, &metrics, 100.75);
    assert_eq!(centers, [302.86, 181.56, 60.]);
}

// A larger final run spanning several columns can accumulate a
// rounding residual that looks like one oversized final column.
// Anchor that run to the left bearing and round each column pitch.
fn trailing_columns(width: f32, metrics: &[(f32, f32)]) -> Option<Vec<f32>> {
    let first = metrics.first()?.0;
    let last = metrics.last()?.0;
    if last <= first {
        return None;
    }
    let split = metrics.iter().position(|m| m.0 != first)?;
    if metrics.len() - split < 2 || metrics[split..].iter().any(|m| m.0 != last) {
        return None;
    }
    // Prefer ordinary converted metrics when the whole span fits.
    let nominal = metrics.windows(2).map(|p| p[0].0 * p[1].1).sum::<f32>() + last;
    if width <= nominal * 1.04 + first * 0.06 {
        return None;
    }
    let cell = |size: f32| (size * 1.04).ceil();
    let mut centers = vec![0.; metrics.len()];
    let mut x = width - cell(first) * 0.5;
    for (center, &(_, pitch)) in centers.iter_mut().zip(&metrics[1..=split]) {
        *center = x;
        x -= (cell(first) * pitch).round();
    }
    let mut left = cell(last) * 0.5;
    for i in (split..metrics.len()).rev() {
        centers[i] = left;
        left += (cell(last) * metrics[i].1).round();
    }
    let gap = centers[split - 1] - centers[split];
    let target = (cell(first) + cell(last)) * 0.5 * metrics[split].1;
    if (gap - target).abs() > 0.06 * first {
        return None;
    }
    centers[split - 1] = centers[split] + target;
    Some(centers)
}

#[test]
fn larger_trailing_columns_share_the_rounded_pitch() {
    let mut columns = vec![(100., 1.), (100., 1.25)];
    columns.extend([(108., 1.25); 6]);
    // The saved span includes leading that accumulates over the larger run.
    let pts = trailing_columns(1085., &columns).unwrap();
    assert_eq!(pts[0], 1033.);
    assert_eq!(pts[7], 56.5);
    assert_eq!(pts[2] - pts[3], 141.);
    assert_eq!(pts[1] - pts[2], 135.625);
    assert!(trailing_columns(1074., &columns).is_none());
    assert!(trailing_columns(1300., &columns).is_none());
    assert!(trailing_columns(360., &columns[..3]).is_none());
}

// In converted vertical text each new column's spacing percentage
// controls the gap after the preceding column. Estimate the em box
// from the saved span, including the taller metrics of fallback Latin
// faces. Retain the original placement for unrecognized spans.
pub(super) fn converted_centers(
    width: f32,
    columns: &[(f32, f32)],
    folded: impl Fn(usize) -> bool,
) -> Option<Vec<f32>> {
    let &(first, _) = columns.first()?;
    let mut best = None;
    let mut error = 0.06 * first;
    // A folded number can set the minimum width of the last
    // column anywhere between the two font metrics.
    let prefix: f32 = columns.windows(2).map(|p| p[0].0 * 1.04 * p[1].1).sum();
    // Spread rounding error over the full span when the ordinary
    // metrics already fit, especially for a long row of columns.
    let final_size = columns.last()?.0;
    // When both outside columns contain horizontal groups, a
    // small additional bearing belongs to both ends of the span.
    // Avoid assigning it entirely to the final column.
    if columns.len() >= 3
        && folded(0)
        && folded(columns.len() - 1)
        && (width - prefix - 1.04 * final_size).abs() <= 0.12 * first
    {
        error = 0.12 * first;
    }
    // Equal-size columns accumulate rounding in the saved span. A
    // small residual across several pitches does not imply a wide final cell.
    if columns.len() >= 3
        && columns.iter().all(|p| p.0 == first)
        && (width - prefix - 1.04 * final_size).abs() <= 0.18 * first
    {
        error = 0.18 * first;
    }
    let remaining = if (width - prefix - 1.04 * final_size).abs() <= error {
        1.04
    } else {
        ((width - prefix) / final_size).clamp(1.04, 1.33)
    };
    // A horizontal group may widen an interior column. Only accept
    // this metric when its full pitched span fits the saved width.
    for (normal, last, groups) in [
        (1.04, 1.04, true),
        (1.04, remaining, false),
        (1.33, 1.33, false),
    ] {
        let mut used = 0.;
        let mut centers = Vec::with_capacity(columns.len());
        for (i, &(size, _)) in columns.iter().enumerate() {
            let next = columns.get(i + 1);
            let extent = size
                * if groups && folded(i) {
                    1.33
                } else if next.is_some() {
                    normal
                } else {
                    last
                };
            centers.push(used + extent * 0.5);
            used += extent * next.map_or(1., |&(_, pitch)| pitch);
        }
        let delta = (used - width).abs();
        if delta < error && used > 0. {
            for x in &mut centers {
                *x = width * (1. - *x / used);
            }
            best = Some(centers);
            error = delta;
        }
    }
    // A run of wide cells can survive conversion even without folded
    // groups. The incoming pitch multiplies the preceding cell. The
    // final column keeps its normal bearing at the left edge.
    if best.is_none()
        && columns.len() >= 2
        && columns.iter().enumerate().all(|(i, &(size, pitch))| {
            size == first && !folded(i) && (i == 0 || (pitch > 1. && pitch == columns[1].1))
        })
    {
        let steps = columns.len() - 1;
        let span = width - first * 1.04;
        if (span - first * 1.33 * columns[1].1 * steps as f32).abs() < first * 0.04 {
            let pitch = span / steps as f32;
            let mut centers: Vec<_> = (0..steps)
                .map(|i| width - first * 0.665 - i as f32 * pitch)
                .collect();
            centers.push(first * 0.52);
            return Some(centers);
        }
    }
    if best.is_none()
        && columns.len() == 2
        && folded(1)
        && !folded(0)
        && columns[1].1 <= 1.
        && width >= first * 1.04 + final_size * 1.33
    {
        // A wide final horizontal group with no extra leading can
        // extend the saved span. Anchor both outer bearings.
        return Some(vec![width - first * 0.52, final_size * 0.665]);
    }
    best
}

#[test]
fn saved_span_distinguishes_mixed_and_uniform_column_metrics() {
    let check = |width, sizes: &[(f32, f32)], expected: &[f32]| {
        let centers = converted_centers(width, sizes, |_| false).unwrap();
        assert_eq!(centers.len(), expected.len());
        for (x, y) in centers.iter().zip(expected) {
            assert!((x - y).abs() < 0.5);
        }
    };
    let pair = [(100., 1.), (100., 1.3)];
    assert_eq!(
        converted_centers(270., &[(100., 1.), (100., 0.8)], |i| i == 1),
        Some(vec![218., 66.5])
    );
    assert_eq!(
        converted_centers(295., &[(100., 1.), (100., 1.)], |i| i == 1),
        Some(vec![243., 66.5])
    );
    let four = [(100., 1.), (100., 1.3), (100., 1.3), (100., 1.3)];
    let uniform = converted_centers(524., &four, |_| false).unwrap();
    // Distributed leading keeps the bearings and pitch symmetric.
    assert!((uniform[0] + uniform[3] - 524.).abs() < 0.01);
    assert!((uniform[1] + uniform[2] - 524.).abs() < 0.01);
    let three = [(100., 1.), (100., 1.3), (100., 1.3)];
    let centered = converted_centers(383., &three, |i| i != 1).unwrap();
    assert!((centered[1] - 191.5).abs() < 0.01);
    let wide_first = converted_centers(277., &pair, |i| i == 0).unwrap();
    assert!((wide_first[0] - 210.5).abs() < 0.1);
    assert!((wide_first[1] - 52.).abs() < 0.1);
    check(239., &pair, &[187., 52.]);
    check(277., &pair, &[210.5, 52.]);
    check(450., &three, &[383.5, 210.5, 52.]);
    assert!(converted_centers(450., &three, |i| i == 2).is_none());
    assert!(converted_centers(450., &[(100., 1.), (100., 1.2), (100., 1.4)], |_| false).is_none());
    assert!(converted_centers(286., &pair, |_| false).is_none());
    check(306., &pair, &[239.5, 66.5]);
    check(255., &pair, &[203., 60.]);
    check(243., &pair, &[190.2, 52.8]);
    check(295., &[(100., 1.), (120., 1.3)], &[243., 79.8]);
    check(
        318.,
        &[(100., 1.), (80., 1.3), (80., 1.2)],
        &[266., 141., 42.],
    );
    assert_eq!(converted_centers(410., &pair, |_| false), None);
}

// Folded italic punctuation reserves extra room on the right of
// each column. Text stays on the unslanted em, even with tight leading.
fn folded_italic_centers(width: f32, metrics: &[(f32, f32)]) -> Option<Vec<f32>> {
    let &(em, _) = metrics.first()?;
    let units = 1. + metrics.iter().skip(1).map(|m| m.1).sum::<f32>();
    let cell = width / units;
    if !(1.8 * em..=2. * em).contains(&cell) {
        return None;
    }
    let mut x = em * 0.665;
    let mut out = Vec::new();
    for &(_, pitch) in metrics.iter().rev() {
        out.push(x);
        x += pitch * cell;
    }
    out.reverse();
    Some(out)
}

#[test]
fn tight_italic_groups_keep_the_left_bearing() {
    let metrics = [(100., 1.), (100., 0.9)];
    assert_eq!(
        folded_italic_centers(361., &metrics).unwrap(),
        [237.5, 66.5]
    );
    assert!(folded_italic_centers(250., &metrics).is_none());
}

// The slanted ink can make the saved box much wider than its
// column. A folded group still reserves the wider legacy em.
fn italic_column(width: f32, cross: f32, size: f32, folded: bool) -> f32 {
    if folded {
        cross.max(size * 1.33)
    } else {
        cross
    }
    .min(width)
}

#[test]
fn folded_italic_column_keeps_its_bearing_without_centering_in_overhang() {
    assert_eq!(italic_column(185., 100., 100., true), 133.);
    assert_eq!(italic_column(110., 100., 100., true), 110.);
    assert_eq!(italic_column(185., 105., 100., false), 105.);
}

// Converted vertical text retains a small side bearing on both
// sides of the entire block. Infer pitch from the saved span.
pub(super) fn column_center(width: f32, size: f32, columns: usize, index: usize) -> f32 {
    if columns <= 1 {
        return width / 2.;
    }
    let inset = size * 0.52;
    width - inset - (width - 2. * inset) * index as f32 / (columns - 1) as f32
}

// Heavy Gothic point text keeps the first column half an em from the
// right edge. A small amount of extra space belongs to the last column.
fn right_aligned_column(width: f32, em: f32, last: f32, baseline: f32) -> Option<f32> {
    let slack = width - last - em;
    (last > 0. && (0.0..=em * 0.125).contains(&slack)).then_some(width - em * 0.5 - baseline)
}

#[test]
fn vertical_gothic_side_bearing_preserves_the_saved_pitch() {
    assert_eq!(right_aligned_column(230., 100., 120., 0.), Some(180.));
    assert_eq!(right_aligned_column(230., 100., 120., 120.), Some(60.));
    assert_eq!(right_aligned_column(200., 100., 120., 0.), None);
    assert_eq!(right_aligned_column(270., 100., 120., 0.), None);
}

// In an imported paragraph the installed default can belong only to
// the leading blank column. The visible runs then supply the vertical
// metrics, even when the default has a PostScript name.
fn leading_column_family<'a>(
    len: usize,
    runs: &[(usize, usize, &'a str)],
    prefix: usize,
) -> Option<&'a str> {
    if prefix == 0 || runs.first()?.0 != prefix {
        return None;
    }
    let mut next = prefix;
    let family = runs.first()?.2;
    let antique = |name: &str| matches!(name, "ComicStudio-GA" | "ComicStudio-PGA");
    for &(start, end, name) in runs {
        if start != next
            || end <= start
            || !(antique(family) && antique(name) || family == "ＤＦＧ極太明朝体" && name == family)
        {
            return None;
        }
        next = end;
    }
    (next == len).then_some(family)
}

#[test]
fn blank_column_requires_a_complete_visible_override() {
    assert_eq!(left_anchored_columns(&[(150., 1.3)], 1.04), vec![78.]);
    assert_eq!(left_anchored_columns(&[(125., 1.2)], 1.04), vec![65.]);
    let ga = "ComicStudio-GA";
    let pga = "ComicStudio-PGA";
    let m = "ＤＦＧ極太明朝体";
    assert_eq!(
        leading_column_family(8, &[(2, 5, ga), (5, 8, pga)], 2),
        Some(ga)
    );
    assert_eq!(leading_column_family(8, &[(2, 8, m)], 2), Some(m));
    assert_eq!(leading_column_family(8, &[(2, 5, ga), (5, 8, m)], 2), None);
    assert_eq!(leading_column_family(8, &[(2, 5, ga), (6, 8, ga)], 2), None);
    assert_eq!(leading_column_family(8, &[(2, 7, ga)], 2), None);
    assert_eq!(leading_column_family(8, &[(0, 8, ga)], 0), None);
}

// A converted object may retain the application's default family
// even though every styled range explicitly names another face.
fn uniform_legacy_family<'a>(
    len: usize,
    runs: &[(usize, usize, &'a str)],
    leading_breaks: usize,
) -> Option<&'a str> {
    let &(start, _, family) = runs.first()?;
    if start > leading_breaks {
        return None;
    }
    let mut next = start;
    for &(start, end, name) in runs {
        if start != next || end <= start || name != family {
            return None;
        }
        next = end;
    }
    (next == len && uses_legacy_gothic_fallback(family)).then_some(family)
}

// Imported titles may switch between proportional punctuation and
// fixed Japanese Gothic. The object's default face is unused when
// the two families together cover the entire string.
fn mixed_gothic(len: usize, runs: &[(usize, usize, &str)]) -> bool {
    let mut end = 0;
    let mut fixed = false;
    let mut proportional = false;
    for &(i, j, family) in runs {
        if i != end || j <= i {
            return false;
        }
        match family {
            "HGS重ね角ｺﾞｼｯｸH" => fixed = true,
            "HGP創英角ｺﾞｼｯｸUB" => proportional = true,
            _ => return false,
        }
        end = j;
    }
    end == len && fixed && proportional
}

#[test]
fn mixed_gothic_requires_complete_coverage_by_both_faces() {
    let a = "HGS重ね角ｺﾞｼｯｸH";
    let b = "HGP創英角ｺﾞｼｯｸUB";
    assert!(mixed_gothic(8, &[(0, 2, a), (2, 5, b), (5, 8, a)]));
    assert!(!mixed_gothic(8, &[(0, 2, a), (3, 8, b)]));
    assert!(!mixed_gothic(8, &[(0, 2, a), (2, 7, b)]));
    assert!(!mixed_gothic(8, &[(0, 2, a), (2, 8, a)]));
    assert!(!mixed_gothic(8, &[(0, 2, a), (2, 8, "Arial")]));
}

#[test]
fn only_contiguous_full_range_overrides_select_legacy_metrics() {
    let face = "ComicStudio-GA";
    assert_eq!(uniform_legacy_family(8, &[(2, 8, face)], 2), Some(face));
    assert_eq!(uniform_legacy_family(8, &[(2, 8, face)], 0), None);
    assert_eq!(
        uniform_legacy_family(6, &[(0, 3, face), (3, 6, face)], 0),
        Some(face)
    );
    assert_eq!(uniform_legacy_family(6, &[(0, 3, face)], 0), None);
    assert_eq!(
        uniform_legacy_family(6, &[(0, 3, face), (4, 6, face)], 0),
        None
    );
    assert_eq!(
        uniform_legacy_family(6, &[(0, 3, face), (3, 6, "ComicStudio-PGA")], 0),
        None
    );
}

// Meiryo can be the unused default of an imported handwritten caption.
// Its full-width cells differ from the proportional seal captions which
// specify the seal family on the object itself.
fn imported_seal_override(default: &str, auxiliary: Option<&str>, family: Option<&str>) -> bool {
    default == "メイリオ" && auxiliary.is_none() && family == Some("CRＣ＆Ｇ半古印")
}

#[test]
fn imported_seal_requires_one_family_over_the_entire_caption() {
    let face = "CRＣ＆Ｇ半古印";
    let family = uniform_legacy_family(6, &[(0, 3, face), (3, 6, face)], 0);
    assert!(imported_seal_override("メイリオ", None, family));
    assert!(!imported_seal_override(face, None, family));
    assert!(!imported_seal_override("メイリオ", Some("Arial"), family));
    assert!(!imported_seal_override(
        "メイリオ",
        None,
        uniform_legacy_family(6, &[(0, 3, face)], 0)
    ));
}

// Some imported Mincho columns retain the original serif raster, while
// CSP recomposes their uniformly spaced editable text in Gothic.
pub(super) fn antique_mincho_columns(
    family: &str,
    auxiliary: Option<&str>,
    spacing: &[(usize, usize, f32)],
) -> bool {
    matches!(family, "ＤＦＧ極太明朝体" | "HG明朝B") && uniform_antique_columns(auxiliary, spacing)
}

pub(super) fn uniform_antique_columns(
    auxiliary: Option<&str>,
    spacing: &[(usize, usize, f32)],
) -> bool {
    auxiliary == Some("I-OTFアンチックStd B")
        && spacing.first().is_some_and(|&(start, _, gap)| {
            start == 0 && gap > 0. && spacing.iter().all(|&(_, _, v)| (v - gap).abs() < 0.01)
        })
}

#[test]
fn imported_mincho_bearing_needs_consistent_extra_leading() {
    let aux = Some("I-OTFアンチックStd B");
    let spacing = [(0, 3, 20.), (3, 9, 20.)];
    assert!(antique_mincho_columns("HG明朝B", aux, &spacing));
    assert!(!antique_mincho_columns("HG明朝B", None, &spacing));
    assert!(!antique_mincho_columns("ComicStudio-GA", aux, &spacing));
    assert!(!antique_mincho_columns(
        "ＤＦＧ極太明朝体",
        aux,
        &[(0, 3, 0.), (3, 9, 20.)]
    ));
}

// An auxiliary Antique face selects compact Gothic kana in these
// converted runs. The parent family still controls column pitch.
fn compact_imported_kana(
    vertical: bool,
    default: &str,
    auxiliary: Option<&str>,
    family: Option<&str>,
) -> bool {
    vertical
        && default == "メイリオ"
        && auxiliary == Some("I-OTFアンチックStd B")
        && matches!(
            family,
            Some("ComicStudio-GA" | "ＤＦＧ極太明朝体" | "HG明朝B" | "CRＣ＆Ｇ半古印")
        )
}

#[test]
fn auxiliary_antique_shortens_vertical_seal_kana_only() {
    let family = Some("CRＣ＆Ｇ半古印");
    let aux = Some("I-OTFアンチックStd B");
    assert!(compact_imported_kana(true, "メイリオ", aux, family));
    assert!(!compact_imported_kana(false, "メイリオ", aux, family));
    assert!(!compact_imported_kana(true, "メイリオ", None, family));
    assert!(!compact_imported_kana(true, "Arial", aux, family));
}

#[test]
fn auxiliary_antique_changes_mincho_kana_advances() {
    let family = "ＤＦＧ極太明朝体";
    let aux = Some("I-OTFアンチックStd B");
    let compact = compact_imported_kana(true, "メイリオ", aux, Some(family));
    assert!(compact);
    let cell = |ch| vertical_cell_spacing("", ch, 100., !compact, family, false);
    assert_eq!(cell('っ'), (17., 28.));
    assert_eq!(cell('ァ'), (15., 25.));
    assert_eq!(cell('ョ'), (15., 25.));
    assert!(!compact_imported_kana(true, "メイリオ", None, Some(family)));
    assert!(!compact_imported_kana(false, "メイリオ", aux, Some(family)));
    assert!(!compact_imported_kana(
        true,
        "メイリオ",
        aux,
        Some("HGP明朝B")
    ));
}

#[test]
fn auxiliary_antique_shortens_the_hg_mincho_small_tsu_cell() {
    let spacing = |aux| {
        let family = "HG明朝B";
        let compact = compact_imported_kana(true, "メイリオ", aux, Some(family));
        vertical_cell_spacing("き", 'っ', 100., !compact, family, false)
    };
    assert_eq!(spacing(None), (0., 0.));
    assert_eq!(spacing(Some("I-OTFアンチックStd B")), (17., 28.));
}

// Legacy vertical Mincho can carry its paragraph pitch in a leading
// 100% range followed by the expanded line spacing. Keep that spacing
// even when the regular face resolves to an installed system font.
fn legacy_mincho_paragraph(layout: &TextGlyphLayout<'_>) -> bool {
    layout.vertical
        && layout.font == "ＭＳ 明朝"
        && layout.postscript.is_none()
        && layout.ruby_pitch.is_none()
        && layout.size_runs.is_empty()
        && layout.text.contains(['\n', '\r'])
        && expanded_after_opening(layout.line_spacing_runs)
}

#[test]
fn regular_mincho_respects_expanded_vertical_paragraphs() {
    let mut layout = vertical_spacing_layout();
    assert!(!legacy_mincho_paragraph(&layout));
    layout.font = "ＭＳ 明朝";
    assert!(legacy_mincho_paragraph(&layout));
    layout.vertical = false;
    assert!(!legacy_mincho_paragraph(&layout));
    layout.vertical = true;
    layout.line_spacing_runs = &[(0, 13, 0.)];
    assert!(!legacy_mincho_paragraph(&layout));
}

// A single style record can carry the bold bit independently of
// the object flags. MS Mincho has no separate bold face.
fn legacy_mincho_bold(family: &str, vertical: bool, style: u32) -> bool {
    vertical && family == "ＭＳ 明朝" && style & 1 != 0
}

// Changing just the dots to Antique splits the weight record. Require
// contiguous, fully bold coverage before applying the same cell layout.
fn bold_antique_dots(
    text: &str,
    faces: &[(usize, usize, &str)],
    styles: &[(usize, usize, u32)],
) -> bool {
    !faces.is_empty()
        && faces.iter().all(|&(start, end, name)| {
            name == "ComicStudio-GA" && text.get(start..end) == Some("…")
        })
        && styles.iter().try_fold(0, |next, &(start, end, flags)| {
            (start == next && end > start && flags & 1 != 0).then_some(end)
        }) == Some(text.len())
}

#[test]
fn antique_dots_require_full_bold_coverage() {
    let faces = [(3, 6, "ComicStudio-GA")];
    let full = [(0, 3, 1), (3, 6, 1)];
    assert!(bold_antique_dots("字…", &faces, &full));
    assert!(!bold_antique_dots("字音", &faces, &full));
    assert!(!bold_antique_dots("字…", &faces, &full[1..]));
    assert!(!bold_antique_dots("字…", &faces, &[(0, 3, 1), (3, 6, 0)]));
}

#[test]
fn mincho_run_weight_is_independent_of_italic() {
    assert!(legacy_mincho_bold("ＭＳ 明朝", true, 1));
    assert!(legacy_mincho_bold("ＭＳ 明朝", true, 3));
    assert!(!legacy_mincho_bold("ＭＳ 明朝", true, 2));
    assert!(!legacy_mincho_bold("ＭＳ 明朝", false, 1));
    assert!(!legacy_mincho_bold("ＭＳ ゴシック", true, 1));
}

fn extra_bold_gothic(vertical: bool, postscript: Option<&str>) -> bool {
    vertical && postscript == Some("RodinPro-EB")
}

#[test]
fn vertical_extra_bold_substitution_preserves_other_weights_and_rows() {
    assert!(extra_bold_gothic(true, Some("RodinPro-EB")));
    assert!(!extra_bold_gothic(false, Some("RodinPro-EB")));
    assert!(!extra_bold_gothic(true, Some("RodinPro-M")));
    assert!(!extra_bold_gothic(true, None));
}

// Yu Mincho Bold is too light for extra-bold vertical display text.
// Use the black weight of the variable serif substitute for this style.
fn display_mincho_fallback(vertical: bool, postscript: Option<&str>) -> Option<&'static str> {
    (vertical && postscript == Some("MatissePro-EB")).then_some("Noto Serif JP")
}

#[test]
fn display_mincho_weight_is_specific_to_extra_bold_columns() {
    let eb = Some("MatissePro-EB");
    assert_eq!(display_mincho_fallback(true, eb), Some("Noto Serif JP"));
    assert_eq!(display_mincho_fallback(false, eb), None);
    assert_eq!(display_mincho_fallback(true, Some("MatissePro-DB")), None);
    assert_eq!(display_mincho_fallback(true, None), None);
}

// Imported vertical text may specify a Mincho face on the whole run
// while retaining Meiryo as the object default. An auxiliary face
// selects a different substitution, so leave those objects alone.
fn imported_mincho_fallback(
    vertical: bool,
    default: &str,
    auxiliary: Option<&str>,
    family: Option<&str>,
    spacing: &[(usize, usize, f32)],
) -> Option<&'static str> {
    if !vertical || default != "メイリオ" {
        return None;
    }
    // With an auxiliary Antique face, uniform expanded columns retain
    // Gothic. A one-em opening paragraph followed by expanded columns
    // is a hint that the imported Mincho override is still active.
    if let Some(aux) = auxiliary {
        return (aux == "I-OTFアンチックStd B"
            && family == Some("HG明朝B")
            && expanded_after_opening(spacing))
        .then_some("Yu Mincho");
    }
    match family? {
        "ＤＦＧ極太明朝体" => Some("Noto Serif JP"),
        "HG明朝B" => Some("Yu Mincho"),
        _ => None,
    }
}

#[test]
fn vertical_mincho_fallback_requires_an_unambiguous_override() {
    let pick = |v, d, a, f| imported_mincho_fallback(v, d, a, f, &[]);
    let bold = Some("ＤＦＧ極太明朝体");
    assert_eq!(pick(true, "メイリオ", None, bold), Some("Noto Serif JP"));
    assert_eq!(
        pick(true, "メイリオ", None, Some("HG明朝B")),
        Some("Yu Mincho")
    );
    assert_eq!(pick(true, "メイリオ", Some("別書体"), bold), None);
    assert_eq!(pick(false, "メイリオ", None, bold), None);
    assert_eq!(pick(true, "別書体", None, bold), None);
    assert_eq!(pick(true, "メイリオ", None, None), None);
    assert_eq!(pick(true, "メイリオ", None, Some("ComicStudio-GA")), None);
}

#[test]
fn auxiliary_mincho_distinguishes_the_opening_paragraph() {
    let pick = |spacing: &[_]| {
        imported_mincho_fallback(
            true,
            "メイリオ",
            Some("I-OTFアンチックStd B"),
            Some("HG明朝B"),
            spacing,
        )
    };
    assert_eq!(pick(&[(0, 4, 0.), (4, 12, 3.)]), Some("Yu Mincho"));
    assert_eq!(pick(&[(0, 12, 3.)]), None);
    assert_eq!(pick(&[(0, 4, 3.), (4, 12, 0.)]), None);
}

// Imported Shin Go headings retain a tall line box even when the
// auxiliary Antique setting selects proportional Latin and Gothic
// substitution. In that case the saved width is not the ink width.
pub(super) fn shin_go_baseline(size: f32, height: f32, auxiliary: Option<&str>) -> Option<f32> {
    if (height - size * 1.375).abs() > 1. {
        return None;
    }
    match auxiliary {
        Some("I-OTFアンチックStd B") => Some((size.floor() * 0.9).floor()),
        None => Some((size * 1.16).round()),
        _ => None,
    }
}

#[test]
fn imported_heading_baseline_depends_on_the_auxiliary_face() {
    assert_eq!(shin_go_baseline(120., 165., None), Some(139.));
    assert_eq!(
        shin_go_baseline(120., 165., Some("I-OTFアンチックStd B")),
        Some(108.)
    );
    assert_eq!(shin_go_baseline(120., 165., Some("別書体")), None);
    assert_eq!(shin_go_baseline(120., 120., None), None);
}

// Some imported single-column Gothic labels preserve truncated em
// advances; re-typeset labels use the rounded em. Only distinguish the
// two when the saved span rules out the other interpretation.
fn gothic_label_pitch(text: &str, size: f32, height: f32) -> Option<(f32, bool)> {
    if size.floor() == size.round()
        || size < 1.
        || !text.chars().all(|c| ('一'..='鿿').contains(&c))
    {
        return None;
    }
    let count = text.chars().count() as f32;
    if count < 2. {
        return None;
    }
    [size.floor(), size.round()]
        .into_iter()
        .find(|pitch| height == pitch * count)
        .map(|pitch| (pitch, pitch == size.floor()))
}

#[test]
fn label_pitch_requires_an_unambiguous_full_column() {
    assert_eq!(gothic_label_pitch("天地", 85.7, 170.), Some((85., true)));
    assert_eq!(gothic_label_pitch("天地", 85.7, 172.), Some((86., false)));
    assert_eq!(gothic_label_pitch("天地", 85.7, 171.), None);
    assert_eq!(gothic_label_pitch("天地", 85.2, 170.), None);
    assert_eq!(gothic_label_pitch("天\n地", 85.7, 170.), None);
    assert_eq!(gothic_label_pitch("天。", 85.7, 170.), None);
}

// Mixed Latin headings can assign the trailing box rule to a separate
// missing face. Keep it in the Latin run only when the saved dimensions
// confirm the metrics, including the bearing space after the rule.
fn latin_rule_baseline(db: &Database, layout: &TextGlyphLayout<'_>, bounds: Rect) -> Option<f32> {
    let label = layout.text.strip_suffix('│')?;
    if !label.is_ascii()
        || !label.bytes().any(|b| b.is_ascii_alphabetic())
        || label.bytes().any(|b| b.is_ascii_control())
        || layout.postscript.is_some()
        || layout.auxiliary_font.is_some()
        || layout.style_flags != 0
        || layout.style_runs.iter().any(|r| r.2 != 0)
        || layout.font_runs.iter().any(|r| {
            RequestedFace::resolve(db, r.2, None, false)
                .primary
                .is_some()
        })
    {
        return None;
    }
    db.with_face_data(family_id(db, "Arial")?, |data, index| {
        let face = Face::from_slice(data, index)?;
        let scale = layout.font_size.floor() / face.units_per_em() as f32;
        let widths = layout.text.chars().map(|ch| {
            let advance = face.glyph_hor_advance(face.glyph_index(ch)?)?;
            Some(f32::from(advance) * scale)
        });
        match_latin_metrics(
            bounds,
            widths,
            f32::from(face.ascender()) * scale,
            -f32::from(face.descender()) * scale,
        )
    })?
}

fn match_latin_metrics(
    bounds: Rect,
    mut widths: impl Iterator<Item = Option<f32>>,
    ascent: f32,
    descent: f32,
) -> Option<f32> {
    let advance = widths.try_fold(0., |x, w| Some(x + w?.round()))?;
    ((advance - bounds.width()).abs() <= 1. && (ascent + descent - bounds.height()).abs() <= 1.)
        .then(|| ascent.floor())
}

#[test]
fn latin_rule_requires_complete_rounded_advances_and_matching_height() {
    let check = |w, h, last| {
        match_latin_metrics(
            Rect::from_xywh(0., 0., w, h).unwrap(),
            [Some(18.45), Some(18.45), Some(18.45), Some(18.45), last].into_iter(),
            24.6,
            5.4,
        )
    };
    assert_eq!(check(87., 30., Some(15.4)), Some(24.));
    assert_eq!(check(89., 30., Some(15.4)), None);
    assert_eq!(check(87., 34., Some(15.4)), None);
    assert_eq!(check(72., 30., None), None);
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
    let Some(visible) = bounds.transform(layout.transform) else {
        return TextDraw::default();
    };
    let visible_left = visible.left().floor().max(0.0).min(canvas.width() as f32) as i32;
    let visible_top = visible.top().floor().max(0.0).min(canvas.height() as f32) as i32;
    let visible_right = visible.right().ceil().max(0.0).min(canvas.width() as f32) as i32;
    let visible_bottom = visible.bottom().ceil().max(0.0).min(canvas.height() as f32) as i32;
    if visible_right <= visible_left || visible_bottom <= visible_top {
        return TextDraw {
            drawn: true,
            ..TextDraw::default()
        };
    }

    // Express the global rotation in the cropped surface's coordinates.
    let local = layout
        .transform
        .pre_translate(visible_left as f32, visible_top as f32)
        .post_translate(-(visible_left as f32), -(visible_top as f32));
    let prefix = layout.text.len() - layout.text.trim_start_matches(['\r', '\n']).len();
    let explicit_family = uniform_legacy_family(layout.text.len(), layout.font_runs, prefix)
        .filter(|_| layout.postscript.is_none());
    let mixed = layout.postscript.is_none()
        && mixed_gothic(layout.text.len(), layout.font_runs)
        && ["HGS重ね角ｺﾞｼｯｸH", "HGP創英角ｺﾞｼｯｸUB"].iter().all(|name| {
            RequestedFace::resolve(db, name, None, false)
                .primary
                .is_none()
        });
    let explicit_family = explicit_family.or(mixed.then_some("HGS重ね角ｺﾞｼｯｸH"));
    // A horizontal Mincho override can share the Meiryo object
    // default with vertical lettering. Check its saved row metrics.
    let mincho_positions = if !layout.vertical
        && layout.auxiliary_font.is_none()
        && explicit_family == Some("ＤＦＧ極太明朝体")
        && layout.font == "メイリオ"
    {
        proportional_mincho_rows(
            layout.text,
            layout.font_size,
            bounds.height(),
            layout.line_spacing_runs,
        )
    } else {
        None
    };
    let mincho_row = !layout.vertical
        && layout.font == "メイリオ"
        && explicit_family == Some("ＤＦＧ極太明朝体")
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && (mincho_positions.is_some()
            || (!layout.text.contains(['\n', '\r'])
                && (bounds.height() - layout.font_size.floor()).abs() <= 1.))
        && RequestedFace::resolve(db, "ＤＦＧ極太明朝体", None, false)
            .primary
            .is_none();
    let mincho = imported_mincho_fallback(
        layout.vertical || mincho_row,
        layout.font,
        layout.auxiliary_font,
        explicit_family,
        layout.line_spacing_runs,
    );
    let compact_kana = compact_imported_kana(
        layout.vertical,
        layout.font,
        layout.auxiliary_font,
        explicit_family,
    );
    let compact_antique = compact_kana && explicit_family == Some("ComicStudio-GA");
    let imported_antique =
        layout.vertical && layout.font == "メイリオ" && explicit_family == Some("ComicStudio-GA");
    // Imported horizontal captions can retain Meiryo as the object
    // default although the complete line names proportional Gothic.
    let gothic_row = !layout.vertical
        && layout.font == "メイリオ"
        && explicit_family == Some("HGP重ね角ｺﾞｼｯｸH")
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && !layout.text.contains(['\r', '\n'])
        && (bounds.height() - layout.font_size).abs() <= 1.
        && RequestedFace::resolve(db, "HGP重ね角ｺﾞｼｯｸH", None, false)
            .primary
            .is_none();
    let heavy = explicit_family == Some("HGS重ね角ｺﾞｼｯｸH");
    // A uniform Antique override on a Meiryo paragraph retains full
    // Japanese cells. Resolve it on the object so kana can use Mincho.
    let antique_caption = if !layout.vertical
        && layout.font == "メイリオ"
        && explicit_family == Some("ComicStudio-GA")
        && layout.text.contains(['\n', '\r'])
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && RequestedFace::resolve(db, "ComicStudio-GA", Some("ComicStudio-GA"), false)
            .primary
            .is_none()
    {
        antique_caption_centers(
            layout.text,
            layout.font_size,
            bounds.height(),
            layout.line_spacing_runs,
        )
    } else {
        None
    };
    let gothic_caption = layout.font == "HGS重ね角ｺﾞｼｯｸH" && layout.font_runs.is_empty();
    // A Meiryo object with an explicit family override has different
    // kana bearings from older objects authored directly in that family.
    let object_font = layout.font;
    let fitted_kana = heavy && layout.font == "メイリオ";
    if (layout.vertical || heavy || gothic_row || mincho_row || antique_caption.is_some())
        && let Some(family) = explicit_family
    {
        layout.font = family;
        layout.font_runs = &[];
    }
    let styled_after_blank = if layout.vertical
        && layout.postscript == Some("MS-PGothic")
        && let Some(family) = leading_column_family(layout.text.len(), layout.font_runs, prefix)
        && layout
            .font_runs
            .iter()
            .map(|r| r.2)
            .collect::<HashSet<_>>()
            .iter()
            .all(|name| {
                RequestedFace::resolve(db, name, None, false)
                    .primary
                    .is_none()
            }) {
        layout.font = family;
        layout.postscript = None;
        true
    } else {
        false
    };
    let seal_override = imported_seal_override(object_font, layout.auxiliary_font, explicit_family)
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && RequestedFace::resolve(db, "CRＣ＆Ｇ半古印", None, false)
            .primary
            .is_none();
    let seal_row = seal_override && !layout.vertical;
    if seal_row {
        layout.font = "CRＣ＆Ｇ半古印";
        layout.font_runs = &[];
    }
    let mut fonts = FontLookup::new(
        db,
        layout.font,
        layout.postscript,
        layout.style_flags & 1 != 0 || layout.style_runs.iter().any(|r| r.2 & 1 != 0),
    );
    fonts.full_kana =
        !compact_kana && explicit_family.is_some() && fonts.default_face.primary.is_none();
    fonts.imported_antique = imported_antique;
    // Imported CR headings use full cells, even for small kana.
    // Do not enable the proportional FGP line fitting or pitch.
    fonts.fixed_seal = seal_override && layout.vertical;
    let heavy = heavy && (!mixed || layout.vertical) && fonts.default_face.primary.is_none();
    let rodin = extra_bold_gothic(layout.vertical, layout.postscript)
        && fonts.default_face.primary.is_none();
    if (heavy || rodin)
        && let Some(id) = family_id(db, "Noto Sans JP")
    {
        fonts.default_face.substitute = Some([Some(id); 2]);
        fonts.heavy = Some(id);
        fonts.fitted_kana = fitted_kana;
    }
    if let Some(name) =
        mincho.or_else(|| display_mincho_fallback(layout.vertical, layout.postscript))
        && fonts.default_face.primary.is_none()
        && let Some(id) = db.query(&Query {
            families: &[Family::Name(name)],
            weight: fontdb::Weight::BOLD,
            ..Query::default()
        })
    {
        fonts.default_face.substitute = Some([Some(id); 2]);
        if name == "Yu Mincho" && layout.auxiliary_font.is_some() {
            fonts.antique_mincho = Some(id);
        }
        if name == "Noto Serif JP" {
            fonts.heavy = Some(id);
        }
    }
    if layout.vertical
        && layout.font == "FC平成極太角ゴシック体"
        && fonts.default_face.primary.is_none()
        && layout.font_runs.is_empty()
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && layout.ruby_pitch.is_none()
        && let Some((pitch, truncated)) =
            gothic_label_pitch(layout.text, layout.font_size, bounds.height())
        && let Some(id) = family_id(
            db,
            if truncated {
                "Noto Sans JP"
            } else {
                "MS Gothic"
            },
        )
    {
        layout.font_size = pitch;
        fonts.default_face.substitute = Some([Some(id); 2]);
        if truncated {
            fonts.heavy = Some(id);
        }
    }
    // Imported Antique type combines Gothic kanji with Mincho kana.
    if explicit_family == Some("ComicStudio-GA")
        && !compact_antique
        && fonts.default_face.primary.is_none()
        && let Some(id) = db.query(&Query {
            families: &[Family::Name("Yu Mincho")],
            weight: fontdb::Weight::BOLD,
            ..Query::default()
        })
        && let Some(pair) = &mut fonts.default_face.substitute
    {
        pair[1] = Some(id);
    }
    // A full-width dialogue line can have an integral cell pitch even
    // when point size * dpi / 72 is fractional. Confirm against tag 42.
    let extent = if layout.vertical {
        bounds.height()
    } else {
        bounds.width()
    };
    let source_em = layout.font_size;
    if layout.ruby_pitch.is_none()
        && (layout.balloon || layout.vertical)
        && layout.size_runs.is_empty()
    {
        layout.font_size = if layout.vertical
            && (mystery_face(layout.font, layout.postscript)
                || layout.postscript == Some("PopFuryStd-B"))
            && fonts.default_face.primary.is_none()
            && let Some(em) = visible_column_size(
                layout.text,
                layout.font_size,
                bounds.width(),
                extent,
                layout.line_spacing_runs,
            ) {
            em
        } else {
            dialogue_size(layout.font_size, extent, layout.text)
        };
        if layout.style_flags & 1 != 0 || layout.text.chars().any(|c| c.is_ascii_alphanumeric()) {
            layout.font_size = layout.font_size.round().max(1.0);
        }
    }
    // The imported all-caps display face uses integral em sizes and
    // unkerned Latin advances. Leave installed faces and mixed runs alone.
    fonts.latin_display = fonts.default_face.primary.is_none()
        && !layout.vertical
        && layout.font.eq_ignore_ascii_case("popstarregular")
        && layout.font_runs.is_empty()
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && layout
            .text
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch == '　');
    if (layout.legacy_heading() || fonts.latin_display) && fonts.default_face.primary.is_none() {
        layout.font_size = layout.font_size.floor().max(1.);
    }
    let uniform_style = if layout.font_runs.is_empty() {
        layout.folded_style
    } else if bold_antique_dots(layout.text, layout.font_runs, layout.style_runs) {
        layout.style_runs[0].2
    } else {
        0
    };
    let mincho_bold = legacy_mincho_bold(layout.font, layout.vertical, uniform_style)
        && layout.postscript.is_none()
        && layout.ruby_pitch.is_none()
        && layout.size_runs.is_empty()
        && layout.style_flags & 1 == 0
        && fonts.default_face.primary.is_some();
    let converted = mincho_bold
        || legacy_mincho_paragraph(&layout)
        || (layout.converted_vertical() && fonts.default_face.primary.is_none());
    if converted {
        layout.font_size = layout.font_size.floor().max(1.);
        if (explicit_family.is_none()
            || explicit_family == Some("ＤＦＧ極太明朝体")
            || (layout.font == "ComicStudio-GT" && explicit_family == Some(layout.font)))
            && layout.size_runs.is_empty()
        {
            fonts.upright_pitch = converted_pitch(
                layout.font,
                layout.text,
                source_em,
                layout.font_size,
                extent,
            );
        }
    }
    let mincho_centers = if converted
        && layout.font == "HG明朝B"
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && layout.ruby_pitch.is_none()
        && layout.font_runs.iter().all(|run| run.2 == layout.font)
    {
        mincho_digit_columns(
            layout.text,
            bounds.width(),
            extent,
            source_em,
            layout.line_spacing_runs,
        )
        .or_else(|| {
            mincho_capital_centers(
                layout.text,
                bounds.width(),
                extent,
                source_em,
                layout.line_spacing_runs,
            )
        })
        .map(|(positions, gap)| {
            layout.font_size = source_em.floor();
            fonts.folded_gap = Some(gap);
            positions
        })
    } else {
        None
    };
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
    let shin_go = if !layout.vertical
        && layout.font == "A-OTF 新ゴ Pro H"
        && fonts.default_face.primary.is_none()
        && layout.font_runs.is_empty()
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && !layout.text.contains(['\r', '\n'])
    {
        shin_go_baseline(layout.font_size, bounds.height(), layout.auxiliary_font)
    } else {
        None
    };
    if shin_go.is_some() && layout.auxiliary_font.is_some() {
        layout.font_size = layout.font_size.floor().max(1.);
    }
    let heavy_heading =
        shin_go.is_some() && layout.auxiliary_font.is_none() && layout.text.is_ascii();
    if heavy_heading && let Some(id) = family_id(db, "Noto Sans JP") {
        fonts.default_face.substitute = Some([Some(id); 2]);
        fonts.heavy = Some(id);
    }
    let simple_row = !seal_row
        && !layout.vertical
        && fonts.default_face.primary.is_none()
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty();
    let proportional_rows = if simple_row && let Some(y) = latin_rule_baseline(db, &layout, bounds)
    {
        layout.font_size = layout.font_size.floor();
        fonts.latin_rule = true;
        Some(vec![y])
    } else if simple_row && family_id(db, "MS PGothic").is_some() {
        match layout.font {
            "A-OTF 新ゴ Pro H" if layout.auxiliary_font.is_some() => shin_go.map(|y| {
                let baseline = if layout.text.chars().all(|c| !c.is_ascii()) {
                    (layout.font_size * 0.86).round()
                } else {
                    y
                };
                vec![baseline]
            }),
            "HG明朝B"
                if layout.postscript.is_none()
                    && layout.font_runs.iter().all(|r| r.2 == layout.font) =>
            {
                hg_caption_baselines(
                    layout.text,
                    layout.font_size,
                    bounds.height(),
                    layout.line_spacing_runs,
                )
            }
            "HG創英角ｺﾞｼｯｸUB"
                if layout.postscript.is_none()
                    && layout.font_runs.iter().all(|r| r.2 == layout.font) =>
            {
                gothic_caption_baselines(
                    layout.text,
                    layout.font_size,
                    bounds.height(),
                    layout.line_spacing_runs,
                )
            }
            "HGS重ね角ｺﾞｼｯｸH" if gothic_caption => gothic_caption_baselines(
                layout.text,
                layout.font_size,
                bounds.height(),
                layout.line_spacing_runs,
            ),
            "ComicStudio-GA"
                if layout.postscript.is_none()
                    && layout.font_runs.iter().all(|r| r.2 == layout.font)
                    && let Some(y) =
                        antique_single_baseline(layout.text, layout.font_size, bounds.height()) =>
            {
                Some(vec![y])
            }
            "ComicStudio-GA"
                if layout.text.contains(['\n', '\r'])
                    && layout.font_runs.iter().all(|&(_, _, family)| {
                        matches!(family, "ComicStudio-GA" | "ComicStudio-TN")
                    }) =>
            {
                antique_rows(
                    layout.text,
                    layout.font_size,
                    bounds.height(),
                    layout.line_spacing_runs,
                    true,
                )
                .filter(|ys| ys.len() > 1)
            }
            "CRＣ＆Ｇ半古印"
                if layout
                    .font_runs
                    .iter()
                    .all(|&(_, _, family)| family == layout.font) =>
            {
                seal_baselines(
                    layout.text,
                    layout.font_size,
                    bounds.height(),
                    layout.line_spacing_runs,
                )
            }
            "ＤＦＧ極太明朝体" if mincho_row => layout.auxiliary_font.map(|_| {
                let baseline = if layout.text.contains('…') {
                    0.897
                } else {
                    0.859375
                };
                vec![(layout.font_size.floor() * baseline).round()]
            }),
            "ＤＦＧ極太明朝体"
                if layout
                    .font_runs
                    .iter()
                    .all(|&(_, _, family)| family == layout.font) =>
            {
                mincho_baselines(
                    layout.text,
                    layout.font_size,
                    bounds.height(),
                    layout.line_spacing_runs,
                )
            }
            _ => None,
        }
    } else {
        None
    };
    fonts.proportional_rows = proportional_rows.is_some();
    if (seal_override
        || layout.vertical
            && layout.font == "FGPＣ＆Ｇ半古印 Regular"
            && fonts.default_face.primary.is_none()
            && layout.ruby_pitch.is_none()
            && layout.tracking_runs.is_empty()
            && layout.font_runs.iter().all(|r| {
                r.2 == layout.font
                    || (layout.postscript == Some("FGPCandGHankoin-M")
                        && r.2 == "FGPCandGHankoin-M")
            })
            && (if !layout.size_runs.is_empty() {
                sized_seal_columns(
                    layout.text,
                    layout.font_size,
                    bounds.width(),
                    layout.line_spacing_runs,
                    layout.size_runs,
                )
            } else {
                seal_columns(
                    layout.text,
                    layout.font_size.round(),
                    bounds.width(),
                    layout.line_spacing_runs,
                ) || single_seal_heading(
                    layout.text,
                    layout.font_size.round(),
                    bounds.width(),
                    bounds.height(),
                )
            }))
        && let Some(id) = db.query(&Query {
            families: &[Family::Name("UD Digi Kyokasho N")],
            weight: fontdb::Weight::BOLD,
            ..Query::default()
        })
    {
        if !fonts.fixed_seal {
            fonts.seal = true;
            layout.font_size = layout.font_size.round();
            layout.font_runs = &[];
        }
        fonts.default_face.substitute = Some([Some(id); 2]);
    }
    let gothic_caps = gothic_row && layout.text.bytes().all(|b| b.is_ascii_uppercase());
    if gothic_caps
        && let Some(id) = family_id(db, "Bahnschrift").or_else(|| {
            db.query(&Query {
                families: &[Family::Name("Meiryo")],
                weight: fontdb::Weight::BOLD,
                ..Query::default()
            })
        })
    {
        fonts.default_face.substitute = Some([Some(id); 2]);
        fonts.latin_display = true;
    }
    let mut block = shape_block(&fonts, &layout, compact || half, pairs || converted);
    if let Some(ys) = &proportional_rows {
        let longest = block.lines.iter().map(|l| l.advance).fold(0.0, f32::max);
        if block.missing_glyphs != 0
            || block.lines.len() != ys.len()
            || (!mincho_row
                && shin_go.is_none()
                && (longest - bounds.width()).abs() > layout.font_size * 0.5)
        {
            fonts.proportional_rows = false;
            block = shape_block(&fonts, &layout, compact || half, pairs || converted);
        }
    }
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
    let trim = if single && !converted {
        bracket_inset(layout.text, layout.font_size, longest, extent)
    } else {
        None
    };
    let columns = block.lines.len();
    let leading_blank = prefix > 0 && converted;
    // A leading unstyled break reserves a column even when only one
    // visible Mincho column remains. Its center uses the run's em,
    // which may differ from the default size of the empty column.
    let styled_after_blank = styled_after_blank
        || (leading_blank && mincho.is_some() && fonts.default_face.primary.is_none());
    // A standalone horizontal group can store italic only in its
    // folded style, with no surrounding run to carry that bit.
    let italic = layout.style_flags & 2 != 0
        || layout.style_runs.iter().any(|r| r.2 & 2 != 0)
        || (converted
            && layout.font == "HGP創英角ｺﾞｼｯｸUB"
            && layout.folded_style & 3 == 3
            && block.lines[0].folded
            && wide_mark_group(layout.text, w, layout.font_size, true));
    let with_blanks = if converted && !leading_blank && columns > 1 {
        if layout.size_runs.is_empty() {
            spaced_columns(layout.text, w, layout.font_size, layout.line_spacing_runs)
                .or_else(|| spaced_columns(layout.text, w, source_em, layout.line_spacing_runs))
        } else {
            mixed_blank_centers(
                layout.text,
                w,
                source_em,
                layout.size_runs,
                layout.line_spacing_runs,
            )
        }
        .filter(|v| v.len() == columns)
    } else {
        None
    };
    let has_blank_span = with_blanks.is_some();
    let mut pitched_span = false;
    let centers = if mincho_centers.is_some() {
        mincho_centers
    } else if has_blank_span {
        with_blanks
    } else if converted && (columns > 1 || styled_after_blank) {
        let metrics: Vec<_> = block
            .lines
            .iter()
            .map(|line| (line.largest, line.pitch))
            .collect();
        if leading_blank {
            Some(left_anchored_columns(
                &metrics,
                if styled_after_blank { 1.04 } else { 1.05 },
            ))
        } else {
            let mixed = metrics.windows(2).any(|p| p[0].0 != p[1].0);
            if !mixed && italic && block.lines.iter().all(|l| l.folded) {
                folded_italic_centers(w, &metrics)
            } else if mixed {
                mixed_centers(w, &metrics).or_else(|| {
                    if layout.font == "HGP重ね角ｺﾞｼｯｸH"
                        && block.lines.last()?.folded
                        && block.lines[..columns - 1].iter().all(|l| !l.folded)
                        && let Some(positions) = folded_tail_centers(w, source_em, &metrics)
                    {
                        return Some(positions);
                    }
                    if layout.font != "ComicStudio-GA"
                        || layout.size_runs.is_empty()
                        || explicit_family.is_some()
                        || block.lines.iter().any(|l| l.folded)
                    {
                        return None;
                    }
                    let positions = trailing_columns(w, &metrics)
                        .or_else(|| pitched_em_centers(w, &metrics))?;
                    pitched_span = true;
                    Some(positions)
                })
            } else {
                None
            }
            .or_else(|| {
                if layout.font == "ComicStudio-GA"
                    && fonts.default_face.primary.is_none()
                    && block.lines.iter().all(|l| l.folded)
                    && let Some(positions) = antique_digit_columns(layout.text, w, &metrics)
                {
                    return Some(positions);
                }
                let mut positions = converted_centers(w, &metrics, |i| block.lines[i].folded)?;
                if compact_antique
                    && !mixed
                    && layout.size_runs.is_empty()
                    && block.lines.iter().all(|l| !l.folded)
                {
                    antique_column_pitch(&mut positions, &metrics, source_em);
                }
                Some(positions)
            })
        }
    } else {
        None
    };
    // A folded Latin group can leave extra room at the end of a
    // converted column. Validate the cross-axis span independently.
    let folded_span = centers.is_some()
        && !leading_blank
        && block.lines.iter().any(|line| line.folded)
        && (longest - extent).abs() < layout.font_size;
    // A substitute can change the reading length without changing
    // a validated full-width span of equal-size Antique columns.
    let saved_columns = converted
        && block.missing_glyphs == 0
        && (has_blank_span
            || (centers.is_some()
                && !leading_blank
                && layout.size_runs.is_empty()
                && layout.font == "ComicStudio-GA"
                && explicit_family.is_none())
            || (pitched_span && (longest - extent).abs() < layout.font_size)
            || folded_span
            || (columns == 1
                && layout.font == "HG明朝B"
                && block.lines[0].folded
                && folded_mincho_tail(layout.text, layout.font_size, extent - longest))
            || (longest - extent).abs()
                < layout.font_size * if explicit_family.is_some() { 1. } else { 0.55 })
        && w >= layout.font_size * columns as f32 * 0.95;
    let heading = layout.legacy_heading()
        && fonts.default_face.primary.is_none()
        && single
        && block.missing_glyphs == 0
        && (longest - extent).abs() <= layout.font_size * if mixed { 1.25 } else { 0.6 };
    let antique = if fonts.proportional_rows {
        proportional_rows
    } else if !layout.vertical
        && layout.font == "ComicStudio-GA"
        && fonts.default_face.primary.is_none()
        && layout.size_runs.is_empty()
        && columns > 1
        && block.missing_glyphs == 0
    {
        antique_rows(
            layout.text,
            layout.font_size,
            h,
            layout.line_spacing_runs,
            false,
        )
        .filter(|v| v.len() == columns)
    } else {
        None
    };
    let rows = if seal_row
        && single
        && block.missing_glyphs == 0
        && fits_seal_row(extent, h, longest, layout.font_size)
    {
        Some(vec![h * 0.5])
    } else if let Some(positions) = antique_caption
        && positions.len() == columns
        && block.missing_glyphs == 0
        && (longest - extent).abs() < layout.font_size
    {
        Some(positions)
    } else if (heavy || seal_row)
        && !layout.vertical
        && columns > 1
        && block.missing_glyphs == 0
        && (longest - extent).abs() < layout.font_size
    {
        row_centers(
            h,
            layout.font_size,
            block.lines.iter().map(|line| line.pitch),
        )
    } else {
        None
    };
    let title_rows = if !layout.vertical
        && layout.postscript == Some("MinIWA-Bd-V3")
        && fonts.default_face.primary.is_none()
        && block.missing_glyphs == 0
        && let [title, subtitle] = block.lines.as_slice()
        && (title.advance - extent).abs() <= title.largest * 0.08
        && subtitle.advance <= title.advance
    {
        mincho_title_centers(h, title.largest, subtitle.largest, subtitle.pitch)
    } else {
        None
    };
    let native = title_rows.is_some()
        || rows.is_some()
        || heading
        || saved_columns
        || ((layout.balloon && !block.fallback) || layout.vertical)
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
    let centers = centers.filter(|_| saved_columns).or_else(|| {
        if !native
            || !layout.vertical
            || layout.size_runs.is_empty()
            || layout.ruby_pitch.is_some()
            || fonts.default_face.primary.is_some()
            || !mystery_face(layout.font, layout.postscript)
            || layout.font_runs.iter().any(|r| !mystery_face(r.2, None))
        {
            return None;
        }
        let mut columns: Vec<_> = block.lines.iter().map(|l| (l.largest, l.pitch)).collect();
        display_paragraph_centers(w, layout.text, layout.size_runs, &mut columns)
    });
    // The substituted columns have a small right bearing independent
    // of the paragraph pitch. Apply it once, not per column.
    let mincho_bearing = if converted
        && columns > 1
        && explicit_family.is_some()
        && layout.size_runs.is_empty()
        && layout.tracking_runs.is_empty()
        && antique_mincho_columns(layout.font, layout.auxiliary_font, layout.line_spacing_runs)
    {
        (layout.font_size / 128.).round()
    } else {
        0.
    };
    let last = block.lines.last().unwrap().baseline;
    let caption_bearing = if fonts.proportional_rows
        && layout.font == "HG創英角ｺﾞｼｯｸUB"
        && matches!(layout.alignment, TextAlignment::Center)
    {
        lines(layout.text)
            .zip(&block.lines)
            .find(|(_, line)| line.advance == longest)
            .map_or(0., |((_, row), line)| {
                caption_left_bearing(row, line.ink.left(), layout.font_size)
            })
    } else {
        0.
    };
    for (index, line) in block.lines.into_iter().enumerate() {
        let (scale, [x, y]) = if native {
            let x = left - visible_left as f32;
            let y = top - visible_top as f32;
            // Alignment is relative to the longest advance, not the padded
            // object box. The latter can include extra pixels at the end.
            let shift = line_offset(layout.alignment, longest, line.advance) - trim.unwrap_or(0.0);
            if let Some(positions) = title_rows {
                (
                    1.,
                    [
                        x + shift,
                        y + positions[index] - (line.ink.top() + line.ink.bottom()) * 0.5,
                    ],
                )
            } else if let Some(positions) = &rows {
                (
                    1.,
                    [x + shift, y + positions[index] + layout.font_size * 0.38],
                )
            } else if layout.vertical {
                let column = if single && italic && saved_columns {
                    // Folded punctuation can extend past a single em.
                    italic_column(w, line.cross_size, line.largest, line.folded)
                } else if single && italic {
                    layout.font_size
                } else {
                    w
                };
                // An outer reading can have a tight ink box, narrower than
                // one em. Its right bearing is outside the stored bounds.
                let center = if let Some(positions) = &centers {
                    positions[index]
                } else if saved_columns && columns > 1 {
                    column_center(w, layout.font_size, columns, index)
                } else if layout.outer_ruby {
                    w - line.ink.right()
                } else if columns > 1
                    && layout.postscript == Some("RodinPro-EB")
                    && fonts.default_face.primary.is_none()
                    && layout.font_runs.is_empty()
                    && layout.size_runs.is_empty()
                    && let Some(center) =
                        right_aligned_column(w, layout.font_size, last, line.baseline)
                {
                    center
                } else {
                    (column + last) * 0.5 - line.baseline
                };
                (1.0, [x + center - mincho_bearing, y + shift])
            } else {
                let adjust =
                    if heading && layout.text.starts_with('「') && layout.text.ends_with('」') {
                        (extent - longest) * 0.5
                    } else {
                        0.
                    };
                let ascent = if heading
                    && layout.text.contains('♪')
                    && (h - layout.font_size.floor() * 1.115).abs() <= 2.
                {
                    // Use the mixed Japanese/Latin baseline even when
                    // the only Latin-face glyph is the music note.
                    (layout.font_size.floor() * 0.897).round()
                } else {
                    line.ascent.round()
                };
                (1.0, [x + adjust + shift, y + ascent + line.baseline])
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
        // The available width can shrink the substitute horizontally,
        // but its row height is already determined by the saved pitch.
        let (sx_fit, scale) = (
            if fonts.proportional_rows { 1. } else { scale },
            if antique.is_some() { 1. } else { scale },
        );
        let x = if fonts.proportional_rows {
            left - visible_left as f32 + line_offset(layout.alignment, longest, line.advance)
                - caption_bearing
        } else {
            x
        };
        let y = if let Some(rows) = &antique {
            let origin = top - visible_top as f32 + rows[index];
            if fonts.proportional_rows {
                origin
            } else {
                origin - (line.ink.bottom() + line.ink.top()) * scale * 0.5
            }
        } else {
            y
        };
        // Substituted proportional digits can be much narrower than
        // the original face. Keep a single horizontal line inside the
        // saved ink area without shrinking both axes to fit its height.
        let serif = fonts.default_face.primary.is_none()
            && layout
                .postscript
                .is_some_and(|ps| ps.starts_with("Matisse"))
            && !layout.vertical
            && single
            && block.missing_glyphs == 0
            && layout.font_runs.is_empty()
            && layout.size_runs.is_empty()
            && layout.tracking_runs.is_empty()
            && serif_title_fits(
                layout.text,
                layout.font_size,
                bounds,
                line.ink,
                line.advance,
            );
        let heading_baseline =
            (mincho_row && fonts.heavy.is_some() && line.advance > 0. && block.missing_glyphs == 0)
                .then(|| {
                    mincho_positions
                        .as_ref()
                        .and_then(|p| p.get(index))
                        .copied()
                        .unwrap_or_else(|| (layout.font_size * 0.88).round())
                })
                .or_else(|| {
                    shin_go.filter(|_| {
                        heavy_heading
                            && fonts.heavy.is_some()
                            && block.missing_glyphs == 0
                            && line.advance > 0.
                    })
                });
        let scale = if serif || heading_baseline.is_some() {
            1.
        } else {
            scale
        };
        let (sx, x, y) = if let Some(baseline) = heading_baseline {
            (
                if mincho_row { 1. } else { w / line.advance },
                left - visible_left as f32,
                top - visible_top as f32 + baseline,
            )
        } else if serif && (!layout.text.is_ascii() || display_caps(&layout)) {
            let baseline = if display_caps(&layout) {
                layout.font_size * 0.007
            } else {
                0.
            };
            (
                w / line.advance,
                left - visible_left as f32,
                area.top() + (area.height() - line.ink.top() - line.ink.bottom()) * 0.5 + baseline,
            )
        } else if fonts.latin_display
            && block.missing_glyphs == 0
            && let Some(placement) =
                display_placement(area, line.ink, left - visible_left as f32, w, line.advance)
        {
            placement
        } else if block.fallback
            && !fonts.proportional_rows
            && rows.is_none()
            && !heading
            && single
            && !layout.vertical
            && block.missing_glyphs == 0
            && layout.text.trim() == layout.text
            && (0.85..=1.1).contains(&(h / layout.font_size))
            && let Some(placement) = fitted_substitute(area, line.ink, scale)
        {
            placement
        } else {
            (sx_fit, x, y)
        };
        let (sx, scale, x, y) = if layout.vertical
            && fonts.seal
            && block.missing_glyphs == 0
            && (0.8..=1.2).contains(&(h / longest))
        {
            // The terminal dots have a shorter bottom bearing than the
            // fallback's full cell. Keep other columns at their own pitch.
            let extent = if line.ends_in_dots && line.advance == longest {
                longest - line.largest * 0.05
            } else {
                longest
            };
            let scale = h / extent.max(1.);
            (
                0.94,
                scale,
                right - visible_left as f32 - line.largest * 0.5 - line.baseline,
                top - visible_top as f32
                    + scale * line_offset(layout.alignment, longest, line.advance),
            )
        } else {
            (sx, scale, x, y)
        };
        let (sx, scale, x, y) = if gothic_row && block.missing_glyphs == 0 {
            gothic_row_placement(w, h, line.ink, gothic_caps).map_or(
                (sx, scale, x, y),
                |(a, b, dx, dy)| {
                    (
                        a,
                        b,
                        left - visible_left as f32 + dx,
                        top - visible_top as f32 + dy,
                    )
                },
            )
        } else {
            (sx, scale, x, y)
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
                text_layer.fill_rect(rect, &paint, local, None);
            }
        }
        // Mixed runs already receive horizontal spread during outlining.
        // Only stroke a uniform Mincho weight without per-run synthesis.
        let stroke_mincho = mincho_bold && layout.style_runs.is_empty();
        if stroke_mincho || (heavy && fonts.heavy.is_some()) {
            let stroke = tiny_skia::Stroke {
                width: layout.font_size * if stroke_mincho { 0.026 } else { 0.039 },
                line_join: tiny_skia::LineJoin::Round,
                ..Default::default()
            };
            text_layer.stroke_path(
                &line.path,
                &paint,
                &stroke,
                Transform::from_row(sx, 0., 0., scale, x, y).post_concat(local),
                None,
            );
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
                Transform::from_row(sx, 0.0, 0.0, scale, x + offset as f32, y).post_concat(local),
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

// The proportional seal face has tighter kana bearings than kanji.
// Keep the full column pitch even when the visible reading is short.
fn seal_mark_group(text: &str, index: usize) -> bool {
    let is_mark = |b: &u8| matches!(b, b'!' | b'?');
    let bytes = text.as_bytes();
    if !bytes.get(index).is_some_and(is_mark) {
        return false;
    }
    let before = bytes[..index]
        .iter()
        .rev()
        .take(4)
        .take_while(|b| is_mark(b))
        .count();
    let after = bytes[index..]
        .iter()
        .take(5)
        .take_while(|b| is_mark(b))
        .count();
    (2..=4).contains(&(before + after))
}

#[test]
fn proportional_seal_groups_can_occur_mid_column() {
    for i in 3..6 {
        assert!(seal_mark_group("字!!!字", i));
    }
    assert!(seal_mark_group("!?!?", 0));
    assert!(!seal_mark_group("字!", 3));
    assert!(!seal_mark_group("!!!!!", 3));
    assert!(!seal_mark_group("!!字", 2));
}

// Folded exclamations in the proportional seal face share one cell.
// Keep the narrow pitch and tall dots even when the fallback Latin
// glyph would be compressed horizontally to fit the group.
fn seal_exclamations(path: &mut PathBuilder, text: &str, top: f32, em: f32) -> bool {
    if !matches!(text, "!!" | "!!!" | "!!!!") {
        return false;
    }
    let y = |dy: f32| top + dy * em;
    for i in 0..text.len() {
        let center = (i as f32 - (text.len() - 1) as f32 * 0.5) * 0.192;
        let x = |dx: f32| (center + dx) * em;
        path.move_to(x(-0.06), y(0.26));
        path.cubic_to(x(-0.06), y(0.09), x(0.06), y(0.09), x(0.06), y(0.26));
        path.cubic_to(x(0.06), y(0.33), x(0.033), y(0.36), x(0.04), y(0.46));
        path.line_to(x(0.025), y(0.61));
        path.cubic_to(x(0.025), y(0.69), x(-0.04), y(0.68), x(-0.04), y(0.59));
        path.line_to(x(-0.028), y(0.45));
        path.cubic_to(x(-0.028), y(0.38), x(-0.06), y(0.34), x(-0.06), y(0.26));
        path.close();
        if let Some(dot) = Rect::from_xywh(x(-0.064), y(0.735), em * 0.12, em * 0.165) {
            path.push_oval(dot);
        }
    }
    true
}

#[test]
fn seal_exclamations_widen_by_one_pitch_without_changing_height() {
    for text in ["!!", "!!!", "!!!!"] {
        let mut path = PathBuilder::new();
        assert!(seal_exclamations(&mut path, text, 10., 100.));
        let b = path.finish().unwrap().compute_tight_bounds().unwrap();
        let width = 12.4 + 19.2 * (text.len() - 1) as f32;
        assert!((b.width() - width).abs() < 0.01);
        assert!((b.bottom() - 100.).abs() < 0.01);
        assert!((22. ..24.).contains(&b.top()));
    }
    let mut path = PathBuilder::new();
    for text in ["!", "!!!!!", "!?", "！！"] {
        assert!(!seal_exclamations(&mut path, text, 0., 100.));
    }
    assert!(path.finish().is_none());
}

// Full-width seal captions save the advance box, including side
// bearings. Stretching their ink to the box shifts terminal marks.
fn fits_seal_row(width: f32, height: f32, advance: f32, em: f32) -> bool {
    (advance - width).abs() <= 1. && (height - em).abs() <= 1.
}

#[test]
fn single_seal_caption_respects_saved_advance_and_em() {
    assert!(fits_seal_row(400., 100., 399.5, 100.));
    assert!(!fits_seal_row(400., 100., 375., 100.));
    assert!(!fits_seal_row(400., 112., 400., 100.));
}

// Fixed-pitch seal captions have detached entry marks and uneven
// stroke widths. Keep those shapes independent from the pen advance.
fn seal_zen_strokes(p: &mut PathBuilder) {
    p.move_to(9., 41.);
    p.quad_to(34., 35., 50., 10.);
    p.quad_to(62., 29., 91., 41.);
    p.move_to(31., 42.);
    p.line_to(68., 42.);
    p.move_to(28., 61.);
    p.line_to(33., 61.);
    p.move_to(45., 60.);
    p.line_to(70., 60.);
    p.move_to(49., 44.);
    p.line_to(50., 80.);
    p.move_to(16., 82.);
    p.quad_to(51., 78., 83., 81.);
}

fn seal_voice_strokes(p: &mut PathBuilder) {
    p.move_to(53., 6.);
    p.cubic_to(53., 25., 61., 20., 91., 20.);
    p.move_to(17., 22.);
    p.line_to(22., 22.);
    p.move_to(33., 22.);
    p.quad_to(56., 20., 54., 17.);
    p.line_to(54., 32.);
    p.move_to(27., 36.);
    p.quad_to(58., 30., 85., 35.);
    p.move_to(32., 47.);
    p.quad_to(41., 72., 11., 84.);
    p.move_to(49., 46.);
    p.cubic_to(73., 42., 81., 44., 78., 65.);
    p.quad_to(54., 60., 33., 65.);
    p.move_to(49., 46.);
    p.quad_to(58., 49., 54., 62.);
}

fn seal_happiness_strokes(p: &mut PathBuilder) {
    p.move_to(23., 22.);
    p.line_to(28., 22.);
    p.move_to(42., 21.);
    p.quad_to(50., 16., 72., 19.);
    p.move_to(49., 12.);
    p.line_to(49., 31.);
    p.move_to(17., 35.);
    p.quad_to(43., 30., 81., 32.);
    p.move_to(32., 43.);
    p.line_to(36., 45.);
    p.move_to(67., 41.);
    p.line_to(56., 54.);
    p.move_to(11., 57.);
    p.quad_to(50., 52., 88., 53.);
    p.move_to(22., 70.);
    p.quad_to(50., 67., 76., 67.);
    p.move_to(50., 55.);
    p.line_to(49., 85.);
}

fn rounded_seal_letter(ch: char, em: f32) -> Option<tiny_skia::Path> {
    let mut p = PathBuilder::new();
    match ch {
        'そ' => {
            p.move_to(26., 20.);
            p.quad_to(30., 25., 48., 18.);
            p.move_to(63., 18.);
            p.cubic_to(98., 8., 52., 39., 16., 48.);
            p.quad_to(68., 37., 83., 44.);
            p.move_to(61., 42.);
            p.quad_to(37., 57., 39., 66.);
            p.move_to(46., 76.);
            p.quad_to(58., 85., 73., 79.);
        }
        'っ' => {
            p.move_to(24., 44.);
            p.line_to(28., 44.);
            p.move_to(42., 42.);
            p.cubic_to(99., 32., 68., 76., 41., 76.);
        }
        'か' | 'が' => {
            p.move_to(17., 41.);
            p.line_to(23., 38.);
            p.move_to(35., 17.);
            p.cubic_to(49., 29., 29., 70., 13., 77.);
            p.move_to(37., 35.);
            p.quad_to(69., 30., 61., 46.);
            p.move_to(58., 61.);
            p.quad_to(48., 85., 38., 77.);
            p.move_to(68., 28.);
            p.quad_to(82., 39., 86., 53.);
            if ch == 'が' {
                p.move_to(71., 13.);
                p.line_to(78., 22.);
                p.move_to(84., 9.);
                p.line_to(90., 17.);
            }
        }
        'み' => {
            p.move_to(22., 21.);
            p.cubic_to(33., 22., 48., 8., 49., 26.);
            p.move_to(42., 39.);
            p.cubic_to(36., 55., 40., 75., 19., 75.);
            p.move_to(14., 64.);
            p.cubic_to(20., 37., 69., 52., 84., 62.);
            p.move_to(73., 32.);
            p.quad_to(89., 42., 58., 82.);
        }
        'ん' => {
            p.move_to(45., 16.);
            p.line_to(39., 23.);
            p.move_to(32., 37.);
            p.line_to(14., 81.);
            p.move_to(27., 51.);
            p.cubic_to(66., 28., 29., 102., 71., 72.);
            p.quad_to(80., 64., 81., 54.);
        }
        'な' => {
            p.move_to(15., 30.);
            p.quad_to(24., 36., 50., 27.);
            p.move_to(36., 15.);
            p.cubic_to(43., 21., 26., 51., 12., 60.);
            p.move_to(57., 45.);
            p.quad_to(55., 67., 76., 78.);
            p.move_to(66., 71.);
            p.cubic_to(50., 51., 30., 65., 31., 73.);
            p.move_to(37., 82.);
            p.quad_to(52., 86., 60., 75.);
            p.move_to(66., 29.);
            p.quad_to(79., 31., 82., 46.);
        }
        '幸' => seal_happiness_strokes(&mut p),
        'せ' => {
            p.move_to(13., 48.);
            p.quad_to(49., 39., 87., 42.);
            p.move_to(33., 20.);
            p.line_to(32., 27.);
            p.move_to(33., 43.);
            p.cubic_to(26., 75., 27., 88., 74., 76.);
            p.move_to(66., 17.);
            p.quad_to(68., 54., 56., 60.);
        }
        'ら' => {
            p.move_to(38., 17.);
            p.quad_to(59., 19., 64., 25.);
            p.move_to(28., 28.);
            p.cubic_to(24., 38., 18., 77., 32., 50.);
            p.quad_to(55., 39., 72., 45.);
            p.move_to(80., 59.);
            p.quad_to(78., 80., 37., 80.);
        }
        _ => return None,
    }
    p.finish()?.stroke(
        &tiny_skia::Stroke {
            width: 11.,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        },
        (em / 100.).max(1.),
    )
}

fn horizontal_seal_kana(
    path: &mut PathBuilder,
    ch: char,
    left: f32,
    baseline: f32,
    em: f32,
) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'わ' => {
            p.move_to(12., 39.);
            p.cubic_to(7., 32., 17., 27., 25., 27.);
            p.cubic_to(35., 26., 22., 17., 31., 11.);
            p.cubic_to(36., 7., 43., 18., 37., 22.);
            p.cubic_to(33., 25., 35., 36., 41., 33.);
            p.cubic_to(54., 27., 74., 24., 81., 34.);
            p.quad_to(84., 41., 75., 36.);
            p.cubic_to(66., 31., 40., 40., 36., 49.);
            p.cubic_to(32., 56., 41., 78., 32., 86.);
            p.cubic_to(26., 92., 22., 81., 26., 72.);
            p.cubic_to(32., 46., 21., 74., 12., 71.);
            p.cubic_to(2., 67., 18., 56., 24., 50.);
            p.cubic_to(34., 33., 23., 36., 12., 39.);
            p.close();
            p.move_to(82., 45.);
            p.cubic_to(81., 36., 91., 43., 89., 57.);
            p.cubic_to(87., 77., 68., 85., 56., 85.);
            p.cubic_to(48., 85., 49., 79., 54., 77.);
            p.cubic_to(73., 72., 83., 65., 82., 45.);
        }
        'た' => {
            p.move_to(16., 30.);
            p.cubic_to(16., 23., 40., 30., 37., 20.);
            p.cubic_to(32., 10., 48., 4., 47., 16.);
            p.cubic_to(45., 25., 47., 25., 64., 22.);
            p.cubic_to(72., 21., 73., 31., 62., 32.);
            p.cubic_to(40., 31., 44., 42., 36., 39.);
            p.cubic_to(34., 28., 14., 43., 16., 30.);
            p.close();
            p.move_to(14., 80.);
            p.cubic_to(31., 60., 29., 44., 37., 45.);
            p.cubic_to(44., 46., 34., 61., 28., 78.);
            p.cubic_to(22., 94., 8., 89., 14., 80.);
            p.close();
            p.move_to(48., 46.);
            p.cubic_to(47., 38., 56., 44., 65., 42.);
            p.cubic_to(75., 39., 95., 47., 80., 53.);
            p.cubic_to(75., 55., 63., 60., 68., 53.);
            p.cubic_to(70., 44., 47., 55., 48., 46.);
            p.close();
            p.move_to(47., 61.);
            p.cubic_to(53., 57., 57., 65., 51., 69.);
            p.cubic_to(42., 79., 76., 77., 85., 77.);
            p.cubic_to(96., 76., 85., 87., 74., 87.);
            p.cubic_to(44., 89., 34., 77., 47., 61.);
        }
        'し' => {
            p.move_to(21., 20.);
            p.cubic_to(25., 7., 38., 9., 33., 23.);
            p.cubic_to(29., 35., 19., 32., 21., 20.);
            p.close();
            p.move_to(23., 37.);
            p.cubic_to(27., 34., 33., 42., 32., 49.);
            p.line_to(33., 70.);
            p.cubic_to(42., 89., 68., 82., 77., 58.);
            p.cubic_to(82., 45., 84., 63., 76., 73.);
            p.cubic_to(62., 94., 29., 94., 21., 71.);
            p.cubic_to(19., 63., 25., 54., 23., 37.);
        }
        'こ' => {
            p.move_to(23., 27.);
            p.cubic_to(17., 16., 34., 15., 36., 21.);
            p.quad_to(29., 33., 23., 27.);
            p.close();
            p.move_to(44., 19.);
            p.cubic_to(46., 15., 52., 20., 62., 18.);
            p.cubic_to(83., 17., 70., 33., 61., 34.);
            p.cubic_to(56., 34., 64., 28., 56., 26.);
            p.quad_to(40., 23., 44., 19.);
            p.close();
            p.move_to(24., 52.);
            p.cubic_to(30., 48., 29., 54., 26., 59.);
            p.cubic_to(18., 75., 43., 76., 67., 70.);
            p.cubic_to(92., 65., 87., 80., 64., 84.);
            p.cubic_to(39., 82., 16., 88., 17., 66.);
            p.quad_to(16., 56., 24., 52.);
        }
        'の' => {
            p.move_to(10., 59.);
            p.cubic_to(16., 32., 25., 27., 41., 21.);
            p.cubic_to(73., 14., 91., 33., 89., 60.);
            p.cubic_to(84., 78., 72., 84., 56., 86.);
            p.cubic_to(51., 86., 49., 77., 56., 76.);
            p.cubic_to(84., 66., 92., 43., 73., 32.);
            p.cubic_to(61., 24., 54., 32., 52., 38.);
            p.cubic_to(48., 62., 42., 64., 31., 77.);
            p.cubic_to(24., 84., 12., 73., 20., 69.);
            p.cubic_to(28., 70., 46., 48., 46., 40.);
            p.cubic_to(47., 27., 29., 30., 22., 49.);
            p.line_to(16., 65.);
            p.quad_to(8., 68., 10., 59.);
        }
        'ま' => {
            p.move_to(17., 31.);
            p.cubic_to(17., 21., 49., 32., 46., 22.);
            p.cubic_to(43., 5., 59., 6., 57., 19.);
            p.cubic_to(55., 32., 85., 18., 85., 28.);
            p.cubic_to(86., 36., 51., 29., 56., 39.);
            p.cubic_to(59., 43., 96., 38., 89., 49.);
            p.cubic_to(86., 54., 60., 46., 58., 51.);
            p.cubic_to(56., 59., 89., 68., 86., 79.);
            p.cubic_to(83., 90., 71., 72., 60., 72.);
            p.cubic_to(56., 87., 42., 94., 29., 87.);
            p.cubic_to(24., 83., 31., 80., 36., 82.);
            p.cubic_to(47., 83., 53., 65., 43., 66.);
            p.cubic_to(34., 64., 29., 68., 27., 75.);
            p.cubic_to(24., 82., 16., 75., 22., 67.);
            p.cubic_to(28., 58., 50., 59., 49., 53.);
            p.cubic_to(48., 46., 28., 48., 20., 52.);
            p.cubic_to(10., 55., 12., 41., 22., 43.);
            p.cubic_to(32., 45., 51., 43., 48., 37.);
            p.cubic_to(45., 27., 17., 41., 17., 31.);
        }
        _ => {
            let Some(letter) = rounded_seal_letter(ch, em) else {
                return false;
            };
            p.push_path(&letter);
        }
    }
    p.close();
    let transform = Transform::from_row(em / 100., 0., 0., em / 100., left, baseline - em * 0.88);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn seal_caption_letters_stay_in_their_horizontal_cells() {
    for ch in "わたしこのまそっかがみんな幸せら".chars() {
        let mut p = PathBuilder::new();
        assert!(horizontal_seal_kana(&mut p, ch, 20., 108., 100.));
        let r = p.finish().unwrap().compute_tight_bounds().unwrap();
        assert!(r.left() > 20. && r.right() < 120.);
        assert!(r.top() > 20. && r.bottom() < 120.);
        assert!(r.width() > 50. && r.height() > if ch == 'っ' { 40. } else { 60. });
    }
    let mut p = PathBuilder::new();
    assert!(!horizontal_seal_kana(&mut p, '…', 0., 0., 100.));
    assert!(p.finish().is_none());
}

fn seal_ellipsis(builder: &mut PathBuilder, x: f32, baseline: f32, size: f32) {
    for i in 0..3 {
        builder.push_circle(
            x + (i as f32 + 0.5) * size / 3.,
            baseline - size * 0.39,
            size / 16.,
        );
    }
}

#[test]
fn seal_ellipsis_centers_three_round_dots_in_one_cell() {
    let mut builder = PathBuilder::new();
    seal_ellipsis(&mut builder, 12., 139., 100.);
    let path = builder.finish().unwrap();
    let bounds = path.bounds();
    assert!((bounds.left() + bounds.right() - 124.).abs() < 0.001);
    assert_eq!(bounds.height(), 12.5);
    assert_eq!(bounds.top(), 93.75);
    assert_eq!(
        path.segments()
            .filter(|v| matches!(v, tiny_skia::PathSegment::MoveTo(_)))
            .count(),
        3
    );
}

// The proportional face has a smaller outline for small hiragana
// vowels. The fallback's small vowels still occupy most of an em.
fn seal_small_vowel(ch: char) -> bool {
    matches!(ch, 'ぁ' | 'ぃ' | 'ぅ' | 'ぇ' | 'ぉ')
}

// The substitute's kana and exclamation marks fill more of the
// terminal cell than the proportional seal face. Keep the pen pitch
// and the horizontal metrics independent of the vertical ink fit.
fn seal_heading_ink(text: &str, index: usize) -> Option<(f32, f32)> {
    // Only the last kana (three UTF-8 bytes) and up to four marks qualify.
    if text.len().saturating_sub(index) > 7 || text.contains(['\r', '\n']) {
        return None;
    }
    let prefix = text.trim_end_matches('!');
    if prefix.is_empty() || !(3..=4).contains(&(text.len() - prefix.len())) {
        return None;
    }
    let ch = text.get(index..)?.chars().next()?;
    if index >= prefix.len() {
        Some((0.92, 0.02))
    } else if index + ch.len_utf8() == prefix.len()
        && matches!(ch, 'ぁ'..='ん')
        && !seal_small_vowel(ch)
    {
        Some((0.92, -0.035))
    } else {
        None
    }
}

#[test]
fn seal_heading_ink_only_changes_the_terminal_kana_and_marks() {
    let heading = "空へ!!!";
    assert_eq!(seal_heading_ink(heading, 0), None);
    assert_eq!(seal_heading_ink(heading, 3), Some((0.92, -0.035)));
    assert_eq!(seal_heading_ink(heading, 6), Some((0.92, 0.02)));
    assert_eq!(seal_heading_ink("空へ!!", 3), None);
    assert_eq!(seal_heading_ink("空\nへ!!!", 4), None);
    assert_eq!(seal_heading_ink("空ぁ!!!!", 3), None);
}

// A GA circle embedded in proportional Antique occupies a full
// vertical cell with additional leading. The ring itself is smaller
// than the standard Gothic circle and has a thin, open counter.
fn antique_circle(path: &mut PathBuilder, pen: f32, em: f32, width: f32) {
    let mut ring = PathBuilder::new();
    ring.push_circle(0., 0., 0.197 * em);
    if let Some(outline) = ring
        .finish()
        .and_then(|p| {
            p.stroke(
                &tiny_skia::Stroke {
                    width: 0.04 * em,
                    ..Default::default()
                },
                1.,
            )
        })
        .and_then(|p| p.transform(Transform::from_row(width, 0., 0., 1., 0., pen + 0.61 * em)))
    {
        path.push_path(&outline);
    }
}

#[test]
fn antique_circle_has_a_hollow_center_and_independent_vertical_pitch() {
    for width in [1., 0.75] {
        let mut path = PathBuilder::new();
        antique_circle(&mut path, 10., 100., width);
        let outline = path.finish().unwrap();
        let bounds = outline.compute_tight_bounds().unwrap();
        assert!((bounds.width() - 43.4 * width).abs() < 0.1);
        assert!((bounds.height() - 43.4).abs() < 0.1);
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &outline,
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        assert_eq!(image.pixel(50, 71).unwrap().alpha(), 0);
        assert_eq!(image.pixel(50, 51).unwrap().alpha(), 255);
    }
}

fn vertical_ellipsis(builder: &mut PathBuilder, pen: f32, size: f32, radius: f32) {
    for i in 0..3 {
        builder.push_circle(0., pen + (i as f32 + 0.5) * size / 3., radius);
    }
}

// Seal lettering has variable brush pressure. A uniform stroke closes
// the breaks in the mouth radical and the return stroke of the small a.
// Keep the outlines in em units so width changes preserve those gaps.
fn seal_round_letter(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        '鳴' => {
            // The top and right strokes of the mouth stop short of each other.
            p.move_to(5., 32.);
            p.cubic_to(4., 24., 4., 24., 20., 22.);
            p.cubic_to(37., 19., 35., 34., 30., 33.);
            p.cubic_to(27., 28., 25., 28., 20., 28.);
            p.cubic_to(10., 28., 11., 32., 12., 47.);
            p.cubic_to(12., 50., 21., 54., 25., 50.);
            p.cubic_to(29., 47., 26., 33., 31., 35.);
            p.quad_to(35., 39., 35., 51.);
            p.quad_to(35., 57., 29., 57.);
            p.quad_to(19., 56., 9., 58.);
            p.cubic_to(2., 58., 3., 47., 5., 32.);
            p.close();
            // Outer contour of the bird, with a narrow gap above the hook.
            p.move_to(43., 32.);
            p.cubic_to(42., 12., 41., 14., 57., 10.);
            p.cubic_to(60., 10., 61., 3., 64., 3.);
            p.cubic_to(66., 3., 68., 11., 72., 11.);
            p.cubic_to(88., 11., 87., 14., 86., 20.);
            p.line_to(87., 32.);
            p.quad_to(85., 39., 77., 39.);
            p.quad_to(62., 38., 52., 39.);
            p.line_to(50., 43.);
            p.cubic_to(60., 45., 73., 43., 84., 44.);
            p.cubic_to(94., 42., 104., 51., 95., 51.);
            p.cubic_to(80., 50., 50., 46., 50., 52.);
            p.line_to(50., 56.);
            p.cubic_to(57., 56., 61., 60., 54., 62.);
            p.cubic_to(39., 69., 39., 58., 43., 32.);
            p.close();
            p.move_to(50., 29.);
            p.quad_to(51., 35., 58., 34.);
            p.cubic_to(72., 33., 79., 35., 79., 26.);
            p.cubic_to(80., 16., 76., 15., 66., 15.);
            p.cubic_to(51., 15., 50., 16., 50., 29.);
            p.close();
            p.move_to(55., 24.);
            p.cubic_to(57., 21., 72., 20., 73., 24.);
            p.quad_to(72., 28., 66., 28.);
            p.cubic_to(58., 28., 54., 30., 55., 24.);
            p.close();
            p.move_to(62., 57.);
            p.cubic_to(69., 54., 99., 51., 96., 67.);
            p.quad_to(94., 78., 91., 83.);
            p.cubic_to(87., 89., 70., 92., 74., 80.);
            p.cubic_to(81., 80., 88., 74., 87., 65.);
            p.cubic_to(86., 59., 74., 62., 63., 60.);
            p.quad_to(60., 60., 62., 57.);
            p.close();
            p.move_to(31., 65.);
            p.cubic_to(39., 55., 35., 78., 28., 81.);
            p.cubic_to(25., 83., 16., 79., 21., 76.);
            p.quad_to(27., 73., 31., 65.);
            p.close();
            for (x, y, dx, dy) in [
                (42., 66., 5., 15.),
                (54., 65., 6., 14.),
                (66., 63., 7., 11.),
            ] {
                p.move_to(x, y);
                p.quad_to(x + 2., y - 4., x + 5., y);
                p.cubic_to(x + dx, y + 5., x + dx + 10., y + dy - 3., x + dx, y + dy);
                p.quad_to(x + 1., y + dy + 1., x, y);
                p.close();
            }
        }
        'ぁ' => {
            // The top bar joins the stem, but the bowl remains open
            // at the lower right. The short diagonal ends inside it.
            p.move_to(30.5, 26.);
            p.quad_to(32., 19., 44., 24.);
            p.quad_to(49., 23., 54., 12.);
            p.line_to(59., 13.);
            p.quad_to(59., 21., 69., 19.);
            p.quad_to(87., 17., 87., 24.);
            p.quad_to(85., 27., 66., 26.);
            p.quad_to(62., 26., 56., 32.);
            p.line_to(70., 32.);
            p.line_to(73., 29.);
            p.line_to(77., 30.);
            p.line_to(80., 34.);
            p.cubic_to(104., 39., 93., 69., 75., 70.);
            p.quad_to(70., 70., 72., 64.);
            p.cubic_to(84., 59., 90., 48., 78., 43.);
            p.line_to(74., 46.);
            p.line_to(69., 45.);
            p.cubic_to(67., 35., 58., 38., 56., 44.);
            p.quad_to(58., 51., 62., 54.);
            p.line_to(68., 51.);
            p.line_to(70., 54.);
            p.quad_to(65., 66., 47., 71.);
            p.cubic_to(34., 70., 32., 65., 36., 60.);
            p.quad_to(47., 68., 54., 59.);
            p.quad_to(49., 54., 48., 48.);
            p.quad_to(41., 44., 37., 55.);
            p.quad_to(33., 58., 30., 54.);
            p.quad_to(32., 45., 44., 39.);
            p.line_to(50., 33.);
            p.line_to(50., 31.);
            p.line_to(44., 28.);
            p.cubic_to(38., 33., 30., 34., 30.5, 26.);
            p.close();
        }
        _ => return false,
    }
    let transform =
        Transform::from_row(em * width / 100., 0., 0., em / 100., -em * width * 0.5, top);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn seal_brush_breaks_do_not_fill_in_at_narrow_widths() {
    for width in [1., 0.5] {
        for (ch, gap, ink) in [('鳴', (31, 34), (31, 44)), ('ぁ', (64, 47), (64, 56))] {
            let mut p = PathBuilder::new();
            assert!(seal_round_letter(&mut p, ch, 0., 400., width));
            let mut image = tiny_skia::Pixmap::new(400, 400).unwrap();
            image.fill_path(
                &p.finish().unwrap(),
                &Paint::default(),
                FillRule::Winding,
                Transform::from_translate(200., 0.),
                None,
            );
            let alpha = |(x, y): (i32, u32)| {
                image
                    .pixel((200. + (x - 50) as f32 * 4. * width) as u32, y * 4)
                    .unwrap()
                    .alpha()
            };
            assert_eq!(alpha(gap), 0);
            assert_eq!(alpha(ink), 255);
        }
    }
}

#[test]
fn seal_display_letters_fit_their_advance_and_preserve_width_scaling() {
    for ch in ['鳴', 'ぁ'] {
        for width in [0.5, 1., 1.5] {
            let mut path = PathBuilder::new();
            assert!(seal_round_letter(&mut path, ch, 30., 100., width));
            let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
            assert!(bounds.left() >= -50. * width && bounds.right() <= 50. * width);
            assert!(bounds.top() > 30.);
            assert!(bounds.bottom() <= 30. + 100. * (1. - seal_advance_reduction(ch)));
            assert!(bounds.width() / width > if ch == '鳴' { 90. } else { 60. });
        }
    }
}

// The upright seal substitute joins the detached entry strokes. Keep
// them separate and taper the return strokes within the shortened cell.
fn seal_brush_kana(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let top = if ch == 'け' { top + 0.02 * em } else { top };
    let x = |u: f32| (u - 50.) * em * width / 100.;
    let y = |v: f32| top + v * em / 100.;
    match ch {
        'さ' => {
            path.move_to(x(14.), y(29.));
            path.cubic_to(x(18.), y(20.), x(32.), y(29.), x(26.), y(35.));
            path.cubic_to(x(21.), y(40.), x(10.), y(37.), x(14.), y(29.));
            path.close();
            path.move_to(x(39.), y(9.));
            path.cubic_to(x(42.), y(4.), x(51.), y(6.), x(52.), y(13.));
            path.cubic_to(x(54.), y(27.), x(61.), y(23.), x(79.), y(21.));
            path.cubic_to(x(86.), y(19.), x(87.), y(29.), x(80.), y(30.));
            path.cubic_to(x(64.), y(32.), x(60.), y(32.), x(71.), y(43.));
            path.cubic_to(x(79.), y(50.), x(72.), y(57.), x(67.), y(55.));
            path.cubic_to(x(53.), y(51.), x(40.), y(51.), x(27.), y(56.));
            path.cubic_to(x(19.), y(60.), x(25.), y(46.), x(41.), y(44.));
            path.cubic_to(x(50.), y(43.), x(63.), y(49.), x(59.), y(41.));
            path.cubic_to(x(52.), y(30.), x(37.), y(39.), x(34.), y(32.));
            path.cubic_to(x(31.), y(22.), x(53.), y(29.), x(42.), y(19.));
            path.cubic_to(x(39.), y(17.), x(36.), y(13.), x(39.), y(9.));
            path.close();
            path.move_to(x(20.), y(70.));
            path.cubic_to(x(18.), y(65.), x(22.), y(60.), x(28.), y(67.));
            path.cubic_to(x(36.), y(77.), x(51.), y(77.), x(70.), y(72.));
            path.cubic_to(x(78.), y(70.), x(80.), y(78.), x(71.), y(81.));
            path.cubic_to(x(49.), y(87.), x(26.), y(89.), x(20.), y(70.));
            path.close();
        }
        'け' => {
            path.move_to(x(17.), y(23.));
            path.cubic_to(x(17.), y(4.), x(25.), y(5.), x(27.), y(14.));
            path.cubic_to(x(29.), y(20.), x(17.), y(33.), x(17.), y(23.));
            path.close();
            path.move_to(x(16.), y(38.));
            path.cubic_to(x(17.), y(34.), x(22.), y(32.), x(21.), y(38.));
            path.cubic_to(x(19.), y(90.), x(40.), y(42.), x(33.), y(68.));
            path.cubic_to(x(30.), y(78.), x(21.), y(79.), x(17.), y(71.));
            path.cubic_to(x(12.), y(64.), x(13.), y(51.), x(16.), y(38.));
            path.close();
            path.move_to(x(38.), y(27.));
            path.cubic_to(x(41.), y(16.), x(60.), y(22.), x(54.), y(27.));
            path.cubic_to(x(49.), y(32.), x(37.), y(34.), x(38.), y(27.));
            path.close();
            path.move_to(x(63.), y(10.));
            path.cubic_to(x(60.), y(2.), x(73.), y(2.), x(74.), y(12.));
            path.cubic_to(x(74.), y(24.), x(78.), y(19.), x(88.), y(19.));
            path.cubic_to(x(96.), y(19.), x(96.), y(29.), x(88.), y(28.));
            path.cubic_to(x(71.), y(27.), x(75.), y(30.), x(75.), y(43.));
            path.cubic_to(x(75.), y(65.), x(69.), y(78.), x(61.), y(80.));
            path.cubic_to(x(56.), y(81.), x(51.), y(76.), x(56.), y(73.));
            path.cubic_to(x(64.), y(66.), x(68.), y(46.), x(68.), y(34.));
            path.cubic_to(x(68.), y(24.), x(55.), y(30.), x(62.), y(21.));
            path.cubic_to(x(66.), y(17.), x(64.), y(14.), x(63.), y(10.));
            path.close();
        }
        _ => return false,
    }
    true
}

#[test]
fn seal_kana_fit_the_proportional_cell_and_scale_about_its_axis() {
    for ch in ['さ', 'け'] {
        for width in [0.75, 1., 1.5] {
            let mut path = PathBuilder::new();
            assert!(seal_brush_kana(&mut path, ch, 20., 100., width));
            let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
            assert!((20. ..30.).contains(&bounds.top()));
            assert!(bounds.bottom() <= 20. + 100. * (1. - seal_advance_reduction(ch)));
            assert!((-40. ..-35.).contains(&(bounds.left() / width)));
            assert!((33. ..45.).contains(&(bounds.right() / width)));
        }
    }
    let mut path = PathBuilder::new();
    assert!(!seal_brush_kana(&mut path, 'カ', 0., 100., 1.));
    assert!(path.finish().is_none());
}

fn mystery_symbol(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    match ch {
        '♥' => mystery_heart(path, top, em, width),
        'っ' => mystery_small_tsu(path, top, em, width),
        _ => return mystery_kana(path, ch, top, em, width),
    }
    true
}

// The display face uses flared stems and thin crossbars with a raised
// right end. Wind all components clockwise so their intersections fill.
fn mystery_stem(p: &mut PathBuilder, x: f32, y: f32, end: f32, w: f32) {
    p.move_to(x - w, y + 2.);
    p.quad_to(x - w - 2., y - 2., x + w, y + 2.);
    p.quad_to(x + w + 3., y + 4., x + w * 0.6, y + 8.);
    p.quad_to(x + w * 0.32, (y + end) * 0.5, x + w, end - 5.);
    p.cubic_to(x + w + 1., end + 1., x - w - 2., end + 2., x - w, end - 4.);
    p.quad_to(x - w * 0.34, (y + end) * 0.5, x - w, y + 2.);
    p.close();
}

fn mystery_bar(p: &mut PathBuilder, x: f32, end: f32, y: f32, cap: f32) {
    p.move_to(x, y - 1.);
    p.quad_to(x - 1., y - 5., x + 4., y - 3.);
    p.quad_to((x + end) * 0.5, y - 1., end - cap * 1.6, y - 3.);
    p.quad_to(end - cap, y - 3. - cap, end - cap * 0.7, y - 2. - cap);
    p.quad_to(end + 2., y - 1., end, y + 1.);
    p.quad_to(end - 3., y + 5., end - cap * 1.5, y + 3.);
    p.quad_to((x + end) * 0.5, y + 2., x + 4., y + 4.);
    p.quad_to(x + 1., y + 5., x, y - 1.);
    p.close();
}

fn mystery_kanji(p: &mut PathBuilder, ch: char) -> bool {
    match ch {
        '穴' | '入' => {
            // Both forms have a broad right finishing stroke with
            // a hooked foot. The roof lowers the split in the legs.
            if ch == '穴' {
                p.move_to(42., 6.);
                p.quad_to(40., 3., 58., 7.);
                p.quad_to(66., 10., 57., 14.);
                p.quad_to(54., 26., 76., 18.);
                p.quad_to(82., 10., 86., 16.);
                p.cubic_to(102., 29., 98., 35., 87., 31.);
                p.cubic_to(81., 29., 78., 40., 73., 35.);
                p.quad_to(71., 33., 79., 25.);
                p.quad_to(70., 32., 24., 25.);
                p.cubic_to(28., 45., 7., 45., 8., 33.);
                p.cubic_to(8., 24., 18., 30., 18., 16.);
                p.quad_to(20., 8., 24., 19.);
                p.cubic_to(51., 26., 43., 20., 42., 6.);
                p.close();
                p.move_to(25., 45.);
                p.quad_to(25., 41., 44., 47.);
                p.quad_to(51., 50., 42., 54.);
                p.cubic_to(38., 76., 30., 68., 8., 96.);
                p.quad_to(4., 99., 5., 93.);
                p.quad_to(27., 66., 25., 45.);
                p.close();
                p.move_to(36., 38.);
                p.quad_to(36., 35., 56., 38.);
                p.quad_to(61., 38., 63., 34.);
                p.quad_to(65., 30., 72., 38.);
                p.quad_to(77., 43., 67., 45.);
                p.quad_to(79., 73., 96., 77.);
                p.quad_to(100., 81., 94., 83.);
                p.cubic_to(86., 83., 94., 104., 81., 94.);
                p.cubic_to(61., 78., 70., 67., 60., 43.);
                p.cubic_to(58., 38., 36., 52., 36., 38.);
            } else {
                p.move_to(19., 14.);
                p.quad_to(17., 11., 39., 13.);
                p.cubic_to(45., 13., 45., 2., 51., 7.);
                p.quad_to(70., 19., 59., 21.);
                p.quad_to(74., 68., 95., 76.);
                p.quad_to(101., 81., 93., 82.);
                p.cubic_to(83., 80., 93., 102., 80., 93.);
                p.cubic_to(57., 72., 67., 36., 52., 22.);
                p.cubic_to(47., 18., 51., 47., 43., 59.);
                p.cubic_to(38., 69., 25., 73., 7., 95.);
                p.quad_to(2., 98., 4., 90.);
                p.cubic_to(33., 64., 21., 65., 42., 30.);
                p.cubic_to(52., 8., 19., 29., 19., 14.);
            }
            p.close();
        }
        '私' => {
            // The grain radical joins at the crossbar. Leave the
            // triangular opening above the curling terminal of ム.
            p.move_to(6., 19.);
            p.quad_to(24., 14., 35., 6.);
            p.quad_to(38., 4., 48., 14.);
            p.quad_to(53., 21., 42., 20.);
            p.cubic_to(29., 18., 29., 42., 40., 29.);
            p.quad_to(43., 21., 54., 34.);
            p.quad_to(56., 44., 35., 37.);
            p.cubic_to(33., 49., 54., 47., 51., 60.);
            p.cubic_to(49., 70., 35., 67., 37., 59.);
            p.quad_to(39., 51., 32., 47.);
            p.line_to(35., 91.);
            p.quad_to(34., 99., 21., 96.);
            p.cubic_to(15., 95., 31., 48., 18., 62.);
            p.cubic_to(13., 68., 8., 80., 2., 76.);
            p.quad_to(0., 75., 5., 70.);
            p.cubic_to(45., 22., 6., 49., 5., 35.);
            p.cubic_to(3., 27., 18., 37., 23., 32.);
            p.cubic_to(25., 10., 1., 32., 6., 19.);
            p.close();
            p.move_to(58., 9.);
            p.quad_to(57., 4., 76., 11.);
            p.quad_to(84., 15., 74., 18.);
            p.cubic_to(74., 40., 54., 55., 55., 76.);
            p.quad_to(67., 71., 77., 72.);
            p.line_to(68., 55.);
            p.quad_to(68., 47., 74., 53.);
            p.cubic_to(86., 75., 102., 74., 90., 92.);
            p.cubic_to(86., 99., 76., 94., 78., 82.);
            p.cubic_to(79., 69., 61., 90., 50., 90.);
            p.quad_to(45., 104., 39., 77.);
            p.quad_to(38., 71., 48., 75.);
            p.quad_to(60., 44., 58., 9.);
            p.close();
        }
        '作' => {
            // Two descending shoulders with a pinched waist below
            // each junction. Keep the right crossbars independent.
            p.move_to(22., 8.);
            p.quad_to(22., 4., 40., 11.);
            p.quad_to(46., 15., 38., 17.);
            p.cubic_to(35., 25., 25., 29., 28., 32.);
            p.quad_to(25., 34., 20., 48.);
            p.cubic_to(14., 45., 11., 61., 4., 58.);
            p.quad_to(2., 56., 5., 53.);
            p.quad_to(19., 41., 22., 8.);
            p.close();
            p.move_to(22., 31.);
            p.quad_to(43., 32., 32., 39.);
            p.cubic_to(31., 50., 25., 50., 32., 91.);
            p.cubic_to(34., 98., 13., 100., 15., 90.);
            p.cubic_to(17., 77., 26., 56., 20., 45.);
            p.close();
            p.move_to(43., 9.);
            p.quad_to(41., 4., 62., 10.);
            p.quad_to(69., 13., 59., 17.);
            p.cubic_to(57., 22., 52., 24., 55., 27.);
            p.cubic_to(41., 31., 51., 50., 35., 54.);
            p.quad_to(30., 56., 34., 49.);
            p.cubic_to(44., 29., 48., 25., 43., 9.);
            p.close();
            mystery_bar(p, 49., 95., 26., 10.);
            p.move_to(55., 27.);
            p.line_to(68., 27.);
            p.cubic_to(62., 35., 66., 40., 64., 56.);
            p.cubic_to(63., 71., 71., 90., 68., 94.);
            p.cubic_to(66., 98., 50., 99., 51., 92.);
            p.cubic_to(51., 72., 63., 29., 55., 27.);
            p.close();
            for y in [45., 65.] {
                p.move_to(61., y - 2.);
                p.cubic_to(77., y + 2., 74., y - 13., 81., y - 9.);
                p.quad_to(93., y - 1., 90., y + 1.);
                p.cubic_to(84., y + 12., 82., y - 3., 61., y + 5.);
                p.close();
            }
        }
        '変' => {
            mystery_bar(p, 6., 93., 19., 8.);
            p.move_to(15., 25.);
            p.quad_to(15., 20., 32., 27.);
            p.quad_to(36., 32., 29., 33.);
            p.cubic_to(23., 43., 14., 43., 7., 50.);
            p.quad_to(2., 50., 4., 46.);
            p.quad_to(17., 36., 15., 25.);
            p.close();
            p.move_to(39., 8.);
            p.quad_to(37., 4., 56., 7.);
            p.quad_to(64., 10., 55., 14.);
            p.quad_to(54., 16., 55., 20.);
            p.cubic_to(46., 20., 43., 34., 36., 45.);
            p.cubic_to(28., 55., 10., 65., 9., 59.);
            p.quad_to(8., 57., 13., 55.);
            p.cubic_to(25., 48., 45., 33., 39., 23.);
            p.close();
            p.move_to(56., 20.);
            p.line_to(67., 20.);
            p.cubic_to(58., 28., 81., 49., 63., 54.);
            p.cubic_to(43., 61., 61., 46., 48., 46.);
            p.cubic_to(40., 45., 41., 40., 46., 40.);
            p.line_to(54., 41.);
            p.quad_to(61., 23., 56., 20.);
            p.close();
            p.move_to(68., 26.);
            p.cubic_to(71., 21., 73., 33., 88., 34.);
            p.cubic_to(100., 34., 94., 65., 83., 49.);
            p.cubic_to(78., 42., 78., 37., 69., 30.);
            p.close();
            // Split the crossing into two filled sweeps. Their
            // opposing diagonals leave a small triangular counter.
            p.move_to(34., 47.);
            p.cubic_to(35., 48., 46., 50., 49., 52.);
            p.quad_to(54., 56., 44., 58.);
            p.cubic_to(31., 65., 22., 79., 10., 80.);
            p.quad_to(5., 78., 11., 74.);
            p.cubic_to(27., 64., 41., 55., 30., 53.);
            p.line_to(34., 47.);
            p.close();
            p.move_to(36., 59.);
            p.cubic_to(55., 59., 54., 67., 68., 55.);
            p.quad_to(71., 51., 82., 63.);
            p.quad_to(85., 67., 77., 68.);
            p.cubic_to(67., 79., 44., 83., 29., 91.);
            p.cubic_to(18., 97., 0., 99., 4., 93.);
            p.cubic_to(8., 88., 50., 91., 63., 64.);
            p.quad_to(55., 68., 36., 63.);
            p.close();
            p.move_to(30., 68.);
            p.cubic_to(39., 58., 45., 66., 48., 71.);
            p.cubic_to(61., 83., 84., 79., 94., 80.);
            p.quad_to(98., 81., 93., 86.);
            p.cubic_to(85., 90., 95., 100., 76., 96.);
            p.cubic_to(59., 93., 60., 83., 44., 86.);
            p.cubic_to(39., 83., 39., 64., 30., 68.);
            p.close();
        }
        '気' => {
            p.move_to(20., 7.);
            p.quad_to(20., 3., 40., 10.);
            p.quad_to(44., 13., 36., 16.);
            p.quad_to(25., 39., 6., 44.);
            p.quad_to(2., 43., 11., 34.);
            p.quad_to(24., 21., 20., 7.);
            p.close();
            mystery_bar(p, 28., 90., 19., 6.);
            mystery_bar(p, 26., 82., 31., 5.);
            mystery_bar(p, 14., 83., 43., 5.);
            p.move_to(68., 44.);
            p.quad_to(83., 37., 80., 50.);
            p.cubic_to(71., 68., 85., 90., 91., 68.);
            p.quad_to(97., 59., 95., 74.);
            p.quad_to(93., 81., 98., 86.);
            p.cubic_to(95., 100., 69., 102., 68., 57.);
            p.close();
            p.move_to(41., 49.);
            p.quad_to(42., 44., 59., 55.);
            p.quad_to(62., 58., 53., 60.);
            p.cubic_to(42., 84., 18., 101., 5., 96.);
            p.quad_to(2., 94., 11., 91.);
            p.quad_to(41., 75., 41., 49.);
            p.close();
            p.move_to(12., 54.);
            p.cubic_to(15., 49., 52., 70., 57., 76.);
            p.cubic_to(67., 94., 48., 100., 45., 84.);
            p.quad_to(39., 71., 12., 57.);
            p.close();
        }
        '持' => {
            mystery_bar(p, 5., 43., 28., 6.);
            mystery_stem(p, 24., 3., 91., 7.);
            p.move_to(5., 47.);
            p.quad_to(16., 50., 44., 38.);
            p.quad_to(48., 41., 11., 66.);
            p.quad_to(7., 65., 5., 47.);
            p.close();
            p.move_to(6., 78.);
            p.quad_to(18., 80., 28., 76.);
            p.quad_to(34., 92., 15., 94.);
            p.quad_to(17., 86., 6., 83.);
            p.close();
            mystery_stem(p, 64., 3., 36., 7.);
            mystery_bar(p, 40., 90., 20., 6.);
            mystery_bar(p, 35., 97., 36., 6.);
            mystery_bar(p, 39., 97., 50., 6.);
            mystery_stem(p, 76., 41., 90., 7.);
            p.move_to(51., 78.);
            p.quad_to(68., 81., 81., 76.);
            p.quad_to(88., 93., 64., 94.);
            p.quad_to(65., 86., 51., 82.);
            p.close();
            p.move_to(40., 55.);
            p.cubic_to(51., 54., 68., 57., 59., 72.);
            p.cubic_to(41., 79., 52., 66., 40., 59.);
            p.close();
        }
        '這' => {
            // The speech radical sits above the long sweep of the
            // movement radical. Leave the lower counter open inside.
            mystery_bar(p, 40., 87., 14., 6.);
            mystery_bar(p, 32., 98., 24., 6.);
            mystery_bar(p, 39., 89., 34., 4.);
            mystery_bar(p, 39., 89., 44., 4.);
            mystery_stem(p, 45., 51., 78., 7.);
            mystery_stem(p, 82., 51., 78., 7.);
            mystery_bar(p, 40., 88., 55., 4.);
            mystery_bar(p, 43., 84., 70., 2.);
            p.move_to(8., 10.);
            p.cubic_to(10., 6., 16., 15., 27., 16.);
            p.cubic_to(41., 17., 31., 40., 19., 29.);
            p.quad_to(19., 20., 8., 14.);
            p.close();
            p.move_to(4., 44.);
            p.quad_to(16., 49., 23., 40.);
            p.cubic_to(28., 37., 39., 51., 34., 55.);
            p.quad_to(31., 56., 26., 70.);
            p.cubic_to(33., 80., 74., 84., 97., 79.);
            p.quad_to(101., 82., 93., 87.);
            p.quad_to(94., 97., 88., 95.);
            p.cubic_to(41., 91., 54., 101., 28., 79.);
            p.cubic_to(21., 76., 25., 90., 14., 97.);
            p.quad_to(10., 99., 4., 79.);
            p.cubic_to(17., 82., 20., 66., 16., 52.);
            p.quad_to(5., 55., 4., 44.);
            p.close();
        }
        '化' => {
            // Keep the two radicals separate. The right sweep joins the
            // bent stem above its foot, leaving the hook open.
            p.move_to(25., 6.);
            p.quad_to(27., 2., 43., 10.);
            p.quad_to(46., 12., 39., 16.);
            p.cubic_to(31., 34., 9., 62., 4., 59.);
            p.quad_to(1., 58., 8., 50.);
            p.quad_to(22., 28., 25., 6.);
            p.close();
            mystery_stem(p, 28., 31., 97., 8.);
            p.move_to(47., 8.);
            p.quad_to(45., 2., 65., 8.);
            p.quad_to(71., 10., 64., 16.);
            p.quad_to(58., 38., 61., 74.);
            p.cubic_to(61., 82., 78., 81., 83., 78.);
            p.quad_to(86., 75., 88., 59.);
            p.quad_to(91., 53., 92., 68.);
            p.quad_to(92., 77., 97., 82.);
            p.quad_to(98., 94., 77., 93.);
            p.cubic_to(48., 94., 46., 91., 48., 66.);
            p.quad_to(51., 27., 47., 8.);
            p.close();
            p.move_to(54., 48.);
            p.quad_to(71., 36., 77., 18.);
            p.quad_to(81., 16., 94., 31.);
            p.quad_to(95., 34., 87., 35.);
            p.quad_to(74., 45., 55., 54.);
            p.close();
        }
        '人' => {
            p.move_to(38., 12.);
            p.cubic_to(35., 3., 42., 6., 55., 7.);
            p.quad_to(66., 8., 57., 15.);
            p.cubic_to(65., 47., 74., 77., 95., 78.);
            p.quad_to(101., 80., 93., 84.);
            p.cubic_to(85., 88., 91., 103., 77., 93.);
            p.cubic_to(60., 81., 68., 59., 50., 21.);
            p.cubic_to(49., 79., 37., 72., 7., 96.);
            p.cubic_to(3., 99., 1., 95., 6., 91.);
            p.cubic_to(21., 78., 54., 41., 38., 12.);
        }
        '全' => {
            p.move_to(38., 8.);
            p.quad_to(38., 4., 44., 6.);
            p.cubic_to(56., 9., 63., 9., 58., 15.);
            p.quad_to(73., 27., 94., 29.);
            p.quad_to(99., 31., 93., 35.);
            p.cubic_to(88., 37., 94., 53., 81., 46.);
            p.cubic_to(71., 40., 62., 22., 52., 18.);
            p.cubic_to(43., 34., 29., 32., 8., 49.);
            p.quad_to(3., 51., 4., 45.);
            p.quad_to(34., 25., 38., 8.);
            p.close();
            mystery_stem(p, 48., 43., 90., 6.);
            mystery_bar(p, 20., 75., 44., 7.);
            mystery_bar(p, 17., 83., 65., 10.);
            mystery_bar(p, 5., 95., 89., 10.);
        }
        '兵' => {
            p.move_to(18., 16.);
            p.cubic_to(16., 6., 27., 17., 33., 17.);
            p.cubic_to(45., 15., 61., 16., 65., 7.);
            p.quad_to(66., 2., 79., 13.);
            p.quad_to(87., 22., 74., 20.);
            p.cubic_to(55., 28., 32., 11., 32., 32.);
            p.quad_to(29., 40., 48., 35.);
            p.line_to(47., 39.);
            p.quad_to(27., 37., 31., 64.);
            p.line_to(19., 64.);
            p.cubic_to(20., 49., 28., 25., 18., 16.);
            p.close();
            mystery_bar(p, 29., 88., 36., 9.);
            mystery_stem(p, 63., 34., 65., 6.);
            mystery_bar(p, 4., 96., 64., 11.);
            p.move_to(28., 69.);
            p.quad_to(29., 64., 48., 75.);
            p.quad_to(53., 80., 44., 80.);
            p.cubic_to(37., 89., 23., 87., 9., 97.);
            p.quad_to(2., 97., 7., 92.);
            p.quad_to(25., 80., 28., 69.);
            p.close();
            p.move_to(55., 73.);
            p.cubic_to(47., 68., 55., 67., 59., 70.);
            p.cubic_to(73., 75., 83., 72., 89., 84.);
            p.cubic_to(93., 94., 78., 105., 73., 89.);
            p.quad_to(71., 80., 55., 73.);
        }
        '類' => {
            mystery_stem(p, 30., 5., 54., 7.);
            mystery_bar(p, 5., 54., 32., 6.);
            p.move_to(7., 14.);
            p.cubic_to(6., 5., 11., 13., 20., 16.);
            p.cubic_to(29., 25., 10., 33., 13., 21.);
            p.quad_to(14., 18., 7., 14.);
            p.close();
            p.move_to(40., 12.);
            p.quad_to(40., 8., 52., 15.);
            p.quad_to(55., 21., 44., 23.);
            p.quad_to(35., 34., 36., 25.);
            p.close();
            p.move_to(23., 31.);
            p.line_to(29., 35.);
            p.quad_to(21., 56., 6., 59.);
            p.quad_to(1., 58., 6., 54.);
            p.quad_to(20., 41., 23., 31.);
            p.close();
            p.move_to(34., 34.);
            p.cubic_to(40., 40., 56., 37., 53., 49.);
            p.cubic_to(50., 56., 42., 53., 41., 48.);
            p.quad_to(40., 40., 33., 39.);
            p.close();
            mystery_bar(p, 5., 53., 66., 7.);
            p.move_to(22., 56.);
            p.quad_to(21., 53., 37., 57.);
            p.quad_to(41., 58., 34., 64.);
            p.cubic_to(31., 78., 47., 69., 51., 82.);
            p.quad_to(54., 94., 41., 91.);
            p.cubic_to(36., 89., 41., 76., 30., 76.);
            p.quad_to(24., 94., 7., 97.);
            p.quad_to(1., 95., 6., 92.);
            p.quad_to(30., 76., 22., 56.);
            p.close();
            mystery_bar(p, 51., 96., 15., 7.);
            mystery_stem(p, 60., 21., 77., 7.);
            mystery_stem(p, 84., 22., 77., 7.);
            for y in [28., 42., 56., 70.] {
                mystery_bar(p, 58., 90., y, 4.);
            }
            p.move_to(67., 14.);
            p.line_to(80., 16.);
            p.line_to(69., 29.);
            p.line_to(64., 29.);
            p.close();
            p.move_to(63., 72.);
            p.quad_to(76., 77., 76., 83.);
            p.cubic_to(63., 83., 65., 92., 43., 97.);
            p.quad_to(39., 95., 45., 91.);
            p.quad_to(61., 81., 63., 72.);
            p.close();
            p.move_to(75., 79.);
            p.cubic_to(66., 70., 81., 80., 91., 82.);
            p.cubic_to(101., 86., 94., 103., 83., 96.);
            p.quad_to(83., 83., 75., 79.);
        }
        '計' => {
            for (left, right, y) in [
                (9., 42., 15.),
                (4., 50., 26.),
                (8., 43., 38.),
                (8., 44., 49.),
            ] {
                mystery_bar(p, left, right, y, 7.);
            }
            mystery_stem(p, 15., 56., 97., 7.);
            mystery_stem(p, 35., 58., 96., 7.);
            mystery_bar(p, 10., 45., 62., 7.);
            mystery_bar(p, 13., 38., 86., 3.);
            mystery_bar(p, 41., 95., 40., 11.);
            mystery_stem(p, 65., 5., 97., 8.);
        }
        '画' => {
            p.move_to(4., 14.);
            p.cubic_to(5., 11., 9., 16., 19., 14.);
            p.cubic_to(50., 8., 56., 21., 75., 14.);
            p.quad_to(81., 5., 83., 5.);
            p.quad_to(98., 15., 96., 18.);
            p.cubic_to(87., 31., 65., 19., 55., 20.);
            p.cubic_to(52., 27., 55., 30., 59., 28.);
            p.quad_to(65., 21., 67., 23.);
            p.quad_to(78., 30., 75., 33.);
            p.cubic_to(68., 46., 72., 64., 73., 74.);
            p.quad_to(75., 81., 63., 80.);
            p.quad_to(59., 80., 59., 75.);
            p.quad_to(45., 72., 40., 75.);
            p.quad_to(40., 82., 29., 80.);
            p.cubic_to(23., 80., 31., 49., 29., 34.);
            p.cubic_to(29., 28., 23., 24., 26., 23.);
            p.cubic_to(30., 21., 51., 39., 44., 21.);
            p.cubic_to(43., 15., 22., 21., 9., 21.);
            p.quad_to(5., 22., 4., 14.);
            p.close();
            // Counter-clockwise loops keep all four apertures open
            // under the winding fill, even in condensed columns.
            for x in [41., 58.] {
                for (y, h) in [(33., 14.), (51., 19.)] {
                    p.move_to(x, y);
                    p.cubic_to(x - 5., y, x - 6., y + h, x - 3., y + h);
                    p.quad_to(x, y + h - 1., x + 2., y + h);
                    p.cubic_to(x + 7., y + h, x + 7., y, x, y);
                    p.close();
                }
            }
            for x in [16., 82.] {
                mystery_stem(p, x, 28., 97., 8.);
            }
            p.move_to(16., 86.);
            p.cubic_to(46., 72., 60., 96., 81., 83.);
            p.line_to(81., 88.);
            p.cubic_to(60., 102., 47., 78., 16., 93.);
            p.close();
        }
        '開' => {
            for x in [7., 49.] {
                p.move_to(x, 9.);
                p.cubic_to(x - 1., -1., x + 18., 18., x + 27., 10.);
                p.quad_to(x + 32., 4., x + 34., 6.);
                p.quad_to(x + 48., 15., x + 40., 19.);
                p.quad_to(x + 38., 27., x + 41., 37.);
                p.cubic_to(x + 42., 43., x + 25., 44., x + 26., 39.);
                p.cubic_to(x + 15., 37., x + 11., 38., x + 9., 42.);
                p.quad_to(x, 44., x + 1., 37.);
                p.quad_to(x + 6., 26., x, 9.);
                p.close();
                for y in [16., 27.] {
                    p.move_to(x + 15., y + 6.);
                    p.line_to(x + 22., y + 7.);
                    p.quad_to(x + 29., y + 9., x + 27., y + 1.);
                    p.cubic_to(x + 20., y, x + 13., y - 2., x + 15., y + 6.);
                    p.close();
                }
            }
            p.move_to(10., 34.);
            p.line_to(23., 34.);
            p.cubic_to(12., 43., 22., 65., 23., 91.);
            p.cubic_to(24., 98., 5., 99., 8., 91.);
            p.quad_to(15., 48., 10., 34.);
            p.close();
            // The inner edge curves away from the tips of both crossbars.
            p.move_to(76., 36.);
            p.line_to(89., 35.);
            p.cubic_to(87., 62., 92., 84., 91., 89.);
            p.quad_to(91., 93., 78., 97.);
            p.quad_to(73., 98., 74., 91.);
            p.cubic_to(76., 83., 62., 88., 62., 82.);
            p.quad_to(62., 79., 75., 80.);
            p.cubic_to(82., 63., 88., 37., 76., 36.);
            p.close();
            p.move_to(24., 46.);
            p.cubic_to(23., 41., 48., 51., 59., 45.);
            p.quad_to(65., 38., 67., 40.);
            p.cubic_to(74., 45., 80., 50., 70., 52.);
            p.cubic_to(59., 50., 54., 52., 48., 51.);
            p.cubic_to(42., 50., 40., 49., 32., 51.);
            p.quad_to(25., 54., 24., 46.);
            p.close();
            p.move_to(22., 62.);
            p.cubic_to(22., 57., 30., 64., 36., 61.);
            p.quad_to(42., 59., 62., 61.);
            p.cubic_to(69., 50., 68., 51., 78., 62.);
            p.quad_to(81., 66., 70., 68.);
            p.cubic_to(63., 65., 49., 66., 36., 67.);
            p.quad_to(22., 70., 22., 62.);
            p.close();
            p.move_to(31., 48.);
            p.line_to(49., 48.);
            p.cubic_to(43., 51., 49., 61., 43., 69.);
            p.cubic_to(38., 77., 40., 85., 24., 89.);
            p.quad_to(20., 89., 23., 85.);
            p.cubic_to(31., 78., 43., 67., 34., 67.);
            p.line_to(34., 62.);
            p.quad_to(42., 55., 31., 48.);
            p.close();
            p.move_to(53., 49.);
            p.line_to(64., 49.);
            p.cubic_to(56., 54., 67., 60., 62., 66.);
            p.cubic_to(58., 72., 69., 84., 62., 88.);
            p.cubic_to(42., 94., 54., 78., 54., 70.);
            p.quad_to(51., 67., 53., 61.);
            p.quad_to(55., 54., 53., 49.);
            p.close();
        }
        '始' => {
            mystery_bar(p, 4., 44., 29., 5.);
            p.move_to(16., 8.);
            p.quad_to(14., 3., 32., 9.);
            p.quad_to(34., 10., 29., 16.);
            p.line_to(18., 62.);
            p.cubic_to(54., 61., 45., 99., 34., 85.);
            p.quad_to(27., 68., 13., 73.);
            p.quad_to(2., 75., 6., 63.);
            p.quad_to(18., 31., 16., 8.);
            p.close();
            p.move_to(34., 29.);
            p.line_to(45., 30.);
            p.cubic_to(42., 54., 21., 96., 7., 97.);
            p.quad_to(1., 97., 6., 92.);
            p.quad_to(28., 75., 34., 29.);
            p.close();
            p.move_to(56., 8.);
            p.quad_to(56., 2., 76., 12.);
            p.quad_to(79., 14., 73., 17.);
            p.quad_to(69., 27., 55., 38.);
            p.line_to(83., 35.);
            p.cubic_to(80., 29., 68., 23., 74., 21.);
            p.cubic_to(80., 20., 99., 34., 96., 44.);
            p.quad_to(92., 55., 82., 50.);
            p.line_to(82., 41.);
            p.cubic_to(70., 38., 56., 55., 46., 49.);
            p.quad_to(37., 36., 45., 36.);
            p.quad_to(57., 24., 56., 8.);
            p.close();
            for x in [53., 81.] {
                mystery_stem(p, x, 52., 97., 8.);
            }
            mystery_bar(p, 50., 91., 58., 6.);
            mystery_bar(p, 51., 85., 86., 3.);
        }
        _ => return false,
    }
    true
}

#[test]
fn mystery_crossbars_keep_gaps_and_solid_junctions() {
    for (ch, ink, gap) in [
        ('穴', [(50, 22), (31, 54)], [(50, 32), (51, 76)]),
        ('入', [(38, 42), (73, 74)], [(52, 74), (19, 44)]),
        ('私', [(26, 69), (62, 32)], [(63, 66), (14, 48)]),
        ('作', [(61, 45), (71, 65)], [(75, 36), (74, 55)]),
        ('変', [(44, 19), (60, 19)], [(52, 36), (31, 84)]),
    ] {
        let mut path = PathBuilder::new();
        assert!(mystery_kanji(&mut path, ch));
        let mut pixmap = tiny_skia::Pixmap::new(100, 100).unwrap();
        pixmap.fill_path(
            &path.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        for (points, expected) in [(ink, 255), (gap, 0)] {
            for (x, y) in points {
                assert_eq!(
                    pixmap.pixel(x, y).unwrap().alpha(),
                    expected,
                    "{ch} {x},{y}"
                );
            }
        }
    }
}

#[test]
fn mystery_bent_stem_leaves_the_hook_open() {
    let mut p = PathBuilder::new();
    assert!(mystery_kanji(&mut p, '化'));
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &p.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    for (x, y, alpha) in [
        (28, 70, 255),
        (41, 70, 0),
        (55, 70, 255),
        (71, 70, 0),
        (71, 85, 255),
    ] {
        assert_eq!(image.pixel(x, y).unwrap().alpha(), alpha);
    }
}

#[test]
fn mystery_sweeps_leave_space_between_the_legs() {
    for ch in ['人', '兵'] {
        let mut p = PathBuilder::new();
        assert!(mystery_kana(&mut p, ch, 10., 100., 1.));
        let mut image = tiny_skia::Pixmap::new(100, 120).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        assert_eq!(image.pixel(50, 100).unwrap().alpha(), 0);
        for x in [12, 82] {
            assert_eq!(image.pixel(x, 100).unwrap().alpha(), 255);
        }
    }
}

#[test]
fn mystery_framed_kanji_preserves_four_counters() {
    let mut p = PathBuilder::new();
    assert!(!mystery_kanji(&mut p, '木'));
    assert!(mystery_kanji(&mut p, '画'));
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &p.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    for y in [40, 60] {
        for x in [42, 59] {
            assert_eq!(image.pixel(x, y).unwrap().alpha(), 0);
        }
        assert_eq!(image.pixel(50, y).unwrap().alpha(), 255);
    }
    assert_eq!(image.pixel(50, 49).unwrap().alpha(), 255);
    let mut gate = PathBuilder::new();
    assert!(mystery_kanji(&mut gate, '開'));
    image.fill(tiny_skia::Color::TRANSPARENT);
    image.fill_path(
        &gate.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    assert_eq!(image.pixel(80, 50).unwrap().alpha(), 0);
    assert_eq!(image.pixel(85, 50).unwrap().alpha(), 255);
    for x in [28, 70] {
        for y in [19, 30] {
            assert_eq!(image.pixel(x, y).unwrap().alpha(), 0);
        }
        assert_eq!(image.pixel(x, 25).unwrap().alpha(), 255);
    }
}

// Rounded display kana have broad entry strokes and thin returns.
// Build in a square em, then stretch about the vertical column axis.
// The advance and tracking still come from the surrounding run.
fn mystery_kana(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'か' | 'が' => {
            // The left entry folds back into the diagonal. The bowl
            // stays open at the bottom even on narrow columns.
            p.move_to(26., 14.);
            p.cubic_to(23., 9., 39., 10., 43., 16.);
            p.cubic_to(50., 25., 41., 29., 39., 36.);
            p.cubic_to(62., 31., 67., 41., 60., 68.);
            p.cubic_to(56., 85., 51., 92., 38., 90.);
            p.cubic_to(30., 88., 39., 84., 37., 82.);
            p.cubic_to(15., 66., 40., 79., 44., 73.);
            p.cubic_to(65., 61., 45., 22., 34., 53.);
            p.cubic_to(27., 72., 26., 95., 14., 89.);
            p.cubic_to(1., 84., 20., 68., 27., 48.);
            p.cubic_to(29., 40., 18., 57., 15., 52.);
            p.cubic_to(11., 48., 5., 41., 10., 36.);
            p.cubic_to(14., 33., 14., 43., 26., 38.);
            p.cubic_to(34., 37., 30., 17., 29., 17.);
            p.line_to(26., 14.);
            p.close();
            // A separate right stroke bends inward above its tip.
            p.move_to(71., 31.);
            p.cubic_to(62., 26., 87., 31., 94., 46.);
            p.cubic_to(101., 64., 82., 72., 82., 62.);
            p.cubic_to(85., 55., 57., 61., 80., 52.);
            p.cubic_to(86., 40., 80., 36., 71., 31.);
            p.close();
            if ch == 'が' {
                for (x, y) in [(70., 19.), (77., 10.)] {
                    p.move_to(x, y + 2.);
                    p.cubic_to(x - 2., y - 3., x + 19., y + 2., x + 14., y + 10.);
                    p.quad_to(x + 9., y + 14., x + 7., y + 6.);
                    p.quad_to(x - 1., y + 5., x, y + 2.);
                    p.close();
                }
            }
        }
        'も' => {
            // A short hooked entry and two flared cross strokes feed
            // the long bowl. Wind the small left counter in reverse.
            p.move_to(35., 10.);
            p.cubic_to(31., 4., 46., 3., 52., 9.);
            p.cubic_to(62., 19., 47., 29., 54., 31.);
            p.cubic_to(67., 34., 62., 49., 50., 45.);
            p.cubic_to(44., 42., 38., 57., 42., 58.);
            p.cubic_to(46., 59., 53., 50., 61., 56.);
            p.cubic_to(69., 64., 58., 70., 49., 66.);
            p.cubic_to(40., 62., 37., 62., 40., 75.);
            p.cubic_to(45., 101., 70., 88., 71., 69.);
            p.cubic_to(73., 49., 59., 48., 62., 43.);
            p.cubic_to(65., 39., 85., 55., 84., 69.);
            p.cubic_to(84., 103., 27., 106., 31., 70.);
            p.cubic_to(33., 57., 20., 61., 21., 51.);
            p.cubic_to(22., 44., 37., 44., 37., 37.);
            p.cubic_to(37., 34., 25., 31., 27., 23.);
            p.cubic_to(29., 18., 34., 33., 42., 30.);
            p.cubic_to(46., 29., 42., 22., 42., 16.);
            p.quad_to(42., 10., 35., 10.);
            p.close();
            p.move_to(37., 45.);
            p.cubic_to(24., 48., 32., 56., 35., 51.);
            p.quad_to(37., 48., 37., 45.);
        }
        'き' => {
            p.move_to(28., 13.);
            p.cubic_to(28., 3., 51., 2., 51., 12.);
            p.cubic_to(51., 30., 59., 12., 68., 15.);
            p.quad_to(76., 18., 69., 27.);
            p.cubic_to(86., 23., 87., 39., 74., 41.);
            p.cubic_to(66., 42., 66., 43., 66., 51.);
            p.cubic_to(66., 57., 80., 52., 81., 66.);
            p.cubic_to(81., 76., 74., 78., 66., 70.);
            p.cubic_to(50., 54., 33., 52., 30., 72.);
            p.cubic_to(28., 83., 43., 83., 54., 78.);
            p.cubic_to(72., 71., 74., 91., 60., 92.);
            p.cubic_to(38., 95., 19., 89., 21., 70.);
            p.cubic_to(22., 56., 39., 48., 63., 56.);
            p.cubic_to(52., 39., 33., 45., 23., 43.);
            p.cubic_to(17., 42., 20., 31., 23., 34.);
            p.quad_to(28., 40., 50., 37.);
            p.cubic_to(43., 27., 24., 37., 23., 24.);
            p.cubic_to(23., 18., 28., 27., 42., 25.);
            p.cubic_to(47., 24., 41., 15., 38., 15.);
            p.quad_to(28., 15., 28., 13.);
            p.close();
            p.move_to(58., 28.);
            p.cubic_to(53., 33., 62., 39., 69., 35.);
            p.quad_to(64., 33., 58., 28.);
        }
        'ゾ' => {
            p.move_to(12., 26.);
            p.cubic_to(8., 22., 13., 20., 17., 23.);
            p.cubic_to(30., 32., 36., 29., 36., 47.);
            p.cubic_to(36., 60., 20., 58., 22., 44.);
            p.quad_to(24., 38., 12., 26.);
            p.close();
            p.move_to(61., 21.);
            p.cubic_to(55., 17., 70., 10., 84., 28.);
            p.quad_to(87., 31., 81., 34.);
            p.cubic_to(73., 65., 44., 87., 19., 95.);
            p.cubic_to(13., 96., 18., 91., 24., 87.);
            p.cubic_to(54., 68., 70., 62., 64., 25.);
            p.quad_to(64., 22., 61., 21.);
            p.close();
            // Voicing strokes rise above the nominal top of the cell.
            for (x, y) in [(72., 12.), (79., 3.)] {
                p.move_to(x, y);
                p.cubic_to(x - 3., y - 10., x + 23., y - 2., x + 19., y + 9.);
                p.quad_to(x + 16., y + 17., x + 10., y + 9.);
                p.quad_to(x + 7., y + 5., x, y);
                p.close();
            }
        }
        'フ' => {
            p.move_to(13., 20.);
            p.quad_to(15., 15., 18., 20.);
            p.cubic_to(19., 24., 23., 23., 69., 19.);
            p.cubic_to(76., 18., 76., 10., 89., 26.);
            p.quad_to(92., 31., 85., 33.);
            p.cubic_to(69., 67., 41., 86., 18., 92.);
            p.cubic_to(13., 93., 15., 89., 20., 87.);
            p.quad_to(39., 75., 69., 45.);
            p.cubic_to(78., 36., 74., 28., 69., 28.);
            p.cubic_to(53., 28., 46., 20., 31., 35.);
            p.quad_to(24., 42., 21., 35.);
            p.quad_to(11., 25., 13., 20.);
        }
        'ァ' => {
            p.move_to(27., 24.);
            p.quad_to(26., 18., 32., 23.);
            p.cubic_to(34., 26., 41., 24., 77., 22.);
            p.cubic_to(83., 21., 85., 17., 93., 31.);
            p.quad_to(96., 38., 86., 37.);
            p.cubic_to(79., 43., 68., 44., 65., 50.);
            p.cubic_to(58., 64., 59., 82., 34., 87.);
            p.quad_to(28., 87., 35., 81.);
            p.cubic_to(48., 70., 57., 56., 53., 43.);
            p.cubic_to(43., 41., 52., 32., 61., 38.);
            p.cubic_to(69., 46., 82., 30., 76., 30.);
            p.cubic_to(54., 26., 54., 31., 41., 36.);
            p.cubic_to(36., 44., 29., 35., 27., 24.);
        }
        'ー' => {
            p.move_to(37., 14.);
            p.cubic_to(28., 8., 44., 3., 61., 15.);
            p.cubic_to(67., 19., 60., 23., 60., 25.);
            p.quad_to(56., 64., 57., 79.);
            p.cubic_to(59., 87., 47., 102., 45., 86.);
            p.cubic_to(41., 62., 53., 72., 42., 20.);
            p.quad_to(42., 15., 37., 14.);
        }
        'ア' => {
            p.move_to(9., 15.);
            p.cubic_to(11., 10., 8., 22., 27., 19.);
            p.quad_to(56., 18., 74., 15.);
            p.cubic_to(84., 8., 100., 33., 87., 33.);
            p.cubic_to(77., 31., 65., 43., 55., 46.);
            p.cubic_to(49., 46., 79., 25., 65., 24.);
            p.cubic_to(51., 21., 30., 26., 24., 34.);
            p.cubic_to(18., 42., 7., 24., 9., 15.);
            p.close();
            p.move_to(38., 38.);
            p.cubic_to(29., 29., 45., 31., 56., 39.);
            p.cubic_to(62., 45., 50., 43., 49., 54.);
            p.cubic_to(45., 76., 29., 92., 16., 95.);
            p.cubic_to(6., 96., 29., 82., 35., 65.);
            p.quad_to(45., 45., 38., 38.);
        }
        'セ' => {
            p.move_to(28., 15.);
            p.cubic_to(20., 9., 42., 5., 50., 19.);
            p.cubic_to(54., 24., 41., 33., 46., 37.);
            p.cubic_to(55., 39., 63., 34., 70., 28.);
            p.cubic_to(78., 23., 96., 41., 82., 45.);
            p.cubic_to(74., 47., 61., 61., 55., 58.);
            p.cubic_to(51., 55., 79., 37., 61., 40.);
            p.cubic_to(48., 41., 36., 51., 39., 68.);
            p.cubic_to(41., 83., 61., 77., 72., 74.);
            p.cubic_to(89., 72., 96., 89., 73., 87.);
            p.cubic_to(42., 89., 27., 86., 33., 55.);
            p.cubic_to(33., 42., 19., 57., 16., 58.);
            p.cubic_to(7., 61., 0., 39., 10., 43.);
            p.cubic_to(21., 44., 34., 43., 35., 36.);
            p.quad_to(37., 17., 28., 15.);
        }
        'タ' | 'ダ' => {
            // Leave the upper right corner clear for the voicing marks.
            let right = if ch == 'ダ' { 84. } else { 87. };
            p.move_to(38., 12.);
            p.cubic_to(31., 9., 46., 1., 57., 11.);
            p.cubic_to(66., 20., 52., 25., 57., 24.);
            p.quad_to(66., 20., right - 18., 20.);
            p.cubic_to(right - 10., 12., right + 7., 30., right - 5., 35.);
            p.cubic_to(right - 10., 43., 63., 49., 71., 57.);
            p.cubic_to(85., 70., 63., 87., 61., 65.);
            p.cubic_to(42., 76., 39., 84., 10., 94.);
            p.quad_to(3., 94., 9., 90.);
            p.quad_to(45., 72., 53., 53.);
            p.quad_to(54., 51., 41., 45.);
            p.cubic_to(37., 41., 19., 66., 15., 62.);
            p.cubic_to(11., 60., 25., 54., 38., 26.);
            p.quad_to(45., 13., 38., 12.);
            p.close();
            p.move_to(43., 41.);
            p.cubic_to(52., 42., 60., 59., 69., 30.);
            p.quad_to(70., 25., 57., 31.);
            p.cubic_to(51., 35., 54., 26., 47., 31.);
            p.quad_to(41., 36., 43., 41.);
            p.close();
            if ch == 'ダ' {
                for (x, y) in [(71., 12.), (78., 3.)] {
                    p.move_to(x, y);
                    p.cubic_to(x - 1., y - 4., x + 6., y, x + 12., y);
                    p.cubic_to(x + 24., y + 2., x + 19., y + 19., x + 11., y + 12.);
                    p.quad_to(x + 7., y + 5., x, y);
                    p.close();
                }
            }
        }
        'ワ' => {
            p.move_to(14., 19.);
            p.cubic_to(9., 14., 17., 12., 24., 16.);
            p.cubic_to(38., 24., 56., 16., 70., 16.);
            p.cubic_to(79., 9., 80., 19., 88., 25.);
            p.quad_to(90., 28., 84., 31.);
            p.cubic_to(76., 61., 66., 81., 27., 93.);
            p.quad_to(21., 94., 25., 89.);
            p.cubic_to(48., 74., 85., 47., 66., 30.);
            p.cubic_to(56., 20., 48., 30., 35., 27.);
            p.cubic_to(20., 22., 40., 48., 31., 57.);
            p.cubic_to(22., 65., 14., 52., 20., 38.);
            p.cubic_to(23., 32., 18., 30., 18., 24.);
            p.quad_to(18., 20., 14., 19.);
        }
        'シ' => {
            for (x, y) in [(23., 15.), (11., 34.)] {
                p.move_to(x, y);
                p.cubic_to(x, y - 6., x + 7., y + 1., x + 20., y);
                p.cubic_to(x + 30., y, x + 37., y + 21., x + 24., y + 21.);
                p.cubic_to(x + 15., y + 20., x + 18., y + 13., x + 15., y + 10.);
                p.quad_to(x + 14., y + 7., x + 1., y + 2.);
                p.close();
            }
            p.move_to(16., 70.);
            p.cubic_to(20., 66., 19., 74., 29., 72.);
            p.cubic_to(66., 69., 73., 43., 92., 24.);
            p.quad_to(98., 21., 95., 28.);
            p.quad_to(77., 65., 36., 87.);
            p.cubic_to(28., 97., 12., 81., 16., 70.);
        }
        'カ' => {
            p.move_to(16., 30.);
            p.cubic_to(20., 25., 17., 34., 30., 33.);
            p.cubic_to(39., 34., 43., 38., 47., 24.);
            p.quad_to(48., 17., 40., 14.);
            p.cubic_to(33., 8., 50., 5., 60., 14.);
            p.cubic_to(69., 22., 55., 28., 54., 32.);
            p.cubic_to(59., 33., 66., 28., 72., 31.);
            p.cubic_to(81., 19., 84., 36., 90., 39.);
            p.quad_to(91., 41., 86., 45.);
            p.cubic_to(82., 63., 75., 95., 59., 90.);
            p.quad_to(50., 89., 56., 79.);
            p.line_to(43., 72.);
            p.quad_to(39., 69., 44., 68.);
            p.line_to(61., 72.);
            p.cubic_to(66., 73., 81., 60., 72., 38.);
            p.cubic_to(70., 35., 56., 34., 55., 40.);
            p.cubic_to(50., 64., 21., 91., 7., 93.);
            p.quad_to(4., 92., 7., 89.);
            p.cubic_to(31., 69., 57., 28., 31., 43.);
            p.cubic_to(23., 56., 12., 38., 16., 30.);
        }
        'ラ' => {
            p.move_to(23., 15.);
            p.cubic_to(23., 8., 27., 17., 40., 16.);
            p.cubic_to(49., 22., 66., 5., 73., 15.);
            p.cubic_to(79., 30., 49., 23., 35., 27.);
            p.quad_to(25., 28., 23., 15.);
            p.close();
            p.move_to(13., 34.);
            p.cubic_to(15., 28., 16., 39., 29., 36.);
            p.cubic_to(43., 32., 58., 37., 69., 31.);
            p.cubic_to(78., 26., 81., 37., 88., 40.);
            p.quad_to(93., 44., 84., 47.);
            p.quad_to(65., 83., 20., 96.);
            p.quad_to(16., 96., 19., 92.);
            p.cubic_to(45., 77., 81., 54., 65., 41.);
            p.cubic_to(55., 35., 38., 43., 26., 50.);
            p.quad_to(20., 52., 13., 38.);
        }
        'の' => {
            p.move_to(36., 76.);
            p.cubic_to(20., 90., 8., 84., 9., 58.);
            p.cubic_to(9., 36., 28., 15., 55., 16.);
            p.cubic_to(78., 16., 94., 29., 94., 52.);
            p.cubic_to(94., 77., 73., 90., 46., 87.);
            p.quad_to(39., 85., 48., 82.);
            p.cubic_to(68., 77., 78., 76., 79., 51.);
            p.cubic_to(79., 15., 44., 16., 53., 30.);
            p.quad_to(64., 45., 36., 76.);
            p.close();
            p.move_to(46., 34.);
            p.cubic_to(49., 11., 24., 31., 20., 54.);
            p.cubic_to(16., 83., 43., 62., 44., 52.);
            p.quad_to(45., 36., 46., 34.);
        }
        '"' => {
            // Two upright tapered marks, even when set as a separate column.
            for x in [42.5, 57.5] {
                p.move_to(x - 6., 16.);
                p.cubic_to(x - 8., 7., x + 8., 7., x + 6., 16.);
                p.quad_to(x + 2., 28., x + 3., 36.);
                p.cubic_to(x + 3., 39., x - 3., 39., x - 3., 36.);
                p.quad_to(x - 3., 24., x - 6., 16.);
                p.close();
            }
        }
        'こ' => {
            p.move_to(24., 19.);
            p.cubic_to(22., 10., 28., 21., 57., 16.);
            p.cubic_to(79., 12., 81., 26., 71., 31.);
            p.cubic_to(64., 34., 62., 24., 55., 30.);
            p.cubic_to(43., 42., 36., 38., 45., 30.);
            p.cubic_to(55., 19., 28., 33., 24., 19.);
            p.close();
            p.move_to(25., 51.);
            p.cubic_to(33., 47., 22., 59., 22., 64.);
            p.cubic_to(22., 82., 54., 79., 69., 73.);
            p.cubic_to(83., 68., 91., 85., 74., 87.);
            p.cubic_to(31., 93., 0., 74., 25., 51.);
        }
        'に' => {
            p.move_to(18., 17.);
            p.cubic_to(16., 9., 30., 16., 31., 29.);
            p.cubic_to(31., 34., 13., 60., 21., 71.);
            p.cubic_to(25., 72., 28., 38., 33., 43.);
            p.cubic_to(35., 45., 28., 61., 31., 78.);
            p.cubic_to(33., 96., 11., 86., 12., 58.);
            p.cubic_to(12., 38., 22., 25., 18., 17.);
            p.close();
            p.move_to(43., 23.);
            p.cubic_to(38., 18., 44., 19., 50., 21.);
            p.cubic_to(68., 24., 62., 17., 73., 19.);
            p.cubic_to(87., 23., 89., 36., 73., 33.);
            p.cubic_to(66., 31., 58., 42., 57., 37.);
            p.cubic_to(56., 33., 68., 29., 57., 28.);
            p.quad_to(46., 28., 43., 23.);
            p.close();
            p.move_to(37., 60.);
            p.cubic_to(39., 49., 46., 52., 44., 60.);
            p.cubic_to(41., 84., 66., 75., 77., 70.);
            p.cubic_to(92., 65., 97., 81., 79., 83.);
            p.cubic_to(46., 87., 35., 80., 37., 60.);
        }
        'な' => {
            p.move_to(31., 10.);
            p.cubic_to(28., 1., 51., 4., 50., 15.);
            p.cubic_to(49., 25., 55., 13., 61., 22.);
            p.cubic_to(69., 34., 46., 33., 42., 37.);
            p.cubic_to(30., 45., 33., 80., 15., 73.);
            p.cubic_to(1., 65., 27., 51., 26., 39.);
            p.cubic_to(25., 31., 8., 35., 13., 23.);
            p.cubic_to(15., 20., 22., 31., 28., 28.);
            p.quad_to(36., 15., 31., 10.);
            p.close();
            p.move_to(42., 28.);
            p.cubic_to(50., 30., 56., 27., 51., 23.);
            p.quad_to(45., 19., 42., 28.);
            p.close();
            p.move_to(65., 31.);
            p.cubic_to(58., 22., 95., 30., 89., 46.);
            p.cubic_to(85., 58., 68., 35., 64., 47.);
            p.quad_to(61., 56., 64., 67.);
            p.cubic_to(93., 71., 85., 104., 66., 79.);
            p.cubic_to(39., 111., 5., 71., 47., 65.);
            p.cubic_to(62., 64., 50., 34., 72., 38.);
            p.quad_to(74., 33., 65., 31.);
            p.close();
            p.move_to(53., 74.);
            p.cubic_to(51., 68., 32., 73., 33., 79.);
            p.cubic_to(34., 89., 50., 82., 53., 74.);
        }
        'り' => {
            p.move_to(27., 11.);
            p.cubic_to(24., 6., 29., 4., 32., 9.);
            p.cubic_to(37., 15., 44., 13., 44., 21.);
            p.cubic_to(44., 28., 30., 33., 30., 51.);
            p.cubic_to(30., 58., 33., 57., 35., 50.);
            p.cubic_to(42., 27., 52., 12., 62., 12.);
            p.cubic_to(73., 11., 77., 29., 77., 47.);
            p.cubic_to(77., 76., 62., 88., 35., 96.);
            p.cubic_to(31., 97., 29., 94., 35., 91.);
            p.cubic_to(57., 81., 68., 79., 63., 48.);
            p.cubic_to(60., 39., 68., 18., 60., 19.);
            p.cubic_to(52., 20., 38., 44., 43., 59.);
            p.cubic_to(46., 69., 31., 76., 26., 63.);
            p.cubic_to(22., 53., 26., 32., 28., 21.);
            p.quad_to(29., 15., 27., 11.);
        }
        'え' => {
            p.move_to(34., 7.);
            p.cubic_to(34., 2., 37., 2., 39., 7.);
            p.cubic_to(43., 17., 54., 10., 60., 12.);
            p.cubic_to(69., 15., 67., 30., 59., 27.);
            p.cubic_to(53., 21., 51., 26., 41., 29.);
            p.cubic_to(32., 30., 40., 25., 43., 24.);
            p.cubic_to(51., 20., 35., 19., 34., 7.);
            p.close();
            p.move_to(20., 37.);
            p.cubic_to(24., 31., 22., 40., 31., 37.);
            p.cubic_to(56., 32., 58., 23., 67., 34.);
            p.cubic_to(75., 45., 65., 43., 50., 56.);
            p.cubic_to(34., 69., 55., 59., 57., 63.);
            p.cubic_to(63., 68., 45., 81., 56., 81.);
            p.cubic_to(71., 83., 72., 73., 81., 74.);
            p.cubic_to(91., 75., 92., 89., 81., 90.);
            p.cubic_to(48., 93., 43., 88., 45., 72.);
            p.cubic_to(46., 62., 38., 74., 34., 80.);
            p.cubic_to(26., 96., 11., 92., 14., 80.);
            p.cubic_to(16., 72., 21., 77., 40., 59.);
            p.cubic_to(52., 47., 59., 39., 52., 37.);
            p.cubic_to(45., 34., 36., 55., 29., 53.);
            p.quad_to(16., 50., 20., 37.);
        }
        'ら' => {
            p.move_to(32., 10.);
            p.cubic_to(30., 4., 35., 5., 37., 9.);
            p.cubic_to(40., 17., 46., 14., 54., 14.);
            p.cubic_to(69., 14., 68., 35., 54., 29.);
            p.cubic_to(40., 24., 34., 45., 30., 55.);
            p.cubic_to(40., 54., 74., 37., 83., 60.);
            p.cubic_to(93., 89., 58., 93., 36., 91.);
            p.cubic_to(31., 91., 34., 87., 38., 87.);
            p.cubic_to(70., 83., 75., 78., 68., 61.);
            p.cubic_to(64., 53., 37., 52., 34., 69.);
            p.cubic_to(32., 85., 10., 74., 21., 60.);
            p.cubic_to(29., 51., 23., 37., 35., 30.);
            p.cubic_to(54., 19., 37., 25., 32., 10.);
        }
        'れ' | 'わ' => {
            p.move_to(26., 11.);
            p.cubic_to(24., 5., 43., 4., 46., 14.);
            p.cubic_to(49., 21., 37., 27., 45., 30.);
            p.cubic_to(55., 34., 42., 39., 41., 44.);
            if ch == 'わ' {
                p.cubic_to(36., 51., 51., 36., 66., 38.);
                p.cubic_to(99., 41., 108., 89., 48., 90.);
                p.cubic_to(34., 87., 78., 85., 79., 65.);
                p.cubic_to(80., 36., 39., 41., 39., 65.);
            } else {
                p.cubic_to(39., 57., 55., 37., 70., 32.);
                p.cubic_to(85., 27., 79., 47., 72., 57.);
                p.cubic_to(65., 67., 65., 71., 77., 78.);
                p.cubic_to(92., 87., 95., 59., 99., 66.);
                p.cubic_to(100., 76., 90., 92., 72., 89.);
                p.cubic_to(53., 85., 63., 60., 66., 45.);
                p.cubic_to(68., 34., 39., 57., 39., 65.);
            }
            p.cubic_to(39., 72., 45., 92., 32., 93.);
            p.cubic_to(22., 93., 28., 81., 19., 75.);
            p.cubic_to(16., 87., 2., 85., 6., 72.);
            p.cubic_to(9., 62., 35., 56., 31., 42.);
            p.cubic_to(29., 36., 24., 52., 17., 50.);
            p.cubic_to(12., 49., 13., 43., 9., 38.);
            p.cubic_to(6., 33., 10., 32., 14., 35.);
            p.cubic_to(29., 39., 35., 33., 35., 22.);
            p.quad_to(34., 14., 26., 11.);
            p.close();
            // Reverse the winding for the opening below the crossing.
            p.move_to(23., 72.);
            p.cubic_to(33., 78., 34., 74., 33., 65.);
            p.cubic_to(31., 55., 17., 66., 23., 72.);
        }
        'て' => {
            p.move_to(7., 26.);
            p.cubic_to(9., 20., 16., 31., 21., 28.);
            p.cubic_to(36., 21., 55., 16., 74., 15.);
            p.cubic_to(82., 15., 83., 11., 87., 17.);
            p.cubic_to(94., 27., 86., 28., 77., 29.);
            p.cubic_to(51., 33., 43., 42., 43., 63.);
            p.cubic_to(43., 75., 56., 75., 67., 75.);
            p.cubic_to(77., 75., 80., 89., 67., 90.);
            p.cubic_to(45., 92., 35., 79., 36., 56.);
            p.cubic_to(36., 39., 48., 32., 65., 24.);
            p.cubic_to(65., 19., 47., 23., 31., 33.);
            p.cubic_to(26., 36., 25., 46., 16., 42.);
            p.cubic_to(7., 39., 11., 34., 7., 26.);
        }
        'ど' => {
            p.move_to(24., 13.);
            p.cubic_to(23., 7., 40., 6., 45., 16.);
            p.cubic_to(48., 21., 42., 24., 42., 34.);
            p.cubic_to(39., 45., 53., 49., 60., 40.);
            p.cubic_to(64., 36., 56., 31., 62., 30.);
            p.cubic_to(72., 28., 82., 45., 74., 47.);
            p.cubic_to(60., 48., 36., 46., 25., 71.);
            p.cubic_to(28., 90., 52., 77., 66., 76.);
            p.cubic_to(79., 74., 84., 89., 68., 90.);
            p.cubic_to(48., 93., 21., 92., 18., 77.);
            p.cubic_to(15., 66., 34., 56., 36., 49.);
            p.cubic_to(37., 43., 31., 30., 31., 21.);
            p.quad_to(31., 15., 24., 13.);
            p.close();
            for (u, v) in [(61., 17.), (69., 9.)] {
                p.move_to(u, v);
                p.cubic_to(u + 1., v - 4., u + 7., v, u + 13., v);
                p.cubic_to(u + 24., v + 1., u + 19., v + 17., u + 12., v + 14.);
                p.cubic_to(u + 9., v + 13., u + 12., v + 4., u + 6., v + 4.);
                p.quad_to(u - 1., v + 4., u, v);
                p.close();
            }
        }
        'ん' => {
            p.move_to(37., 13.);
            p.cubic_to(34., 4., 44., 6., 49., 14.);
            p.cubic_to(54., 21., 61., 22., 52., 29.);
            p.cubic_to(44., 36., 20., 55., 27., 58.);
            p.cubic_to(30., 61., 42., 43., 54., 48.);
            p.cubic_to(71., 54., 53., 73., 67., 78.);
            p.cubic_to(82., 85., 86., 73., 89., 59.);
            p.cubic_to(90., 53., 94., 53., 94., 59.);
            p.cubic_to(92., 80., 75., 96., 59., 89.);
            p.cubic_to(47., 84., 56., 60., 47., 58.);
            p.cubic_to(35., 55., 19., 68., 23., 80.);
            p.cubic_to(27., 91., 13., 96., 8., 86.);
            p.cubic_to(0., 73., 37., 41., 36., 25.);
            p.quad_to(40., 17., 37., 13.);
        }
        'る' => {
            p.move_to(26., 16.);
            p.cubic_to(29., 11., 30., 20., 37., 17.);
            p.cubic_to(52., 16., 61., 4., 70., 15.);
            p.cubic_to(78., 26., 66., 29., 60., 36.);
            p.cubic_to(52., 43., 33., 49., 42., 49.);
            p.cubic_to(63., 49., 88., 56., 82., 75.);
            p.cubic_to(77., 95., 29., 97., 30., 77.);
            p.cubic_to(30., 64., 49., 65., 60., 77.);
            p.cubic_to(66., 83., 77., 69., 61., 60.);
            p.cubic_to(45., 50., 32., 51., 31., 63.);
            p.cubic_to(30., 75., 12., 69., 18., 58.);
            p.cubic_to(25., 47., 48., 40., 56., 25.);
            p.cubic_to(57., 11., 49., 21., 42., 30.);
            p.cubic_to(38., 35., 35., 34., 31., 30.);
            p.quad_to(21., 25., 26., 16.);
            p.close();
            p.move_to(37., 74.);
            p.cubic_to(34., 78., 46., 84., 49., 80.);
            p.cubic_to(51., 76., 39., 71., 37., 74.);
        }
        _ if mystery_kanji(&mut p, ch) => {}
        _ => return false,
    }
    if ch != 'ど' {
        p.close();
    }
    // Give the flared right caps room within the proportional cell.
    let (left, inset) = match ch {
        '画' | '開' => (-0.496, 0.002),
        '気' | '這' => (-0.52, 0.),
        '持' => (-0.52, 0.027),
        _ => (-0.5, 0.),
    };
    let transform = Transform::from_row(
        em * width / 100.,
        0.,
        0.,
        em / 100.,
        left * em * width,
        top + inset * em,
    );
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn mystery_re_keeps_an_open_loop_below_the_crossing() {
    let mut path = PathBuilder::new();
    assert!(mystery_kana(&mut path, 'れ', 0., 100., 1.));
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &path.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::from_translate(50., 0.),
        None,
    );
    assert_eq!(image.pixel(27, 68).unwrap().alpha(), 0);
    for x in [16, 37] {
        assert_eq!(image.pixel(x, 68).unwrap().alpha(), 255);
    }
}

#[test]
fn mystery_na_preserves_the_lower_loop() {
    let mut p = PathBuilder::new();
    assert!(mystery_kana(&mut p, 'な', 0., 100., 1.));
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &p.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::from_translate(50., 0.),
        None,
    );
    assert_eq!(image.pixel(42, 77).unwrap().alpha(), 0);
    assert_eq!(image.pixel(42, 87).unwrap().alpha(), 255);
}

#[test]
fn mystery_voiced_katakana_keep_the_inner_gap_and_add_marks_above() {
    for ch in ['タ', 'ダ'] {
        let mut p = PathBuilder::new();
        assert!(mystery_kana(&mut p, ch, 0., 100., 1.));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        assert_eq!(image.pixel(55, 38).unwrap().alpha(), 0);
        assert_eq!(image.pixel(55, 53).unwrap().alpha(), 255);
        assert_eq!(image.pixel(92, 8).unwrap().alpha() > 0, ch == 'ダ');
    }
}

#[test]
fn mystery_voicing_overhang_does_not_extend_the_advance() {
    let mut p = PathBuilder::new();
    assert!(mystery_kana(&mut p, 'ゾ', 20., 100., 1.));
    let bounds = p.finish().unwrap().compute_tight_bounds().unwrap();
    assert!(bounds.top() < 20. && bounds.top() > 15.);
    assert!(bounds.bottom() < 120.);
}

#[test]
fn mystery_kana_small_counters_remain_open_across_width_changes() {
    for (ch, x, y) in [('も', 33., 49), ('き', 61., 33)] {
        for width in [0.75, 1., 2.] {
            let mut p = PathBuilder::new();
            assert!(mystery_kana(&mut p, ch, 0., 100., width));
            let mut img = tiny_skia::Pixmap::new(200, 100).unwrap();
            img.fill_path(
                &p.finish().unwrap(),
                &Paint::default(),
                FillRule::Winding,
                Transform::from_translate(100., 0.),
                None,
            );
            let sample = |v: f32| {
                img.pixel((100. + (v - 50.) * width) as u32, y)
                    .unwrap()
                    .alpha()
            };
            assert_eq!(sample(x), 0);
            assert_eq!(sample(x - 9.), 255);
        }
    }
}

#[test]
fn mystery_voicing_adds_two_detached_marks_without_changing_the_body() {
    let draw = |ch| {
        let mut p = PathBuilder::new();
        assert!(mystery_kana(&mut p, ch, 0., 100., 1.));
        let mut img = tiny_skia::Pixmap::new(100, 100).unwrap();
        img.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        img
    };
    let plain = draw('か');
    let voiced = draw('が');
    assert_eq!(&plain.pixels()[3100..], &voiced.pixels()[3100..]);
    for (x, y) in [(86, 14), (79, 24)] {
        assert_eq!(plain.pixel(x, y).unwrap().alpha(), 0);
        assert_eq!(voiced.pixel(x, y).unwrap().alpha(), 255);
    }
    assert_eq!(voiced.pixel(45, 55).unwrap().alpha(), 0);
}

#[test]
fn mystery_kana_keep_their_baseline_when_stretched() {
    for ch in [
        'て', 'ど', 'ん', 'る', 'れ', 'り', 'ら', 'え', 'こ', 'に', 'な', '"', 'ア', 'セ', 'わ',
        '気', '持', '這', 'フ', 'ァ', 'ー', '作', '変', '画', '開', 'も', 'き', 'か', 'が',
    ] {
        let bounds = |width| {
            let mut path = PathBuilder::new();
            assert!(mystery_kana(&mut path, ch, 20., 100., width));
            path.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let a = bounds(1.);
        let b = bounds(1.5);
        assert!(a.left() >= -50. && a.right() <= 50. && a.top() > 20. && a.bottom() < 120.);
        assert!((a.width() * 1.5 - b.width()).abs() < 0.01);
        assert!((a.bottom() - b.bottom()).abs() < 0.01);
    }
}

// The small hiragana tsu in this missing display face is right of
// center, with a broad entry stroke and a thin, nearly level return.
// Stretch the outline about the column axis, preserving the full em.
fn mystery_small_tsu(path: &mut PathBuilder, top: f32, em: f32, width: f32) {
    let x = |dx: f32| dx * em * width;
    let y = |dy: f32| top + dy * em;
    path.move_to(x(-0.27), y(0.35));
    path.cubic_to(x(-0.25), y(0.30), x(-0.23), y(0.38), x(-0.16), y(0.35));
    path.cubic_to(x(0.25), y(0.17), x(0.45), y(0.27), x(0.45), y(0.48));
    path.cubic_to(x(0.45), y(0.69), x(0.23), y(0.77), x(-0.04), y(0.76));
    path.cubic_to(x(-0.10), y(0.76), x(-0.10), y(0.71), x(-0.03), y(0.705));
    path.cubic_to(x(0.20), y(0.69), x(0.32), y(0.66), x(0.32), y(0.49));
    path.cubic_to(x(0.32), y(0.29), x(0.03), y(0.27), x(-0.08), y(0.43));
    path.cubic_to(x(-0.14), y(0.52), x(-0.18), y(0.50), x(-0.22), y(0.45));
    path.cubic_to(x(-0.25), y(0.42), x(-0.29), y(0.41), x(-0.27), y(0.35));
    path.close();
}

#[test]
fn small_tsu_preserves_vertical_bearings_across_width_changes() {
    for width in [0.8, 1., 2.] {
        let mut path = PathBuilder::new();
        mystery_small_tsu(&mut path, 20., 100., width);
        let b = path.finish().unwrap().compute_tight_bounds().unwrap();
        assert!((45. ..48.).contains(&b.top()));
        assert!((95. ..97.).contains(&b.bottom()));
        assert!((b.right() - 45. * width).abs() < 0.01);
        assert!((-29. ..-26.).contains(&(b.left() / width)));
    }
}

// The upright Mystery heart sits below the cell midpoint. Its lobes
// are round and its lower curves turn inward before meeting at the tip.
fn mystery_heart(path: &mut PathBuilder, top: f32, em: f32, width: f32) {
    let w = em * width;
    path.move_to(0., top + em * 0.285);
    path.cubic_to(
        w * 0.09,
        top + em * 0.04,
        w * 0.42,
        top + em * 0.13,
        w * 0.42,
        top + em * 0.375,
    );
    path.cubic_to(
        w * 0.42,
        top + em * 0.64,
        w * 0.055,
        top + em * 0.72,
        0.,
        top + em * 0.945,
    );
    path.cubic_to(
        -w * 0.055,
        top + em * 0.72,
        -w * 0.42,
        top + em * 0.64,
        -w * 0.42,
        top + em * 0.375,
    );
    path.cubic_to(
        -w * 0.42,
        top + em * 0.13,
        -w * 0.09,
        top + em * 0.04,
        0.,
        top + em * 0.285,
    );
    path.close();
}

#[test]
fn mystery_heart_respects_width_and_keeps_vertical_bearings() {
    for width in [0.75, 1., 1.5] {
        let mut path = PathBuilder::new();
        mystery_heart(&mut path, 20., 100., width);
        let b = path.finish().unwrap().compute_tight_bounds().unwrap();
        assert!((b.width() - 84. * width).abs() < 0.01);
        assert!((b.bottom() - 114.5).abs() < 0.01);
        assert!((32. ..36.).contains(&b.top()));
    }
}

// Explicit font runs are resolved to PostScript names when the file
// includes a name table. A run may simply restate the object face.
fn brush_face(family: &str, postscript: Option<&str>, requested: Option<&str>) -> bool {
    postscript == Some("PopFuryStd-B")
        && (requested.is_none() || requested == postscript || requested == Some(family))
}

#[test]
fn brush_face_recognizes_repeated_postscript_runs_only_for_the_same_face() {
    let face = |requested| brush_face("Brush", Some("PopFuryStd-B"), requested);
    assert!(face(None));
    assert!(face(Some("Brush")));
    assert!(face(Some("PopFuryStd-B")));
    assert!(!face(Some("Other")));
    assert!(!brush_face("Other", None, Some("PopFuryStd-B")));
}

// The display brush tapers to a point and keeps the voicing marks
// separate from the main stroke. Construct in a square vertical cell.
fn brush_kana(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'ク' => {
            p.move_to(19., 55.);
            p.quad_to(28., 41., 51., 12.);
            p.cubic_to(55., 7., 63., 20., 59., 24.);
            p.line_to(48., 33.);
            p.line_to(69., 27.);
            p.cubic_to(74., 25., 87., 40., 83., 45.);
            p.quad_to(57., 78., 23., 94.);
            p.quad_to(18., 96., 24., 90.);
            p.quad_to(56., 64., 67., 40.);
            p.quad_to(69., 35., 37., 41.);
            p.line_to(21., 56.);
            p.quad_to(17., 59., 19., 55.);
            p.close();
        }
        'ラ' => {
            p.move_to(30., 25.);
            p.quad_to(33., 11., 40., 12.);
            p.cubic_to(58., 16., 86., 25., 75., 25.);
            p.quad_to(53., 25., 30., 27.);
            p.close();
            p.move_to(21., 41.);
            p.quad_to(59., 36., 73., 35.);
            p.cubic_to(79., 34., 90., 46., 86., 51.);
            p.quad_to(64., 83., 47., 94.);
            p.quad_to(43., 96., 46., 91.);
            p.quad_to(64., 70., 73., 44.);
            p.quad_to(75., 37., 33., 54.);
            p.quad_to(28., 54., 21., 43.);
            p.close();
        }
        '頭' => {
            p.move_to(11., 15.);
            p.quad_to(27., 15., 49., 19.);
            p.quad_to(51., 21., 16., 27.);
            p.quad_to(10., 26., 11., 15.);
            p.close();
            p.move_to(19., 27.);
            p.quad_to(25., 26., 31., 31.);
            p.cubic_to(42., 22., 48., 39., 47., 47.);
            p.cubic_to(46., 54., 17., 60., 16., 54.);
            p.quad_to(13., 48., 19., 27.);
            p.close();
            p.move_to(25., 50.);
            p.quad_to(29., 52., 37., 46.);
            p.quad_to(37., 31., 29., 38.);
            p.quad_to(25., 45., 25., 50.);
            p.close();
            p.move_to(12., 78.);
            p.line_to(22., 75.);
            p.line_to(16., 63.);
            p.quad_to(17., 58., 26., 58.);
            p.line_to(27., 74.);
            p.line_to(29., 73.);
            p.line_to(35., 51.);
            p.quad_to(41., 50., 47., 58.);
            p.line_to(34., 72.);
            p.quad_to(55., 66., 46., 72.);
            p.quad_to(31., 80., 18., 90.);
            p.quad_to(12., 89., 12., 78.);
            p.close();
            p.move_to(47., 12.);
            p.cubic_to(76., 11., 112., 12., 76., 18.);
            p.line_to(78., 21.);
            p.line_to(64., 31.);
            p.line_to(60., 29.);
            p.line_to(62., 21.);
            p.line_to(52., 25.);
            p.quad_to(45., 22., 47., 12.);
            p.close();
            p.move_to(56., 27.);
            p.quad_to(60., 26., 67., 31.);
            p.cubic_to(82., 19., 89., 33., 91., 66.);
            p.cubic_to(92., 80., 53., 78., 52., 68.);
            p.quad_to(50., 45., 56., 27.);
            p.close();
            // Reverse the three counters to preserve the tapered dividers.
            p.move_to(63., 43.);
            p.line_to(79., 44.);
            p.quad_to(78., 29., 66., 38.);
            p.close();
            p.move_to(60., 56.);
            p.line_to(79., 49.);
            p.line_to(79., 46.);
            p.line_to(61., 50.);
            p.close();
            p.move_to(59., 65.);
            p.quad_to(69., 73., 77., 69.);
            p.quad_to(79., 66., 79., 54.);
            p.close();
            p.move_to(57., 71.);
            p.quad_to(65., 73., 67., 81.);
            p.quad_to(52., 87., 37., 95.);
            p.quad_to(31., 96., 57., 71.);
            p.close();
            p.move_to(70., 86.);
            p.quad_to(75., 75., 81., 78.);
            p.cubic_to(92., 86., 102., 98., 94., 94.);
            p.line_to(70., 86.);
            p.close();
        }
        'ろ' => {
            p.move_to(22., 13.);
            p.line_to(56., 8.);
            p.cubic_to(62., 5., 70., 21., 64., 23.);
            p.quad_to(47., 31., 28., 44.);
            p.cubic_to(82., 23., 107., 72., 38., 91.);
            p.quad_to(34., 92., 39., 88.);
            p.cubic_to(84., 58., 66., 24., 29., 57.);
            p.cubic_to(24., 63., 14., 50., 19., 46.);
            p.line_to(53., 14.);
            p.line_to(32., 25.);
            p.quad_to(25., 24., 22., 13.);
        }
        'と' | 'ど' => {
            p.move_to(22., 16.);
            p.cubic_to(19., 12., 38., 10., 40., 16.);
            p.quad_to(50., 38., 52., 67.);
            p.quad_to(52., 72., 49., 65.);
            p.quad_to(38., 36., 22., 16.);
            p.close();
            p.move_to(70., 28.);
            p.cubic_to(74., 25., 79., 42., 73., 44.);
            p.cubic_to(58., 51., 37., 66., 38., 72.);
            p.quad_to(39., 79., 72., 85.);
            p.cubic_to(90., 89., 43., 92., 30., 87.);
            p.cubic_to(14., 82., 48., 45., 70., 28.);
            p.close();
        }
        'も' => {
            p.move_to(23., 24.);
            p.quad_to(28., 18., 35., 19.);
            p.quad_to(39., 20., 40., 35.);
            p.quad_to(40., 38., 37., 35.);
            p.line_to(23., 24.);
            p.close();
            p.move_to(20., 50.);
            p.quad_to(26., 39., 32., 41.);
            p.cubic_to(49., 48., 71., 62., 56., 57.);
            p.quad_to(45., 54., 21., 52.);
            p.quad_to(19., 52., 20., 50.);
            p.close();
            p.move_to(45., 11.);
            p.cubic_to(46., 4., 61., 14., 59., 19.);
            p.cubic_to(52., 39., 41., 74., 45., 79.);
            p.cubic_to(50., 85., 72., 69., 80., 62.);
            p.cubic_to(88., 56., 66., 93., 47., 94.);
            p.cubic_to(32., 95., 37., 52., 45., 11.);
            p.close();
        }
        'す' => {
            // Let the tapered downstroke continue past the loop.
            p.move_to(52., 11.);
            p.quad_to(53., 6., 69., 13.);
            p.line_to(69., 21.);
            p.quad_to(113., 20., 69., 26.);
            p.line_to(67., 44.);
            p.quad_to(75., 48., 64., 75.);
            p.quad_to(59., 90., 51., 98.);
            p.quad_to(55., 80., 56., 70.);
            p.cubic_to(50., 70., 46., 65., 38., 55.);
            p.cubic_to(26., 36., 35., 36., 58., 41.);
            p.line_to(56., 28.);
            p.quad_to(37., 31., 18., 37.);
            p.quad_to(8., 34., 8., 24.);
            p.line_to(55., 21.);
            p.close();
            p.move_to(58., 46.);
            p.cubic_to(43., 40., 43., 48., 52., 60.);
            p.quad_to(59., 70., 58., 46.);
        }
        'ま' => {
            p.move_to(44., 12.);
            p.quad_to(45., 8., 60., 14.);
            p.line_to(60., 18.);
            p.quad_to(73., 16., 60., 22.);
            p.line_to(60., 36.);
            p.quad_to(112., 26., 60., 43.);
            p.line_to(58., 72.);
            p.quad_to(99., 90., 57., 79.);
            p.cubic_to(55., 102., 49., 99., 22., 79.);
            p.cubic_to(19., 75., 26., 59., 33., 62.);
            p.line_to(50., 69.);
            p.line_to(48., 47.);
            p.line_to(34., 51.);
            p.quad_to(27., 49., 25., 39.);
            p.line_to(48., 37.);
            p.line_to(47., 29.);
            p.line_to(39., 34.);
            p.quad_to(31., 32., 29., 24.);
            p.line_to(45., 20.);
            p.close();
            p.move_to(50., 77.);
            p.quad_to(14., 71., 32., 79.);
            p.quad_to(52., 88., 50., 77.);
        }
        'き' | 'ぎ' => {
            p.move_to(39., 18.);
            p.quad_to(42., 12., 52., 11.);
            p.line_to(56., 22.);
            p.quad_to(82., 17., 58., 27.);
            p.line_to(63., 39.);
            p.quad_to(105., 38., 65., 45.);
            p.cubic_to(88., 97., 77., 78., 47., 66.);
            p.line_to(67., 67.);
            p.line_to(55., 46.);
            p.line_to(36., 52.);
            p.quad_to(24., 48., 25., 42.);
            p.line_to(51., 40.);
            p.line_to(46., 32.);
            p.line_to(38., 36.);
            p.quad_to(27., 34., 26., 26.);
            p.line_to(41., 24.);
            p.close();
            p.move_to(29., 64.);
            p.quad_to(22., 74., 53., 92.);
            p.quad_to(23., 89., 15., 84.);
            p.quad_to(11., 78., 29., 64.);
        }
        'ヒ' => {
            p.move_to(29., 13.);
            p.quad_to(34., 9., 46., 19.);
            p.line_to(41., 46.);
            p.line_to(61., 31.);
            p.quad_to(70., 30., 75., 40.);
            p.line_to(40., 54.);
            p.cubic_to(39., 81., 37., 78., 81., 80.);
            p.quad_to(78., 88., 40., 89.);
            p.quad_to(30., 90., 30., 59.);
            p.line_to(26., 60.);
            p.line_to(30., 55.);
        }
        'ッ' => {
            p.move_to(37., 24.);
            p.quad_to(45., 21., 52., 26.);
            p.quad_to(51., 53., 45., 39.);
            p.close();
            p.move_to(19., 37.);
            p.quad_to(22., 30., 31., 32.);
            p.line_to(39., 49.);
            p.close();
            p.move_to(62., 27.);
            p.quad_to(72., 30., 71., 38.);
            p.quad_to(60., 66., 37., 84.);
            p.quad_to(54., 55., 62., 27.);
        }
        '首' => {
            p.move_to(24., 15.);
            p.quad_to(27., 9., 37., 8.);
            p.line_to(48., 27.);
            p.line_to(62., 8.);
            p.quad_to(72., 8., 77., 15.);
            p.line_to(54., 26.);
            p.quad_to(118., 26., 52., 34.);
            p.line_to(58., 37.);
            p.line_to(42., 43.);
            p.line_to(40., 35.);
            p.line_to(16., 41.);
            p.quad_to(9., 38., 9., 28.);
            p.line_to(43., 26.);
            p.close();
            // Sloping counters alternate with the body's crossbars.
            p.move_to(25., 58.);
            p.cubic_to(35., 33., 68., 34., 76., 60.);
            p.line_to(83., 60.);
            p.line_to(78., 65.);
            p.line_to(81., 83.);
            p.cubic_to(82., 101., 17., 99., 18., 81.);
            p.line_to(22., 66.);
            p.quad_to(17., 59., 25., 58.);
            p.close();
            p.move_to(39., 58.);
            p.line_to(63., 56.);
            p.quad_to(58., 41., 42., 53.);
            p.close();
            p.move_to(35., 66.);
            p.line_to(31., 76.);
            p.line_to(65., 62.);
            p.close();
            p.move_to(33., 84.);
            p.quad_to(50., 92., 65., 85.);
            p.line_to(66., 68.);
            p.quad_to(50., 74., 33., 84.);
        }
        'あ' => {
            p.move_to(36., 10.);
            p.quad_to(40., 7., 51., 14.);
            p.line_to(49., 20.);
            p.quad_to(96., 13., 48., 27.);
            p.line_to(45., 46.);
            p.line_to(57., 44.);
            p.line_to(59., 40.);
            p.line_to(64., 44.);
            p.cubic_to(88., 45., 114., 85., 44., 94.);
            p.cubic_to(43., 91., 96., 74., 65., 48.);
            p.quad_to(67., 56., 44., 72.);
            p.line_to(42., 85.);
            p.line_to(38., 77.);
            p.cubic_to(18., 94., 13., 96., 12., 74.);
            p.quad_to(11., 59., 37., 49.);
            p.line_to(36., 32.);
            p.quad_to(24., 40., 22., 23.);
            p.line_to(36., 21.);
            p.close();
            p.move_to(37., 56.);
            p.quad_to(26., 63., 22., 84.);
            p.quad_to(30., 81., 37., 72.);
            p.close();
            p.move_to(44., 50.);
            p.line_to(43., 64.);
            p.line_to(55., 48.);
        }
        'こ' => {
            p.move_to(27., 29.);
            p.quad_to(30., 20., 41., 17.);
            p.quad_to(63., 26., 70., 38.);
            p.line_to(27., 29.);
            p.close();
            p.move_to(38., 57.);
            p.cubic_to(41., 62., 21., 70., 84., 83.);
            p.cubic_to(90., 88., -21., 96., 38., 57.);
        }
        'け' => {
            p.move_to(16., 18.);
            p.quad_to(20., 14., 32., 25.);
            p.quad_to(21., 77., 36., 59.);
            p.cubic_to(22., 112., 16., 67., 16., 18.);
            p.close();
            p.move_to(60., 12.);
            p.quad_to(63., 7., 77., 17.);
            p.line_to(77., 32.);
            p.quad_to(116., 32., 77., 39.);
            p.quad_to(79., 76., 55., 96.);
            p.quad_to(66., 73., 64., 43.);
            p.line_to(52., 48.);
            p.quad_to(44., 46., 43., 36.);
            p.line_to(63., 33.);
        }
        'る' => {
            p.move_to(27., 15.);
            p.line_to(62., 11.);
            p.quad_to(70., 11., 69., 24.);
            p.quad_to(51., 35., 29., 57.);
            p.cubic_to(91., 27., 104., 72., 56., 90.);
            p.cubic_to(40., 96., 32., 78., 44., 68.);
            p.quad_to(47., 65., 62., 77.);
            p.cubic_to(89., 39., 48., 52., 27., 72.);
            p.cubic_to(22., 72., 16., 63., 20., 58.);
            p.quad_to(44., 27., 58., 16.);
            p.quad_to(32., 37., 27., 15.);
            p.close();
            p.move_to(44., 76.);
            p.quad_to(44., 94., 61., 79.);
            p.quad_to(48., 74., 44., 76.);
        }
        'れ' => {
            p.move_to(25., 10.);
            p.quad_to(29., 6., 40., 16.);
            p.line_to(37., 47.);
            p.line_to(45., 44.);
            p.line_to(36., 55.);
            p.quad_to(35., 126., 28., 65.);
            p.line_to(17., 81.);
            p.quad_to(10., 78., 11., 65.);
            p.line_to(27., 54.);
            p.line_to(7., 42.);
            p.quad_to(20., 26., 27., 49.);
            p.close();
            p.move_to(60., 32.);
            p.quad_to(75., 8., 85., 29.);
            p.cubic_to(85., 45., 58., 103., 97., 62.);
            p.cubic_to(97., 65., 80., 90., 75., 87.);
            p.quad_to(65., 84., 66., 74.);
            p.line_to(70., 30.);
        }
        'メ' => {
            p.move_to(62., 14.);
            p.quad_to(70., 15., 74., 27.);
            p.line_to(60., 52.);
            p.quad_to(86., 66., 84., 71.);
            p.line_to(54., 59.);
            p.quad_to(36., 82., 21., 96.);
            p.line_to(45., 55.);
            p.line_to(27., 49.);
            p.quad_to(31., 41., 40., 40.);
            p.line_to(49., 45.);
        }
        'タ' | 'ダ' => {
            p.move_to(11., 55.);
            p.line_to(47., 14.);
            p.quad_to(61., 20., 45., 30.);
            p.quad_to(75., 16., 80., 35.);
            p.quad_to(81., 39., 62., 60.);
            p.line_to(70., 66.);
            p.line_to(58., 64.);
            p.quad_to(29., 90., 15., 94.);
            p.line_to(49., 61.);
            p.line_to(27., 55.);
            p.quad_to(30., 36., 54., 54.);
            p.quad_to(71., 31., 60., 35.);
            p.line_to(34., 38.);
        }
        'い' => {
            p.move_to(12., 30.);
            p.quad_to(14., 25., 31., 32.);
            p.cubic_to(39., 89., 38., 74., 55., 57.);
            p.cubic_to(47., 95., 43., 90., 34., 80.);
            p.quad_to(18., 59., 12., 30.);
            p.close();
            p.move_to(61., 45.);
            p.quad_to(62., 38., 74., 34.);
            p.quad_to(91., 44., 96., 59.);
            p.quad_to(76., 49., 61., 45.);
        }
        'っ' => {
            p.move_to(30., 44.);
            p.cubic_to(86., 22., 124., 42., 65., 74.);
            p.cubic_to(64., 71., 122., 12., 41., 52.);
            p.quad_to(35., 52., 30., 44.);
        }
        'て' | 'で' => {
            p.move_to(9., 28.);
            p.quad_to(47., 19., 77., 19.);
            p.quad_to(83., 20., 89., 31.);
            p.cubic_to(27., 66., 64., 78., 77., 96.);
            p.cubic_to(18., 79., 50., 51., 71., 25.);
            p.quad_to(53., 29., 22., 40.);
            p.quad_to(15., 42., 9., 28.);
        }
        'ら' => {
            p.move_to(32., 15.);
            p.quad_to(38., 8., 50., 9.);
            p.quad_to(56., 16., 59., 31.);
            p.line_to(32., 15.);
            p.close();
            p.move_to(27., 24.);
            p.quad_to(32., 22., 41., 32.);
            p.quad_to(34., 45., 32., 58.);
            p.cubic_to(85., 50., 96., 68., 52., 96.);
            p.cubic_to(77., 57., 64., 54., 34., 71.);
            p.quad_to(26., 72., 23., 64.);
            p.quad_to(24., 40., 27., 24.);
        }
        'な' | 'た' | 'だ' => {
            // Both begin with a tapered sweep through a short crossbar.
            let wide = ch != 'な';
            p.move_to(10., 31.);
            p.line_to(32., 26.);
            p.line_to(42., 10.);
            p.quad_to(47., 6., 54., 18.);
            p.line_to(48., 25.);
            p.quad_to(83., 20., 44., 32.);
            p.quad_to(33., 43., 15., if wide { 82. } else { 64. });
            p.quad_to(10., if wide { 86. } else { 69. }, 26., 38.);
            p.quad_to(15., 46., 10., 31.);
            p.close();
            if wide {
                p.move_to(55., 46.);
                p.quad_to(57., 34., 64., 34.);
                p.quad_to(88., 40., 94., 47.);
                p.line_to(55., 46.);
                p.close();
                p.move_to(57., 63.);
                p.cubic_to(64., 63., 44., 68., 83., 92.);
                p.cubic_to(45., 85., 26., 83., 57., 63.);
            } else {
                p.move_to(52., 39.);
                p.quad_to(56., 37., 66., 44.);
                p.line_to(65., 73.);
                p.line_to(78., 81.);
                p.line_to(64., 78.);
                p.cubic_to(60., 105., 42., 91., 31., 77.);
                p.quad_to(31., 54., 56., 70.);
                p.quad_to(56., 60., 52., 39.);
                p.close();
                p.move_to(36., 75.);
                p.quad_to(54., 87., 55., 77.);
                p.quad_to(42., 73., 36., 75.);
                p.close();
                p.move_to(63., 36.);
                p.quad_to(68., 28., 75., 29.);
                p.line_to(92., 50.);
                p.line_to(63., 36.);
            }
        }
        'ト' | 'ド' => {
            p.move_to(34., 12.);
            p.quad_to(38., 9., 51., 21.);
            p.line_to(49., 47.);
            p.quad_to(56., 36., 64., 44.);
            p.quad_to(83., 56., 82., 60.);
            p.line_to(48., 54.);
            p.quad_to(42., 119., 40., 82.);
            p.line_to(34., 12.);
            if ch == 'ド' {
                p.close();
                for (x, y) in [(60., 18.), (74., 13.)] {
                    p.move_to(x, y);
                    p.quad_to(x + 4., y - 7., x + 10., y - 6.);
                    p.quad_to(x + 15., y - 1., x + 17., y + 12.);
                    p.line_to(x, y);
                    p.close();
                }
            }
        }
        'ロ' => {
            p.move_to(13., 30.);
            p.quad_to(18., 25., 31., 33.);
            p.quad_to(53., 24., 69., 24.);
            p.quad_to(83., 27., 87., 42.);
            p.line_to(68., 71.);
            p.quad_to(104., 79., 34., 77.);
            p.quad_to(31., 107., 13., 30.);
            p.close();
            p.move_to(31., 42.);
            p.line_to(33., 70.);
            p.quad_to(35., 65., 39., 66.);
            p.line_to(63., 69.);
            p.line_to(70., 37.);
        }
        'そ' => {
            p.move_to(25., 15.);
            p.quad_to(47., 16., 52., 18.);
            p.quad_to(38., 24., 31., 29.);
            p.quad_to(25., 29., 25., 15.);
            p.close();
            p.move_to(11., 51.);
            p.quad_to(42., 33., 62., 11.);
            p.cubic_to(65., 7., 73., 21., 69., 25.);
            p.line_to(26., 47.);
            p.quad_to(72., 36., 79., 37.);
            p.quad_to(86., 38., 88., 48.);
            p.cubic_to(46., 64., 38., 68., 73., 92.);
            p.cubic_to(75., 95., 37., 85., 37., 77.);
            p.quad_to(34., 67., 71., 42.);
            p.quad_to(46., 48., 21., 62.);
            p.quad_to(16., 64., 10., 53.);
        }
        'ん' => {
            p.move_to(41., 10.);
            p.cubic_to(43., 4., 58., 16., 54., 22.);
            p.line_to(29., 64.);
            p.cubic_to(80., 24., 48., 84., 70., 76.);
            p.quad_to(77., 74., 94., 60.);
            p.cubic_to(99., 57., 72., 96., 62., 91.);
            p.cubic_to(51., 86., 50., 53., 42., 61.);
            p.quad_to(30., 72., 22., 95.);
            p.quad_to(17., 99., 11., 89.);
            p.quad_to(32., 38., 41., 10.);
        }
        'し' | 'じ' => {
            let x = if ch == 'じ' { 35. } else { 40. };
            p.move_to(x, 9.);
            p.quad_to(x + 3., 5., x + 18., 15.);
            p.cubic_to(x + 14., 49., x + 5., 61., x + 15., 73.);
            p.quad_to(x + 21., 82., x + 31., 95.);
            p.cubic_to(x + 30., 98., x + 3., 81., x + 2., 73.);
            p.quad_to(x + 1., 31., x, 9.);
            p.close();
            if ch == 'じ' {
                for (x, y) in [(55., 31.), (68., 30.)] {
                    p.move_to(x, y);
                    p.quad_to(x + 2., y - 6., x + 10., y - 6.);
                    p.quad_to(x + 14., y - 2., x + 17., y + 12.);
                    p.quad_to(x + 10., y + 6., x, y);
                    p.close();
                }
            }
        }
        'ゅ' => {
            p.move_to(31., 36.);
            p.quad_to(33., 34., 44., 40.);
            p.line_to(43., 55.);
            p.quad_to(53., 44., 67., 38.);
            p.line_to(64., 21.);
            p.quad_to(66., 17., 76., 23.);
            p.line_to(76., 35.);
            p.cubic_to(107., 35., 89., 69., 73., 65.);
            p.quad_to(69., 76., 61., 84.);
            p.quad_to(66., 69., 67., 61.);
            p.line_to(60., 52.);
            p.line_to(68., 56.);
            p.line_to(68., 42.);
            p.cubic_to(36., 57., 53., 82., 41., 71.);
            p.quad_to(35., 61., 31., 36.);
            p.close();
            p.move_to(76., 39.);
            p.line_to(74., 59.);
            p.cubic_to(80., 63., 89., 36., 76., 39.);
        }
        'に' | 'ぽ' => {
            p.move_to(16., 22.);
            p.cubic_to(16., 18., 31., 25., 30., 30.);
            p.quad_to(16., 84., 32., 69.);
            p.line_to(35., 69.);
            p.cubic_to(20., 113., 13., 87., 16., 22.);
            p.close();
            if ch == 'に' {
                p.move_to(51., 36.);
                p.quad_to(54., 21., 59., 23.);
                p.quad_to(77., 24., 91., 30.);
                p.quad_to(75., 30., 51., 36.);
                p.close();
                p.move_to(60., 60.);
                p.cubic_to(61., 67., 48., 66., 87., 82.);
                p.cubic_to(55., 84., 27., 81., 60., 60.);
            } else {
                // Stop the upper crossbar at the outer rim of the handakuten.
                for (y, end) in [(19., 79.), (37., 90.)] {
                    p.move_to(42., y);
                    p.quad_to(64., y - 3., end, y - 3.);
                    p.quad_to(end - 8., y + 2., 51., y + 10.);
                    p.quad_to(46., y + 11., 42., y);
                    p.close();
                }
                p.move_to(60., 23.);
                p.quad_to(62., 20., 74., 27.);
                p.quad_to(76., 56., 74., 74.);
                p.quad_to(84., 78., 88., 83.);
                p.line_to(73., 80.);
                p.cubic_to(69., 105., 50., 88., 40., 77.);
                p.quad_to(40., 59., 66., 70.);
                p.quad_to(66., 49., 60., 23.);
                p.close();
                p.move_to(46., 76.);
                p.quad_to(67., 87., 66., 78.);
                p.quad_to(44., 72., 46., 76.);
                p.close();
                gothic_oval(&mut p, (87., 17.), 10., 8.);
                gothic_oval(&mut p, (87., 17.), -4., 6.);
            }
        }
        _ => return false,
    }
    p.close();
    let marks = match ch {
        'ど' => Some([(62., 18.), (76., 17.)]),
        'ぎ' => Some([(64., 15.), (75., 16.)]),
        'で' => Some([(66., 48.), (79., 47.)]),
        'だ' | 'ダ' => Some([(65., 19.), (78., 18.)]),
        _ => None,
    };
    if let Some(marks) = marks {
        for (x, y) in marks {
            p.move_to(x, y);
            p.quad_to(x + 2., y - 6., x + 10., y - 6.);
            p.quad_to(x + 15., y - 1., x + 17., y + 12.);
            p.line_to(x, y);
            p.close();
        }
    }
    let (left, inset) = match ch {
        'そ' => (-0.488, 0.007),
        'ろ' => (-0.47, 0.042),
        '頭' => (-0.528, -0.004),
        'ク' | 'ラ' => (-0.526, -0.008),
        _ => (-0.5, 0.),
    };
    let transform = Transform::from_row(
        em * width / 100.,
        0.,
        0.,
        em / 100.,
        em * width * left,
        top + em * inset,
    );
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn brush_head_keeps_its_four_counters_when_condensed() {
    for width in [1., 0.75] {
        let mut p = PathBuilder::new();
        assert!(brush_kana(&mut p, '頭', 0., 100., width));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        for (x, y, alpha) in [
            (31., 43, 0),
            (72., 39, 0),
            (68., 50, 0),
            (72., 63, 0),
            (70., 45, 255),
            (70., 54, 255),
        ] {
            let col = (50. + (x - 50.) * width) as u32;
            assert_eq!(
                image.pixel(col, y).unwrap().alpha(),
                alpha,
                "{x} {y} {width}"
            );
        }
    }
}

#[test]
fn brush_voicing_extends_to_the_right_without_stretching_the_base() {
    for width in [1., 0.75] {
        let bounds = |ch| {
            let mut p = PathBuilder::new();
            assert!(brush_kana(&mut p, ch, 0., 100., width));
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let base = bounds('と');
        let voiced = bounds('ど');
        assert!(voiced.right() > base.right() && voiced.right() < 50. * width);
        assert_eq!(voiced.left(), base.left());
        assert!(voiced.top() > 0. && voiced.bottom() < 100.);
        let ro = bounds('ろ');
        assert!(ro.top() > 0. && ro.bottom() < 100.);
    }
}

#[test]
fn brush_kana_crossings_stay_solid_and_returns_stay_open() {
    for (ch, x, y) in [('と', 47., 55), ('も', 43., 50)] {
        for width in [1., 0.75] {
            let mut p = PathBuilder::new();
            assert!(brush_kana(&mut p, ch, 0., 100., width));
            let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
            image.fill_path(
                &p.finish().unwrap(),
                &Paint::default(),
                FillRule::Winding,
                Transform::from_translate(50., 0.),
                None,
            );
            let col = |x: f32| (50. + (x - 50.) * width) as u32;
            assert_eq!(image.pixel(col(x), y).unwrap().alpha(), 255);
            assert_eq!(image.pixel(col(58.), 68).unwrap().alpha(), 0);
        }
    }
}

#[test]
fn brush_kana_loops_stay_open_when_condensed() {
    for (ch, x, y) in [('す', 53., 50), ('ま', 44., 79)] {
        for width in [1., 0.75] {
            let mut p = PathBuilder::new();
            assert!(brush_kana(&mut p, ch, 0., 100., width));
            let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
            image.fill_path(
                &p.finish().unwrap(),
                &Paint::default(),
                FillRule::Winding,
                Transform::from_translate(50., 0.),
                None,
            );
            let center = (50. + (x - 50.) * width) as u32;
            assert_eq!(image.pixel(center, y).unwrap().alpha(), 0);
            for side in [0..center, center + 1..100] {
                assert!(
                    side.into_iter()
                        .any(|i| image.pixel(i, y).unwrap().alpha() != 0)
                );
            }
        }
    }
}

#[test]
fn brush_voicing_is_independent_of_the_stem_and_keeps_the_ring_open() {
    let glyph = |ch| {
        let mut p = PathBuilder::new();
        assert!(brush_symbol(&mut p, ch, 0., 100., 1.));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        image
    };
    let voiced = glyph('じ');
    for (plain, voiced, x, y) in [
        ('き', 'ぎ', 72, 14),
        ('て', 'で', 74, 48),
        ('た', 'だ', 73, 19),
        ('タ', 'ダ', 73, 19),
    ] {
        let a = glyph(plain);
        let b = glyph(voiced);
        assert_eq!(a.pixel(x, y).unwrap().alpha(), 0);
        assert_eq!(b.pixel(x, y).unwrap().alpha(), 255);
        for row in 0..100 {
            for col in 0..64 {
                assert_eq!(a.pixel(col, row), b.pixel(col, row));
            }
        }
    }
    assert_eq!(voiced.pixel(53, 31).unwrap().alpha(), 0);
    assert_eq!(voiced.pixel(64, 31).unwrap().alpha(), 255);
    let ring = glyph('ぽ');
    assert_eq!(ring.pixel(87, 17).unwrap().alpha(), 0);
    assert_eq!(ring.pixel(94, 17).unwrap().alpha(), 255);
    let square = glyph('ロ');
    let counters = glyph('首');
    for y in [54, 66, 81] {
        assert_eq!(counters.pixel(46, y).unwrap().alpha(), 0);
    }
    for y in [60, 73, 92] {
        assert_eq!(counters.pixel(46, y).unwrap().alpha(), 255);
    }
    assert_eq!(square.pixel(48, 50).unwrap().alpha(), 0);
    assert_eq!(square.pixel(48, 72).unwrap().alpha(), 255);
    let voiced = glyph('ド');
    assert_eq!(voiced.pixel(56, 19).unwrap().alpha(), 0);
    assert_eq!(voiced.pixel(69, 19).unwrap().alpha(), 255);
}

// The brush face uses rounded wedges in place of square dots. Its
// heart has a concave tip. Both symbols retain a full upright cell.
fn brush_symbol(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let w = em * width;
    match ch {
        '…' => {
            for i in 0..3 {
                let y = top + em * (i as f32 + 0.5) / 3.;
                path.move_to(-0.085 * w, y + 0.035 * em);
                path.quad_to(-0.09 * w, y, 0.025 * w, y - 0.105 * em);
                path.quad_to(0.095 * w, y - 0.055 * em, 0.075 * w, y + 0.085 * em);
                path.quad_to(0., y + 0.095 * em, -0.085 * w, y + 0.035 * em);
                path.close();
            }
        }
        '♥' => {
            path.move_to(0., top + em * 0.215);
            for sign in [1., -1.] {
                let x = sign * w;
                if sign < 0. {
                    path.move_to(0., top + em * 0.215);
                }
                path.cubic_to(
                    x * 0.13,
                    top - em * 0.04,
                    x * 0.42,
                    top + em * 0.07,
                    x * 0.42,
                    top + em * 0.33,
                );
                path.cubic_to(
                    x * 0.42,
                    top + em * 0.6,
                    x * 0.085,
                    top + em * 0.62,
                    0.,
                    top + em * 0.93,
                );
                path.close();
            }
        }
        _ => return brush_kana(path, ch, top, em, width),
    }
    true
}

#[test]
fn brush_symbols_stay_in_their_cell_and_follow_width() {
    for ch in ['…', '♥', 'ク', 'ラ', '頭'] {
        let mut path = PathBuilder::new();
        assert!(!brush_symbol(&mut path, '字', 0., 100., 1.));
        assert!(brush_symbol(&mut path, ch, 20., 100., 0.5));
        let b = path.finish().unwrap().compute_tight_bounds().unwrap();
        assert!(b.top() >= 20. && b.bottom() <= 120. && b.height() > 80.);
        assert!(b.left() >= -25. && b.right() <= 25.);
    }
}

// Noto Serif JP fills more of the em than the extra-bold display
// face. Scale its ink about the middle of the upright cell, leaving
// the advance and any later column stretching independent.
fn display_mincho_ink(ch: char) -> Option<(f32, f32, f32, f32)> {
    let (width, height, dx, dy) = match ch {
        '戦' => (0.98, 0.97, 0.018, 0.011),
        '闘' => (0.97, 0.96, 0.004, 0.),
        '新' => (0.94, 0.96, 0.004, 0.025),
        '起' => (0.93, 0.90, -0.011, 0.007),
        _ => return None,
    };
    Some((width, height, dx, dy))
}

#[test]
fn display_mincho_ink_keeps_the_ideograph_inside_its_advance() {
    for ch in ['戦', '闘', '新', '起'] {
        let (w, h, x, y) = display_mincho_ink(ch).unwrap();
        assert!(w > 0. && h > 0.);
        assert!(w * 0.5 + x.abs() <= 0.51);
        assert!(h * 0.5 + y.abs() <= 0.51);
    }
    assert_eq!(display_mincho_ink('兵'), None);
    assert_eq!(display_mincho_ink('よ'), None);
}

// Extra-bold display Mincho uses broad curved downstrokes, fine
// return strokes and larger ellipsis dots than the variable substitute.
// Work around the vertical origin so stretching preserves the pitch.
fn display_mincho_symbol(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        '…' => vertical_ellipsis(&mut p, 0., 100., 8.7),
        'な' => {
            // A long descending stroke crosses the raised horizontal.
            p.move_to(28., 8.);
            p.cubic_to(36., 4., 50., 11., 44., 17.);
            p.cubic_to(40., 20., 31., 56., 20., 72.);
            p.cubic_to(14., 81., 2., 74., 10., 63.);
            p.cubic_to(23., 44., 36., 12., 28., 8.);
            p.close();
            p.move_to(9., 25.);
            p.cubic_to(19., 32., 42., 29., 49., 24.);
            p.quad_to(50., 23., 43., 19.);
            p.cubic_to(51., 21., 57., 17., 61., 22.);
            p.cubic_to(71., 35., 31., 41., 19., 37.);
            p.quad_to(10., 34., 9., 25.);
            p.close();
            // Keep the entry to the loop narrow and taper the exit.
            p.move_to(65., 27.);
            p.cubic_to(81., 25., 94., 34., 91., 45.);
            p.cubic_to(89., 51., 82., 50., 78., 45.);
            p.cubic_to(73., 38., 62., 39., 63., 50.);
            p.line_to(67., 70.);
            p.cubic_to(76., 73., 88., 80., 83., 89.);
            p.cubic_to(78., 95., 72., 89., 68., 84.);
            p.cubic_to(62., 101., 26., 99., 27., 80.);
            p.cubic_to(27., 70., 36., 65., 51., 66.);
            p.cubic_to(50., 50., 49., 34., 77., 39.);
            p.quad_to(75., 31., 65., 27.);
            p.close();
            p.move_to(52., 75.);
            p.cubic_to(41., 71., 31., 74., 31., 80.);
            p.cubic_to(31., 89., 53., 91., 52., 75.);
            p.close();
        }
        'よ' => {
            p.move_to(31., 14.);
            p.cubic_to(36., 6., 63., 10., 60., 18.);
            p.quad_to(56., 28., 56., 35.);
            p.cubic_to(65., 35., 74., 25., 82., 32.);
            p.cubic_to(91., 41., 70., 44., 56., 42.);
            p.quad_to(54., 52., 57., 64.);
            p.cubic_to(70., 68., 91., 77., 85., 87.);
            p.cubic_to(80., 96., 70., 82., 59., 77.);
            p.cubic_to(60., 98., 14., 100., 12., 77.);
            p.cubic_to(11., 65., 24., 59., 43., 61.);
            p.line_to(42., 21.);
            p.quad_to(42., 14., 31., 14.);
            p.close();
            // Reverse the loop so the lower counter stays open.
            p.move_to(43., 70.);
            p.cubic_to(28., 64., 16., 68., 17., 76.);
            p.cubic_to(18., 85., 45., 89., 43., 70.);
            p.close();
        }
        'ー' => {
            // A short entry stroke leads into a nearly straight vertical.
            p.move_to(33., 13.);
            p.cubic_to(39., 6., 63., 9., 59., 19.);
            p.cubic_to(55., 32., 58., 65., 58., 82.);
            p.cubic_to(58., 98., 42., 97., 42., 84.);
            p.line_to(42., 25.);
            p.quad_to(43., 14., 33., 13.);
            p.close();
        }
        'ゾ' => {
            p.move_to(9., 18.);
            p.cubic_to(24., 19., 39., 33., 37., 47.);
            p.cubic_to(36., 57., 22., 58., 21., 47.);
            p.quad_to(20., 33., 9., 18.);
            p.close();
            p.move_to(64., 22.);
            p.cubic_to(73., 15., 96., 29., 89., 34.);
            p.cubic_to(79., 39., 87., 80., 19., 96.);
            p.line_to(18., 95.);
            p.cubic_to(56., 75., 65., 52., 69., 30.);
            p.quad_to(70., 23., 64., 22.);
            p.close();
            for (x, y, rise) in [(73., 10., 12.), (78., 3., 9.)] {
                p.move_to(x, y);
                p.cubic_to(x + 7., y - 3., x + 19., y - 1., x + 19., y + rise - 4.);
                p.quad_to(x + 19., y + rise + 2., x + 13., y + rise);
                p.quad_to(x + 7., y + 3., x, y);
                p.close();
            }
        }
        'ぁ' => {
            p.move_to(28., 27.);
            p.cubic_to(33., 31., 41., 32., 46., 30.);
            p.quad_to(49., 20., 43., 17.);
            p.cubic_to(49., 12., 66., 16., 59., 29.);
            p.cubic_to(67., 27., 74., 21., 77., 29.);
            p.quad_to(78., 37., 56., 38.);
            p.line_to(55., 45.);
            p.line_to(63., 44.);
            p.quad_to(64., 41., 62., 39.);
            p.quad_to(67., 39., 69., 44.);
            p.cubic_to(98., 45., 103., 92., 45., 85.);
            p.line_to(45., 84.);
            p.cubic_to(85., 79., 79., 51., 69., 49.);
            p.quad_to(67., 59., 58., 69.);
            p.cubic_to(64., 78., 55., 84., 48., 78.);
            p.cubic_to(14., 96., 20., 62., 43., 49.);
            p.line_to(44., 39.);
            p.quad_to(30., 40., 28., 27.);
            p.close();
            p.move_to(55., 49.);
            p.line_to(55., 61.);
            p.quad_to(60., 55., 63., 48.);
            p.close();
            p.move_to(43., 56.);
            p.cubic_to(39., 59., 34., 70., 35., 73.);
            p.quad_to(39., 73., 45., 69.);
            p.close();
        }
        'さ' => {
            // The rising crossbar overlaps the first stroke. Leave a
            // narrow opening between its return and the bottom bowl.
            p.move_to(27., 17.);
            p.cubic_to(28., 7., 46., 5., 52., 13.);
            p.quad_to(61., 21., 74., 17.);
            p.cubic_to(89., 17., 76., 30., 64., 34.);
            p.cubic_to(71., 44., 90., 56., 81., 66.);
            p.cubic_to(75., 73., 66., 54., 44., 54.);
            p.cubic_to(16., 54., 17., 84., 54., 79.);
            p.cubic_to(74., 75., 78., 91., 65., 93.);
            p.cubic_to(31., 98., 9., 83., 21., 61.);
            p.cubic_to(27., 50., 42., 49., 65., 55.);
            p.line_to(51., 38.);
            p.quad_to(19., 48., 10., 29.);
            p.quad_to(21., 36., 42., 29.);
            p.quad_to(25., 24., 27., 17.);
            p.close();
            p.move_to(39., 16.);
            p.line_to(53., 27.);
            p.line_to(61., 23.);
            p.quad_to(49., 16., 39., 16.);
            p.close();
        }
        'き' => {
            p.move_to(17., 23.);
            p.quad_to(22., 28., 41., 25.);
            p.quad_to(35., 13., 28., 15.);
            p.cubic_to(28., 8., 52., 5., 52., 14.);
            p.quad_to(52., 18., 53., 22.);
            p.cubic_to(61., 19., 71., 13., 75., 19.);
            p.quad_to(78., 26., 57., 30.);
            p.line_to(61., 37.);
            p.quad_to(74., 34., 66., 28.);
            p.cubic_to(76., 33., 86., 26., 86., 34.);
            p.quad_to(86., 40., 67., 45.);
            p.cubic_to(73., 54., 86., 59., 81., 69.);
            p.quad_to(77., 75., 68., 67.);
            p.cubic_to(56., 56., 25., 57., 25., 69.);
            p.cubic_to(25., 83., 52., 79., 60., 79.);
            p.cubic_to(73., 78., 76., 92., 64., 93.);
            p.cubic_to(39., 96., 18., 91., 18., 73.);
            p.cubic_to(18., 55., 38., 53., 61., 57.);
            p.line_to(55., 48.);
            p.cubic_to(33., 52., 17., 50., 17., 35.);
            p.quad_to(24., 44., 49., 40.);
            p.line_to(46., 33.);
            p.quad_to(19., 38., 17., 23.);
            p.close();
        }
        _ => return false,
    }
    let transform = Transform::from_row(
        em * width / 100.,
        0.,
        0.,
        em / 100.,
        if ch == '…' { 0. } else { -em * width * 0.5 },
        top,
    );
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn display_mincho_na_preserves_the_loop_and_crossing_when_compressed() {
    for width in [1., 0.75] {
        let mut p = PathBuilder::new();
        assert!(display_mincho_symbol(&mut p, 'な', 0., 100., width));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        let ink = |x: f32, y| {
            image
                .pixel((50. + (x - 50.) * width) as u32, y)
                .unwrap()
                .alpha()
        };
        assert_eq!(ink(30., 34), 255);
        assert_eq!(ink(42., 80), 0);
        assert_eq!(ink(42., 91), 255);
        assert_eq!(ink(58., 79), 255);
    }
}

#[test]
fn display_mincho_vertical_strokes_keep_their_width_and_counter() {
    for ch in ['よ', 'ー'] {
        let mut p = PathBuilder::new();
        assert!(display_mincho_symbol(&mut p, ch, 0., 100., 1.));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        assert_eq!(image.pixel(49, 48).unwrap().alpha(), 255);
        assert_eq!(image.pixel(30, 75).unwrap().alpha(), 0);
        assert_eq!(
            image.pixel(30, 90).unwrap().alpha(),
            if ch == 'よ' { 255 } else { 0 }
        );
    }
}

#[test]
fn display_mincho_preserves_counters_and_centers_stretched_dots() {
    let mut p = PathBuilder::new();
    assert!(!display_mincho_symbol(&mut p, 'あ', 0., 100., 1.));
    assert!(display_mincho_symbol(&mut p, 'ぁ', 0., 100., 1.));
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &p.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::from_translate(50., 0.),
        None,
    );
    for (x, y) in [(40, 67), (57, 52)] {
        assert_eq!(image.pixel(x, y).unwrap().alpha(), 0);
    }
    assert_eq!(image.pixel(50, 60).unwrap().alpha(), 255);
    let mut p = PathBuilder::new();
    assert!(display_mincho_symbol(&mut p, '…', 20., 100., 1.5));
    let b = p.finish().unwrap().bounds();
    assert!((b.left() + b.right()).abs() < 0.01);
    assert!((b.top() + b.bottom() - 140.).abs() < 0.01);
}

// Extra-bold Mincho tapers the left ends of the diagonal strokes.
// Keep the stem upright and independent of the advance.
fn mincho_vertical_kana(
    path: &mut PathBuilder,
    ch: char,
    pen: f32,
    em: f32,
    width: f32,
    full: bool,
) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        // Imported full-kana runs use a broad entry stroke. The small
        // tsu occupies the right side of its shortened vertical cell.
        'っ' if full => {
            p.move_to(23., 8.);
            p.cubic_to(28., 19., 42., 3., 68., 3.);
            p.cubic_to(85., 3., 95., 11., 95., 26.);
            p.cubic_to(95., 48., 80., 59., 43., 59.);
            p.line_to(43., 57.);
            p.cubic_to(66., 52., 82., 43., 82., 26.);
            p.quad_to(82., 9., 67., 10.);
            p.cubic_to(47., 11., 40., 29., 32., 23.);
            p.quad_to(22., 17., 23., 8.);
            p.close();
        }
        'に' if full => {
            // The upper brush turns back into the cell, leaving a
            // triangular gap above the wide, rounded lower stroke.
            p.move_to(14., 7.);
            p.cubic_to(24., 9., 37., 16., 33., 22.);
            p.cubic_to(26., 35., 22., 49., 25., 65.);
            p.quad_to(26., 69., 28., 64.);
            p.line_to(33., 49.);
            p.line_to(35., 50.);
            p.quad_to(30., 61., 32., 82.);
            p.cubic_to(33., 97., 11., 93., 11., 60.);
            p.cubic_to(11., 38., 29., 12., 14., 9.);
            p.close();
            p.move_to(41., 14.);
            p.cubic_to(55., 22., 76., 8., 82., 15.);
            p.cubic_to(87., 20., 88., 27., 82., 27.);
            p.quad_to(62., 26., 49., 39.);
            p.line_to(47., 38.);
            p.quad_to(51., 31., 56., 26.);
            p.quad_to(45., 24., 41., 16.);
            p.close();
            p.move_to(41., 55.);
            p.cubic_to(38., 79., 68., 72., 78., 70.);
            p.cubic_to(88., 67., 99., 87., 76., 87.);
            p.cubic_to(49., 89., 33., 82., 39., 55.);
            p.close();
        }
        'し' if full => {
            p.move_to(15., 6.);
            p.cubic_to(23., 6., 41., 13., 37., 20.);
            p.cubic_to(31., 32., 29., 56., 29., 67.);
            p.cubic_to(29., 92., 59., 81., 87., 58.);
            p.line_to(88., 59.);
            p.cubic_to(75., 82., 59., 95., 39., 95.);
            p.quad_to(16., 95., 16., 67.);
            p.cubic_to(16., 40., 27., 12., 15., 8.);
            p.close();
        }
        'て' if full => {
            p.move_to(8., 16.);
            p.cubic_to(11., 29., 29., 15., 76., 12.);
            p.cubic_to(85., 7., 101., 28., 87., 25.);
            p.cubic_to(46., 15., 25., 75., 76., 74.);
            p.cubic_to(83., 73., 91., 91., 73., 91.);
            p.cubic_to(29., 91., 21., 53., 54., 25.);
            p.cubic_to(22., 27., 26., 40., 16., 34.);
            p.quad_to(6., 27., 8., 16.);
            p.close();
        }
        'ミ' => {
            for (x, y, dx, dy) in [
                (23., 10., 55., 24.),
                (26., 35., 50., 25.),
                (19., 61., 61., 31.),
            ] {
                let u = x + dx;
                let v = y + dy;
                p.move_to(x, y);
                p.cubic_to(x + 12., y - 1., u, y, u, v - 8.);
                p.cubic_to(u + 1., v + 1., u - 6., v + 3., u - 14., v - 3.);
                p.quad_to(x + 18., y + 6., x, y + 3.);
                p.close();
            }
        }
        'キ' => {
            p.move_to(31., 6.);
            p.cubic_to(41., 4., 58., 8., 55., 15.);
            p.quad_to(53., 19., 54., 23.);
            p.quad_to(61., 23., 69., 18.);
            p.cubic_to(80., 18., 88., 28., 77., 31.);
            p.line_to(55., 36.);
            p.line_to(56., 46.);
            p.quad_to(69., 45., 77., 40.);
            p.cubic_to(92., 40., 101., 54., 83., 56.);
            p.line_to(58., 58.);
            p.cubic_to(59., 70., 68., 94., 56., 94.);
            p.cubic_to(44., 94., 45., 88., 44., 61.);
            p.quad_to(32., 63., 20., 69.);
            p.quad_to(9., 71., 7., 51.);
            p.quad_to(13., 58., 43., 49.);
            p.line_to(42., 38.);
            p.cubic_to(25., 44., 18., 44., 14., 26.);
            p.quad_to(20., 31., 40., 25.);
            p.quad_to(40., 10., 31., 8.);
            p.close();
        }
        _ => return false,
    }
    let transform =
        Transform::from_row(em * width / 100., 0., 0., em / 100., -em * width * 0.5, pen);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn mincho_kana_stay_in_their_vertical_cell() {
    for ch in ['ミ', 'キ', 'っ', 'し', 'て', 'に'] {
        let bounds = |width| {
            let mut p = PathBuilder::new();
            assert!(mincho_vertical_kana(&mut p, ch, 20., 100., width, true));
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let b = bounds(1.);
        if ch == 'っ' {
            assert!(b.bottom() < 82.);
        }
        if ('ぁ'..='ん').contains(&ch) {
            assert!(!mincho_vertical_kana(
                &mut PathBuilder::new(),
                ch,
                20.,
                100.,
                1.,
                false
            ));
        }
        assert!(b.top() > 20. && b.bottom() < 120.);
        assert!(b.left() > -50. && b.right() < 50.);
        assert_eq!(b.width() / 2., bounds(0.5).width());
    }
}

// In extra-bold vertical Mincho the 酉 component is narrow. Keep
// the two fine inner stems separate even at heavy display weights.
fn mincho_hai(path: &mut PathBuilder, top: f32, em: f32, width: f32) {
    let mut p = PathBuilder::new();
    let mut stroke = |points: &[(f32, f32)]| {
        p.move_to(points[0].0, points[0].1);
        for &(x, y) in &points[1..] {
            p.line_to(x, y);
        }
        p.close();
    };
    stroke(&[
        (5., 10.),
        (37., 10.),
        (43., 4.),
        (52., 12.),
        (51., 13.),
        (7., 13.),
    ]);
    stroke(&[
        (18., 12.),
        (26., 12.),
        (26., 46.),
        (24., 57.),
        (19., 68.),
        (18., 67.),
        (21., 51.),
        (21., 27.),
        (18., 27.),
    ]);
    stroke(&[
        (29., 12.),
        (37., 12.),
        (37., 27.),
        (35., 27.),
        (35., 57.),
        (43., 57.),
        (43., 65.),
        (34., 65.),
        (30., 62.),
    ]);
    stroke(&[
        (9., 21.),
        (20., 26.),
        (39., 26.),
        (44., 20.),
        (52., 27.),
        (49., 30.),
        (49., 93.),
        (37., 96.),
        (37., 89.),
        (21., 89.),
        (21., 94.),
        (9., 97.),
    ]);
    // Counter-wind the windows without cutting the inner stems.
    p.move_to(18., 29.);
    p.line_to(18., 67.);
    p.line_to(21., 68.);
    p.line_to(21., 74.);
    p.line_to(37., 74.);
    p.line_to(37., 66.);
    p.line_to(39., 66.);
    p.line_to(39., 29.);
    p.close();
    p.move_to(21., 77.);
    p.line_to(21., 86.);
    p.line_to(37., 86.);
    p.line_to(37., 77.);
    p.close();
    p.move_to(53., 11.);
    p.line_to(76., 11.);
    p.line_to(83., 5.);
    p.line_to(96., 14.);
    p.line_to(92., 18.);
    p.line_to(92., 46.);
    p.line_to(78., 49.);
    p.line_to(78., 45.);
    p.line_to(68., 45.);
    p.line_to(68., 75.);
    p.quad_to(68., 79., 72., 79.);
    p.line_to(82., 79.);
    p.quad_to(87., 79., 90., 63.);
    p.line_to(91., 63.);
    p.quad_to(91., 77., 97., 80.);
    p.cubic_to(99., 92., 91., 94., 73., 94.);
    p.quad_to(54., 94., 54., 83.);
    p.line_to(54., 38.);
    p.line_to(67., 42.);
    p.line_to(78., 42.);
    p.line_to(78., 14.);
    p.line_to(55., 14.);
    p.close();
    let sx = em * width / 100.;
    let transform = Transform::from_row(sx, 0., 0., em / 100., -50. * sx, top);
    if let Some(outline) = p.finish().and_then(|p| p.transform(transform)) {
        path.push_path(&outline);
    }
}

#[test]
fn vertical_mincho_keeps_the_two_components_apart() {
    let mut p = PathBuilder::new();
    mincho_hai(&mut p, 0., 100., 1.);
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &p.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::from_translate(50., 0.),
        None,
    );
    for x in [12, 23, 32, 45, 60] {
        assert_eq!(image.pixel(x, 50).unwrap().alpha(), 255);
    }
    for x in [19, 28, 37, 52, 75] {
        assert_eq!(image.pixel(x, 50).unwrap().alpha(), 0);
    }
    assert_eq!(image.pixel(28, 80).unwrap().alpha(), 0);
}

// The extra-bold vertical corners use a square stem and a thick bar.
// The pen already points to the start of the shortened punctuation cell.
fn mincho_corner(path: &mut PathBuilder, ch: char, pen: f32, size: f32, width: f32) -> bool {
    let sign = match ch {
        '「' => 1.,
        '」' => -1.,
        _ => return false,
    };
    let x = |u: f32| sign * u * size * width;
    let y = |v: f32| pen + size * if sign > 0. { 0.06 + v } else { 0.28 - v };
    path.move_to(x(-0.275), y(0.));
    path.line_to(x(0.445), y(0.));
    path.line_to(x(0.445), y(0.28));
    path.line_to(x(0.345), y(0.28));
    path.line_to(x(0.345), y(0.1));
    path.line_to(x(-0.275), y(0.1));
    path.close();
    true
}

#[test]
fn extra_bold_corners_mirror_inside_the_reduced_vertical_cell() {
    let bounds = |ch, width| {
        let mut p = PathBuilder::new();
        assert!(mincho_corner(&mut p, ch, 20., 100., width));
        p.finish().unwrap().compute_tight_bounds().unwrap()
    };
    let open = bounds('「', 1.);
    let close = bounds('」', 1.);
    assert_eq!(open.left(), -close.right());
    assert_eq!(open.right(), -close.left());
    assert_eq!(close.top(), 20.);
    assert!(open.bottom() <= 20. + 100. - converted_spacing('「', 100.).1);
    assert_eq!(bounds('「', 0.5).width(), open.width() * 0.5);
    assert!(!mincho_corner(&mut PathBuilder::new(), '（', 0., 100., 1.));
}

// Vertical extra-bold Mincho keeps a full cell for percentage signs.
// Its counters have thick sides and fine hairlines at the poles.
fn mincho_number(path: &mut PathBuilder, ch: char, pen: f32, size: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    let mut ring = |x, y, rx, ry, inner: f32, height| {
        gothic_oval(&mut p, (x, y), rx, ry);
        gothic_oval(&mut p, (x, y), -inner, height);
    };
    match ch {
        '０' => ring(0., 50., 28.3, 37., 11.3, 33.5),
        '％' | '%' => {
            ring(-15.5, 28.5, 17.7, 17.2, 6.2, 14.2);
            ring(18.5, 71.5, 17.7, 17.2, 6.2, 14.2);
            p.move_to(-38., 85.);
            p.line_to(35., 12.);
            p.line_to(38., 15.);
            p.line_to(-35., 88.);
            p.close();
        }
        '１' => {
            p.move_to(-20., 20.);
            p.quad_to(-9., 20., 1., 13.);
            p.line_to(7., 13.);
            p.line_to(7., 77.);
            p.quad_to(7., 83., 17., 83.);
            p.line_to(17., 87.);
            p.line_to(-20., 87.);
            p.line_to(-20., 83.);
            p.quad_to(-11., 83., -11., 77.);
            p.line_to(-11., 29.);
            p.quad_to(-11., 24., -20., 24.);
            p.close();
        }
        '２' => {
            p.move_to(-25., 31.);
            p.cubic_to(-19., 5., 24., 9., 24., 34.);
            p.cubic_to(24., 51., 1., 54., -14., 71.);
            p.line_to(10., 71.);
            p.quad_to(18., 71., 22., 61.);
            p.line_to(26., 61.);
            p.line_to(21., 86.);
            p.line_to(-25., 86.);
            p.line_to(-25., 76.);
            p.cubic_to(-17., 63., 7., 47., 6., 30.);
            p.cubic_to(5., 15., -8., 13., -13., 22.);
            p.cubic_to(0., 36., -22., 49., -25., 34.);
            p.close();
        }
        _ => return false,
    }
    let transform = Transform::from_row(size * width / 100., 0., 0., size / 100., 0., pen);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn vertical_mincho_percent_scales_around_the_column_with_open_counters() {
    for ch in ['%', '％'] {
        let mut p = PathBuilder::new();
        assert!(mincho_number(&mut p, ch, 10., 100., 2.));
        let mut image = tiny_skia::Pixmap::new(200, 120).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(100., 0.),
            None,
        );
        for (x, y) in [(69, 38), (137, 81)] {
            assert_eq!(image.pixel(x, y).unwrap().alpha(), 0);
            assert_eq!(image.pixel(x + 22, y).unwrap().alpha(), 255);
        }
        assert_eq!(image.pixel(100, 60).unwrap().alpha(), 255);
    }
    assert!(!mincho_number(&mut PathBuilder::new(), '0', 0., 100., 1.));
}

// Keep the proportional advance of the substitute, but give the
// horizontal kana their broad shoulders and fine return strokes.
fn mincho_row_kana(path: &mut PathBuilder, ch: char, left: f32, em: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'お' => {
            // The descending stem and the return form a small counter.
            p.move_to(20., 6.);
            p.cubic_to(23., 4., 41., 9., 38., 15.);
            p.cubic_to(32., 30., 36., 64., 36., 82.);
            p.cubic_to(36., 90., 26., 103., 23., 89.);
            p.quad_to(21., 82., 15., 79.);
            p.quad_to(7., 89., 2., 67.);
            p.cubic_to(13., 76., 24., 56., 42., 48.);
            p.cubic_to(64., 38., 86., 48., 86., 67.);
            p.cubic_to(86., 85., 66., 97., 44., 87.);
            p.line_to(44., 86.);
            p.cubic_to(75., 91., 78., 53., 55., 52.);
            p.cubic_to(42., 51., 28., 63., 18., 77.);
            p.line_to(23., 79.);
            p.quad_to(26., 53., 24., 13.);
            p.quad_to(24., 10., 20., 7.);
            p.close();
            p.move_to(6., 29.);
            p.quad_to(17., 36., 44., 23.);
            p.cubic_to(47., 19., 59., 29., 52., 33.);
            p.quad_to(11., 55., 6., 29.);
            p.close();
            p.move_to(56., 15.);
            p.cubic_to(81., 16., 89., 33., 83., 39.);
            p.cubic_to(80., 42., 77., 34., 60., 38.);
            p.line_to(60., 36.);
            p.quad_to(77., 30., 56., 17.);
            p.close();
        }
        'み' => {
            p.move_to(8., 10.);
            p.cubic_to(16., 22., 30., 11., 41., 9.);
            p.cubic_to(47., 6., 59., 16., 54., 21.);
            p.cubic_to(46., 28., 42., 64., 20., 80.);
            p.cubic_to(8., 87., -6., 74., 2., 58.);
            p.cubic_to(18., 28., 70., 44., 83., 62.);
            p.cubic_to(91., 75., 81., 80., 69., 70.);
            p.cubic_to(46., 52., 20., 40., 10., 61.);
            p.cubic_to(6., 72., 15., 75., 22., 61.);
            p.quad_to(30., 43., 35., 20.);
            p.cubic_to(26., 21., 15., 42., 8., 10.);
            p.close();
            p.move_to(57., 28.);
            p.cubic_to(69., 26., 83., 36., 78., 43.);
            p.cubic_to(72., 52., 76., 86., 27., 93.);
            p.line_to(27., 91.);
            p.cubic_to(57., 75., 62., 54., 62., 38.);
            p.quad_to(62., 32., 57., 30.);
            p.close();
        }
        'も' => {
            p.move_to(17., 5.);
            p.cubic_to(23., 3., 43., 8., 38., 15.);
            p.cubic_to(28., 26., 8., 77., 34., 80.);
            p.cubic_to(57., 84., 67., 68., 55., 44.);
            p.line_to(57., 43.);
            p.cubic_to(84., 66., 74., 97., 31., 93.);
            p.cubic_to(-9., 89., 22., 31., 22., 12.);
            p.quad_to(22., 8., 17., 7.);
            p.close();
            p.move_to(2., 16.);
            p.quad_to(7., 30., 45., 23.);
            p.cubic_to(61., 25., 55., 41., 35., 39.);
            p.quad_to(0., 40., 2., 16.);
            p.close();
            p.move_to(9., 37.);
            p.cubic_to(1., 49., 19., 54., 36., 50.);
            p.line_to(35., 45.);
            p.cubic_to(56., 52., 52., 69., 27., 66.);
            p.cubic_to(3., 66., -8., 51., 9., 37.);
            p.close();
        }
        'う' => {
            p.move_to(12., 5.);
            p.cubic_to(26., 11., 47., 0., 50., 14.);
            p.cubic_to(53., 25., 37., 17., 16., 27.);
            p.line_to(15., 25.);
            p.line_to(27., 18.);
            p.quad_to(14., 18., 12., 5.);
            p.close();
            p.move_to(0., 33.);
            p.cubic_to(8., 47., 32., 18., 53., 33.);
            p.cubic_to(72., 46., 63., 96., 9., 93.);
            p.line_to(9., 91.);
            p.cubic_to(44., 83., 53., 46., 42., 39.);
            p.cubic_to(31., 32., 17., 53., 10., 50.);
            p.quad_to(1., 47., 0., 33.);
            p.close();
        }
        _ => return false,
    }
    let s = em / 100.;
    let x = left
        + match ch {
            'も' => 3. * s,
            'み' => 8. * s,
            _ => 0.,
        };
    let transform = Transform::from_row(s, 0., 0., s, x, -0.88 * em);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn row_kana_keep_the_baseline_and_proportional_width() {
    for ch in ['も', 'う', 'み', 'お'] {
        let mut p = PathBuilder::new();
        assert!(mincho_row_kana(&mut p, ch, 20., 100.));
        let b = p.finish().unwrap().compute_tight_bounds().unwrap();
        let limit = if matches!(ch, 'も' | 'う') {
            100.
        } else {
            120.
        };
        assert!(b.left() >= 20. && b.right() <= limit);
        assert!(b.top() >= -88. && b.bottom() > 0. && b.bottom() < 12.);
    }
}

// The extra-bold Mincho substitute's default vertical dots are too
// light. Both writing directions use the same diameter and pitch.
fn mincho_ellipsis(builder: &mut PathBuilder, pen: f32, size: f32, vertical: bool) {
    let radius = size * 0.1;
    if vertical {
        vertical_ellipsis(builder, pen, size, radius);
    } else {
        for dot in 0..3 {
            builder.push_circle(pen + (dot as f32 + 0.5) * size / 3., -size * 0.38, radius);
        }
    }
}

#[test]
fn extra_bold_mincho_dots_span_one_fifth_em_in_either_direction() {
    for vertical in [true, false] {
        let mut builder = PathBuilder::new();
        mincho_ellipsis(&mut builder, 20., 150., vertical);
        let dots = builder.finish().unwrap().bounds();
        let expected = if vertical {
            [-15., 30., 15., 160.]
        } else {
            [30., -72., 160., -42.]
        };
        let actual = [dots.left(), dots.top(), dots.right(), dots.bottom()];
        for (a, b) in actual.into_iter().zip(expected) {
            assert!((a - b).abs() < 0.0001);
        }
    }
}

#[test]
fn bold_vertical_dots_preserve_the_cell_center_and_pitch() {
    let mut builder = PathBuilder::new();
    vertical_ellipsis(&mut builder, 20., 150., 150. * 0.08);
    let dots = builder.finish().unwrap().bounds();
    assert_eq!((dots.left(), dots.right()), (-12., 12.));
    assert_eq!((dots.top(), dots.bottom()), (33., 157.));
}

#[test]
fn vertical_seal_dots_keep_their_own_cell_after_small_vowels() {
    let mut builder = PathBuilder::new();
    let pen = 150. - 150. * seal_advance_reduction('ぁ');
    assert_eq!(pen, 108.);
    vertical_ellipsis(&mut builder, pen, 150., 150. / 15.);
    let dots = builder.finish().unwrap().bounds();
    assert_eq!((dots.left(), dots.right()), (-10., 10.));
    assert_eq!((dots.top(), dots.bottom()), (123., 243.));
    assert!(!seal_small_vowel('あ'));
    assert_eq!(seal_advance_reduction('ァ'), 0.4);
}

fn seal_advance_reduction(ch: char) -> f32 {
    match ch {
        c if seal_small_vowel(c) => 0.28,
        'っ' | 'ゃ' | 'ゅ' | 'ょ' | 'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ッ' | 'ャ' | 'ュ'
        | 'ョ' => 0.40,
        '一'..='鿿' | '…' => 0.03,
        'ぁ'..='ヿ' => 0.13,
        _ => 0.,
    }
}

// In mixed vertical paragraphs short, open kana can share their
// bearings. Keep the normal pitch before a full-height character.
fn seal_paragraph_trim(ch: char, next: Option<char>) -> f32 {
    // The round kana can sit closer to the open lower edge of 前.
    // Keep the regular kanji pitch at the end of a column.
    if ch == '前' && next == Some('の') {
        return 0.16;
    }
    if ch == 'じ' && matches!(next, Some('一'..='鿿')) {
        return 0.03;
    }
    if matches!(next, Some('ぁ'..='ん')) {
        match ch {
            'い' if matches!(next, Some('つ' | 'い' | 'こ')) => return 0.25,
            'て' if next == Some('を') => return 0.18,
            'え' if next == Some('ば') => return 0.07,
            'つ' => return 0.23,
            'そ' => return 0.19,
            _ => {}
        }
    }
    seal_advance_reduction(ch)
}

// The substitute's small katakana a descends into the following
// prolonged sound mark. Adjust the ink bearings and mark width
// independently of the pair's advance, including across run boundaries.
fn seal_vowel_ink(line: &str, index: usize) -> (f32, f32, f32) {
    let tail = line.get(index..).unwrap_or_default();
    if tail.starts_with("ァー") {
        (0.035, -0.13, 1.)
    } else if tail.starts_with('ー') && line[..index].ends_with('ァ') {
        (0., 0.06, 0.82)
    } else {
        (0., 0., 1.)
    }
}

#[test]
fn seal_small_a_clears_the_long_mark_in_the_same_column() {
    let column = "ラァー";
    let (x, y, _) = seal_vowel_ink(column, "ラ".len());
    let (_, mark, width) = seal_vowel_ink(column, "ラァ".len());
    assert!(x > 0. && mark - y > 0.18 && width < 1.);
    for (text, index) in [
        (column, 0),
        ("アー", "ア".len()),
        ("ァ\nー", 0),
        ("アー", 0),
    ] {
        assert_eq!(seal_vowel_ink(text, index), (0., 0., 1.));
    }
}

// Between two full-height ideographs the particle sits lower in
// its cell. Keep the normal bearing next to punctuation or kana.
fn seal_particle_inset(previous: Option<char>, next: Option<char>) -> f32 {
    if matches!((previous, next), (Some('一'..='鿿'), Some('一'..='鿿'))) {
        0.065
    } else {
        0.
    }
}

#[test]
fn seal_particle_leading_depends_on_both_neighbors() {
    assert!(seal_particle_inset(Some('山'), Some('見')) > 0.);
    for pair in [
        (None, Some('見')),
        (Some('山'), None),
        (Some('山'), Some('…')),
        (Some('て'), Some('見')),
    ] {
        assert_eq!(seal_particle_inset(pair.0, pair.1), 0.);
    }
}

// In a proportional column a kana-to-kanji transition leaves extra
// leading on the first ideograph. Reclaim it for the speech radical
// of the next one without shortening the following advance.
fn seal_speech_inset(before: &str) -> f32 {
    let mut chars = before.chars().rev();
    if matches!(
        (chars.next(), chars.next()),
        (Some('一'..='鿿'), Some('ぁ'..='ん'))
    ) {
        -0.05
    } else {
        0.
    }
}

#[test]
fn speech_radical_reclaims_leading_only_after_a_kana_transition() {
    assert_eq!(seal_speech_inset("に山"), -0.05);
    for before in ["", "山", "川山", "に", "に\n山"] {
        assert_eq!(seal_speech_inset(before), 0.);
    }
}

// Short kana leave less leading space than a preceding ideograph.
fn seal_paragraph_inset(ch: char, previous: Option<char>) -> f32 {
    match (ch, previous) {
        ('じ', Some('一'..='鿿')) => 0.095,
        ('げ', Some('一'..='鿿')) => 0.13,
        ('誓', Some('を')) | ('さ', Some('な')) => 0.07,
        ('な', Some('ぁ'..='ん')) => 0.045,
        ('る', Some('ね' | 'げ')) => 0.03,
        _ => 0.,
    }
}

#[test]
fn seal_kana_bearings_do_not_carry_across_columns() {
    assert!(seal_paragraph_inset('な', Some('に')) > 0.);
    assert_eq!(seal_paragraph_inset('な', None), 0.);
    assert_eq!(seal_paragraph_inset('な', Some('山')), 0.);
    assert!(seal_paragraph_inset('る', Some('ね')) > 0.);
    assert_eq!(seal_paragraph_inset('る', None), 0.);
    assert!(seal_paragraph_inset('げ', Some('山')) > seal_paragraph_inset('げ', Some('あ')));
    assert!(seal_paragraph_inset('じ', Some('山')) > seal_paragraph_inset('じ', None));
    assert!(seal_paragraph_inset('さ', Some('な')) > seal_paragraph_inset('さ', None));
}

// The CR face centers full-size ink vertically. Small kana remain
// on the right side of the same cell, without reducing the advance.
fn fixed_seal_letter(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    if let Some(strokes) = fixed_seal_strokes(ch, em) {
        let (dx, dy) = match ch {
            'っ' | 'れ' => (2.7, 0.),
            'こ' | 'か' => (2.7, 0.7),
            'て' => (2., 0.),
            'ち' => (-2., 0.7),
            '緒' => (-2.7, 0.7),
            'ず' => (-3.3, 0.),
            _ => (0., 0.),
        };
        let scale = em / 100.;
        let transform = Transform::from_row(
            scale * width,
            0.,
            0.,
            scale,
            (dx - 50.) * scale * width,
            top + dy * scale,
        );
        let Some(outline) = strokes.transform(transform) else {
            return false;
        };
        path.push_path(&outline);
        return true;
    }
    let (dx, dy) = match ch {
        '…' => {
            vertical_ellipsis(path, top, em, em / 15.);
            return true;
        }
        'け' => return seal_brush_kana(path, ch, top + 0.05 * em, em, width),
        '受' | '取' => (0.023, 0.075),
        '持' => (0., 0.033),
        '気' => (0., 0.007),
        'に' => (0.015, -0.005),
        '幸' => (0.02, -0.035),
        'ら' => (0.02, 0.),
        'い' => (0.025, 0.035),
        'の' | 'と' => (0., 0.025),
        'は' => (-0.007, 0.012),
        _ => (0., 0.055),
    };
    let mut ink = PathBuilder::new();
    let y = top + dy * em;
    let drawn = if matches!(ch, '気' | '持') {
        seal_display_kana(&mut ink, ch, y, em, width)
    } else {
        seal_paragraph_letter(&mut ink, ch, y, em, width)
    };
    if !drawn {
        return false;
    }
    let Some(outline) = ink
        .finish()
        .and_then(|p| p.transform(Transform::from_translate(dx * em * width, 0.)))
    else {
        return false;
    };
    path.push_path(&outline);
    true
}

fn fixed_seal_strokes(ch: char, em: f32) -> Option<Path> {
    let mut p = PathBuilder::new();
    match ch {
        '私' => {
            p.move_to(15., 25.);
            p.quad_to(31., 26., 44., 13.);
            p.move_to(13., 44.);
            p.line_to(44., 40.);
            p.move_to(30., 23.);
            p.line_to(30., 86.);
            p.move_to(29., 48.);
            p.quad_to(23., 60., 10., 65.);
            p.move_to(32., 52.);
            p.line_to(39., 60.);
            p.move_to(68., 26.);
            p.line_to(65., 32.);
            p.move_to(58., 42.);
            p.cubic_to(40., 85., 69., 80., 84., 66.);
            p.move_to(76., 46.);
            p.quad_to(88., 61., 89., 72.);
        }
        '償' => {
            p.move_to(31., 13.);
            p.quad_to(23., 28., 7., 28.);
            p.move_to(21., 23.);
            p.line_to(19., 34.);
            p.move_to(19., 46.);
            p.line_to(19., 86.);
            for x in [44., 60., 80.] {
                p.move_to(x, 12.);
                p.line_to(if x > 70. { x - 5. } else { x + 2. }, 20.);
            }
            p.move_to(33., 36.);
            p.cubic_to(28., 17., 103., 15., 87., 36.);
            p.move_to(46., 40.);
            p.cubic_to(44., 29., 47., 31., 60., 31.);
            p.quad_to(78., 30., 74., 39.);
            p.close();
            p.move_to(80., 54.);
            p.cubic_to(79., 45., 74., 48., 47., 48.);
            p.quad_to(40., 47., 41., 68.);
            p.quad_to(42., 75., 72., 73.);
            p.quad_to(81., 73., 81., 64.);
            for y in [56., 64.] {
                p.move_to(52., y);
                p.line_to(68., y);
            }
            p.move_to(51., 76.);
            p.quad_to(49., 83., 33., 86.);
            p.move_to(72., 76.);
            p.quad_to(73., 85., 89., 86.);
        }
        'ち' => {
            p.move_to(18., 36.);
            p.quad_to(42., 30., 82., 31.);
            p.move_to(48., 15.);
            p.quad_to(41., 21., 46., 23.);
            p.move_to(43., 29.);
            p.quad_to(22., 70., 40., 54.);
            p.move_to(55., 50.);
            p.cubic_to(99., 50., 83., 85., 34., 81.);
        }
        'っ' => {
            p.move_to(31., 37.);
            p.line_to(36., 36.);
            p.move_to(49., 36.);
            p.cubic_to(100., 28., 83., 68., 48., 71.);
        }
        'て' => {
            p.move_to(12., 34.);
            p.line_to(18., 30.);
            p.move_to(31., 28.);
            p.quad_to(62., 22., 81., 24.);
            p.move_to(54., 37.);
            p.cubic_to(17., 63., 48., 85., 73., 82.);
        }
        'こ' => {
            p.move_to(22., 25.);
            p.line_to(28., 21.);
            p.move_to(43., 21.);
            p.quad_to(83., 18., 61., 30.);
            p.move_to(21., 55.);
            p.cubic_to(5., 85., 62., 80., 76., 73.);
        }
        'れ' => {
            p.move_to(31., 17.);
            p.quad_to(34., 72., 25., 82.);
            p.move_to(13., 35.);
            p.line_to(31., 30.);
            p.move_to(11., 68.);
            p.cubic_to(40., 39., 75., 6., 69., 35.);
            p.move_to(68., 50.);
            p.cubic_to(60., 91., 84., 81., 87., 69.);
        }
        'か' => {
            p.move_to(15., 41.);
            p.line_to(20., 37.);
            p.move_to(33., 34.);
            p.quad_to(64., 29., 59., 46.);
            p.move_to(56., 61.);
            p.quad_to(47., 88., 35., 79.);
            p.move_to(33., 17.);
            p.cubic_to(42., 24., 28., 70., 10., 78.);
            p.move_to(66., 28.);
            p.quad_to(79., 34., 84., 52.);
        }
        'ず' => {
            p.move_to(11., 32.);
            p.quad_to(47., 26., 81., 31.);
            p.move_to(55., 14.);
            p.cubic_to(61., 23., 62., 77., 55., 81.);
            p.quad_to(48., 89., 36., 88.);
            p.move_to(28., 56.);
            p.cubic_to(41., 26., 83., 59., 35., 68.);
            p.move_to(77., 9.);
            p.line_to(84., 21.);
            p.move_to(86., 5.);
            p.line_to(96., 16.);
        }
        '一' => {
            p.move_to(10., 53.);
            p.line_to(16., 51.);
            p.move_to(30., 50.);
            p.quad_to(68., 45., 89., 49.);
        }
        '緒' => {
            p.move_to(28., 16.);
            p.cubic_to(-6., 37., 39., 37., 37., 25.);
            p.move_to(38., 30.);
            p.cubic_to(-22., 67., 72., 63., 26., 40.);
            p.move_to(27., 60.);
            p.line_to(26., 86.);
            p.move_to(16., 67.);
            p.line_to(11., 80.);
            p.move_to(38., 67.);
            p.line_to(42., 79.);
            p.move_to(48., 25.);
            p.line_to(81., 22.);
            p.move_to(65., 14.);
            p.line_to(65., 36.);
            p.move_to(45., 39.);
            p.line_to(49., 39.);
            p.move_to(58., 39.);
            p.line_to(94., 38.);
            p.move_to(86., 30.);
            p.quad_to(61., 60., 46., 64.);
            p.move_to(60., 57.);
            p.quad_to(90., 48., 88., 62.);
            p.line_to(87., 80.);
            p.quad_to(84., 87., 59., 82.);
            p.close();
            p.move_to(67., 69.);
            p.line_to(76., 69.);
        }
        'せ' => {
            p.move_to(12., 47.);
            p.quad_to(28., 40., 88., 42.);
            p.move_to(33., 18.);
            p.line_to(32., 27.);
            p.move_to(31., 44.);
            p.cubic_to(25., 75., 23., 87., 73., 77.);
            p.move_to(68., 17.);
            p.quad_to(72., 52., 56., 61.);
        }
        _ => return None,
    }
    p.finish()?.stroke(
        &tiny_skia::Stroke {
            width: match ch {
                '緒' | '償' => 7.5,
                'て' | 'っ' | 'ず' => 8.5,
                _ => 9.5,
            },
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        },
        (em / 100.).max(1.),
    )
}

#[test]
fn fixed_seal_small_tsu_keeps_the_full_cell_bearing() {
    let bounds = |ch| {
        let mut p = PathBuilder::new();
        assert!(fixed_seal_letter(&mut p, ch, 0., 100., 1.));
        p.finish().unwrap().compute_tight_bounds().unwrap()
    };
    assert!(bounds('っ').top() > bounds('つ').top());
    assert!(bounds('っ').width() < bounds('つ').width());
    assert!(bounds('っ').left() > bounds('つ').left());
    for ch in [
        'け', '受', '取', '気', '持', '…', 'て', 'っ', 'ず', '一', 'こ', 'れ', 'か', 'ち', '緒',
        '私', '償', 'せ', '幸',
    ] {
        let b = bounds(ch);
        assert!(b.top() >= 0. && b.bottom() <= 100., "{ch}: {b:?}");
    }
}

// The thread radical has two open counters. Its left and right
// dots are detached from the center stroke even at narrow widths.
fn seal_thread_radical(p: &mut PathBuilder, spread: f32) {
    let x = |v: f32| 22. + (v - 22.) * spread;
    p.move_to(x(24.), 9.);
    p.cubic_to(x(-8.), 29., x(49.), 41., x(32.), 18.);
    p.move_to(x(22.), 32.);
    p.cubic_to(x(8.), 32., x(6.), 52., x(22.), 55.);
    p.cubic_to(x(37.), 56., x(39.), 32., x(22.), 32.);
    p.move_to(x(22.), 55.);
    p.line_to(x(21.), 80.);
    p.move_to(x(10.), 63.);
    p.line_to(x(6.), 77.);
    p.move_to(x(33.), 63.);
    p.line_to(x(36.), 71.);
}

// In a compact vertical seal paragraph the brush lifts between
// strokes. Keep the broken crossbars separate from the downstrokes.
fn seal_paragraph_letter(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'が' => {
            // Separate the lead-in from the descending stem and lift
            // the brush before the hook. The voicing marks lean right.
            p.move_to(15., 36.);
            p.line_to(20., 33.);
            p.move_to(37., 13.);
            p.cubic_to(50., 24., 21., 69., 10., 72.);
            p.move_to(36., 32.);
            p.quad_to(67., 28., 58., 44.);
            p.move_to(56., 57.);
            p.quad_to(42., 82., 34., 74.);
            p.move_to(67., 25.);
            p.quad_to(79., 34., 85., 51.);
            p.move_to(72., 11.);
            p.line_to(81., 22.);
            p.move_to(84., 7.);
            p.line_to(92., 18.);
        }
        '受' => {
            p.move_to(19., 10.);
            p.quad_to(57., 10., 73., 2.);
            p.move_to(30., 19.);
            p.line_to(34., 22.);
            p.move_to(45., 18.);
            p.line_to(48., 20.);
            p.move_to(74., 13.);
            p.line_to(61., 22.);
            p.move_to(14., 43.);
            p.quad_to(11., 33., 21., 32.);
            p.move_to(32., 31.);
            p.cubic_to(69., 28., 88., 22., 78., 43.);
            p.move_to(32., 45.);
            p.cubic_to(57., 35., 78., 45., 21., 73.);
            p.line_to(12., 74.);
            p.move_to(36., 53.);
            p.quad_to(53., 71., 87., 72.);
        }
        '取' => {
            p.move_to(9., 9.);
            p.quad_to(32., 6., 87., 7.);
            p.move_to(19., 12.);
            p.line_to(16., 60.);
            p.move_to(18., 25.);
            p.line_to(32., 24.);
            p.move_to(18., 41.);
            p.line_to(28., 40.);
            p.move_to(43., 11.);
            p.line_to(43., 16.);
            p.move_to(43., 29.);
            p.line_to(43., 75.);
            p.move_to(9., 62.);
            p.line_to(41., 54.);
            p.move_to(56., 28.);
            p.cubic_to(68., 16., 99., 22., 55., 68.);
            p.move_to(56., 40.);
            p.line_to(59., 43.);
            p.move_to(66., 51.);
            p.quad_to(76., 63., 89., 66.);
        }
        '声' => seal_voice_strokes(&mut p),
        '奇' => {
            p.move_to(30., 18.);
            p.quad_to(56., 15., 80., 17.);
            p.move_to(53., 7.);
            p.quad_to(48., 27., 28., 32.);
            p.move_to(68., 27.);
            p.line_to(80., 31.);
            p.move_to(14., 44.);
            p.line_to(24., 43.);
            p.move_to(39., 42.);
            p.line_to(93., 42.);
            p.move_to(72., 42.);
            p.cubic_to(81., 42., 81., 69., 68., 80.);
            p.move_to(31., 71.);
            p.cubic_to(28., 54., 29., 52., 39., 53.);
            p.cubic_to(55., 50., 62., 53., 55., 69.);
            p.close();
        }
        '組' => {
            seal_thread_radical(&mut p, 1.);
            p.move_to(54., 14.);
            p.quad_to(49., 14., 54., 30.);
            p.line_to(51., 77.);
            p.move_to(65., 14.);
            p.quad_to(86., 12., 84., 24.);
            p.move_to(84., 39.);
            p.line_to(85., 76.);
            for y in [34., 54.] {
                p.move_to(54., y);
                p.line_to(71., y);
            }
            p.move_to(41., 79.);
            p.quad_to(67., 72., 94., 79.);
        }
        '織' => {
            seal_thread_radical(&mut p, 0.78);
            p.move_to(43., 15.);
            p.line_to(66., 14.);
            p.move_to(54., 7.);
            p.line_to(54., 13.);
            p.move_to(41., 23.);
            p.line_to(45., 30.);
            p.move_to(63., 23.);
            p.line_to(58., 33.);
            p.move_to(39., 38.);
            p.quad_to(62., 35., 94., 34.);
            p.move_to(42., 51.);
            p.line_to(41., 71.);
            p.line_to(60., 71.);
            p.cubic_to(60., 54., 64., 43., 47., 48.);
            p.move_to(42., 59.);
            p.line_to(52., 58.);
            p.move_to(83., 11.);
            p.cubic_to(73., 12., 70., 61., 95., 75.);
            p.move_to(92., 19.);
            p.line_to(94., 21.);
            p.move_to(91., 45.);
            p.quad_to(78., 61., 70., 76.);
        }
        'げ' => {
            p.move_to(21., 19.);
            p.line_to(19., 28.);
            p.move_to(17., 40.);
            p.cubic_to(12., 70., 17., 88., 27., 68.);
            p.move_to(40., 34.);
            p.line_to(46., 33.);
            p.move_to(62., 31.);
            p.line_to(85., 30.);
            p.move_to(62., 16.);
            p.cubic_to(68., 32., 70., 72., 55., 80.);
            p.move_to(74., 9.);
            p.line_to(82., 20.);
            p.move_to(86., 5.);
            p.line_to(94., 16.);
        }
        'え' => {
            p.move_to(37., 10.);
            p.line_to(69., 15.);
            p.move_to(34., 35.);
            p.quad_to(55., 25., 76., 32.);
            p.move_to(28., 74.);
            p.quad_to(44., 64., 58., 46.);
            p.move_to(56., 49.);
            p.line_to(65., 54.);
            p.move_to(69., 69.);
            p.quad_to(84., 76., 94., 66.);
        }
        'ば' => {
            p.move_to(26., 14.);
            p.line_to(25., 20.);
            p.move_to(20., 34.);
            p.quad_to(15., 54., 21., 79.);
            p.move_to(39., 32.);
            p.line_to(45., 31.);
            p.move_to(51., 29.);
            p.line_to(93., 27.);
            p.move_to(72., 13.);
            p.cubic_to(73., 39., 93., 79., 58., 77.);
            p.move_to(48., 69.);
            p.cubic_to(36., 43., 82., 38., 96., 72.);
            p.move_to(81., 6.);
            p.line_to(89., 17.);
            p.move_to(92., 3.);
            p.line_to(100., 12.);
        }
        '上' => {
            p.move_to(49., 14.);
            p.quad_to(47., 34., 47., 74.);
            p.move_to(48., 41.);
            p.line_to(78., 41.);
            p.move_to(14., 77.);
            p.line_to(19., 77.);
            p.move_to(29., 76.);
            p.quad_to(44., 72., 91., 77.);
        }
        '様' => {
            p.move_to(24., 10.);
            p.quad_to(22., 34., 22., 80.);
            p.move_to(7., 29.);
            p.line_to(35., 27.);
            p.move_to(22., 37.);
            p.quad_to(17., 50., 4., 61.);
            p.move_to(22., 41.);
            p.line_to(33., 48.);
            p.move_to(50., 7.);
            p.line_to(53., 11.);
            p.move_to(78., 5.);
            p.quad_to(76., 18., 68., 19.);
            p.move_to(44., 21.);
            p.line_to(86., 19.);
            p.move_to(45., 32.);
            p.line_to(82., 30.);
            p.move_to(44., 44.);
            p.line_to(85., 42.);
            p.move_to(64., 21.);
            p.quad_to(65., 43., 63., 80.);
            p.move_to(47., 53.);
            p.line_to(49., 56.);
            p.move_to(41., 72.);
            p.line_to(61., 60.);
            p.move_to(80., 51.);
            p.quad_to(63., 61., 87., 73.);
        }
        '意' | '思' => {
            // The compact heart radical uses detached dots. Leave more
            // room above it under the taller sound radical.
            if ch == '意' {
                p.move_to(53., 11.);
                p.line_to(53., 17.);
                p.move_to(26., 20.);
                p.quad_to(51., 17., 81., 19.);
                p.move_to(39., 24.);
                p.line_to(43., 33.);
                p.move_to(67., 23.);
                p.line_to(62., 33.);
                p.move_to(17., 37.);
                p.quad_to(46., 34., 89., 36.);
                p.move_to(32., 60.);
                p.cubic_to(28., 43., 30., 43., 51., 44.);
                p.cubic_to(76., 43., 78., 42., 73., 59.);
                p.close();
                p.move_to(44., 52.);
                p.line_to(58., 52.);
                p.move_to(41., 69.);
                p.quad_to(34., 78., 39., 80.);
                p.move_to(50., 81.);
                p.quad_to(67., 86., 92., 82.);
            } else {
                p.move_to(33., 18.);
                p.quad_to(27., 20., 29., 47.);
                p.quad_to(30., 51., 39., 49.);
                p.quad_to(54., 47., 73., 50.);
                p.cubic_to(78., 18., 76., 16., 66., 17.);
                p.line_to(45., 17.);
                p.move_to(51., 20.);
                p.cubic_to(57., 24., 46., 38., 52., 47.);
                p.move_to(40., 34.);
                p.quad_to(52., 32., 64., 33.);
                p.move_to(41., 63.);
                p.line_to(36., 73.);
                p.cubic_to(51., 74., 64., 90., 91., 79.);
            }
            let dy = if ch == '意' { 6. } else { 0. };
            p.move_to(24., 61. + dy);
            p.quad_to(21., 74. + dy, 12., 77. + dy);
            for x in [58., 78.] {
                p.move_to(x, 63. + dy);
                p.line_to(x + 2., 67. + dy);
            }
        }
        'さ' => {
            p.move_to(15., 27.);
            p.line_to(20., 28.);
            p.move_to(37., 26.);
            p.quad_to(54., 26., 81., 21.);
            p.move_to(42., 7.);
            p.cubic_to(54., 14., 51., 29., 67., 42.);
            p.cubic_to(72., 53., 48., 38., 24., 50.);
            p.move_to(21., 64.);
            p.quad_to(31., 84., 75., 73.);
        }
        '誓' => {
            p.move_to(16., 16.);
            p.line_to(42., 15.);
            p.move_to(31., 10.);
            p.quad_to(33., 36., 28., 38.);
            p.move_to(14., 29.);
            p.line_to(41., 25.);
            p.move_to(55., 15.);
            p.quad_to(57., 25., 46., 36.);
            p.move_to(67., 15.);
            p.line_to(80., 11.);
            p.move_to(56., 23.);
            p.line_to(88., 23.);
            p.move_to(74., 24.);
            p.line_to(74., 36.);
            p.move_to(48., 36.);
            p.line_to(52., 43.);
            p.move_to(12., 48.);
            p.line_to(17., 48.);
            p.move_to(26., 47.);
            p.line_to(93., 46.);
            for y in [55., 64.] {
                p.move_to(29., y);
                p.line_to(75., y);
            }
            p.move_to(30., 73.);
            p.quad_to(43., 71., 72., 73.);
            p.quad_to(77., 75., 75., 86.);
            p.quad_to(53., 88., 28., 86.);
            p.quad_to(24., 83., 30., 73.);
        }
        'な' => {
            p.move_to(48., 8.);
            p.line_to(46., 12.);
            p.move_to(46., 17.);
            p.cubic_to(45., 23., 26., 45., 17., 52.);
            p.move_to(22., 22.);
            p.quad_to(36., 29., 60., 22.);
            p.move_to(78., 25.);
            p.quad_to(90., 30., 93., 44.);
            p.move_to(68., 39.);
            p.cubic_to(68., 67., 62., 81., 43., 74.);
            p.move_to(35., 66.);
            p.cubic_to(42., 51., 68., 55., 83., 76.);
        }
        'る' => {
            p.move_to(30., 8.);
            p.line_to(36., 8.);
            p.move_to(48., 8.);
            p.cubic_to(100., 2., 55., 24., 16., 42.);
            p.quad_to(50., 25., 67., 36.);
            p.move_to(78., 42.);
            p.cubic_to(96., 76., 42., 83., 27., 60.);
            p.move_to(33., 51.);
            p.quad_to(62., 44., 62., 69.);
        }
        '幸' => seal_happiness_strokes(&mut p),
        '全' => seal_zen_strokes(&mut p),
        'て' => {
            p.move_to(12., 16.);
            p.line_to(19., 14.);
            p.move_to(33., 14.);
            p.quad_to(55., 11., 74., 11.);
            p.cubic_to(55., 22., 17., 59., 75., 72.);
        }
        '委' => {
            p.move_to(23., 12.);
            p.quad_to(55., 11., 69., 6.);
            p.move_to(14., 25.);
            p.line_to(83., 23.);
            p.move_to(50., 12.);
            p.line_to(49., 38.);
            p.move_to(40., 25.);
            p.quad_to(32., 39., 10., 43.);
            p.move_to(57., 26.);
            p.quad_to(70., 40., 88., 41.);
            p.move_to(11., 54.);
            p.line_to(88., 52.);
            p.move_to(42., 45.);
            p.line_to(29., 65.);
            p.quad_to(64., 71., 82., 85.);
            p.move_to(70., 54.);
            p.quad_to(56., 83., 14., 86.);
        }
        'ね' => {
            p.move_to(29., 9.);
            p.quad_to(34., 42., 29., 77.);
            p.move_to(9., 37.);
            p.line_to(37., 26.);
            p.move_to(9., 67.);
            p.cubic_to(31., 34., 79., 4., 79., 48.);
            p.cubic_to(81., 91., 40., 75., 48., 63.);
            p.quad_to(62., 49., 88., 73.);
        }
        '福' => {
            p.move_to(20., 7.);
            p.quad_to(27., 21., 7., 25.);
            p.move_to(16., 23.);
            p.quad_to(54., 15., 6., 54.);
            p.move_to(22., 42.);
            p.line_to(21., 84.);
            p.move_to(24., 43.);
            p.line_to(36., 50.);
            p.move_to(44., 9.);
            p.line_to(89., 10.);
            p.move_to(51., 23.);
            p.line_to(81., 23.);
            p.line_to(81., 39.);
            p.line_to(51., 39.);
            p.close();
            p.move_to(44., 51.);
            p.quad_to(67., 48., 89., 52.);
            p.line_to(88., 83.);
            p.line_to(44., 82.);
            p.close();
            p.move_to(66., 52.);
            p.line_to(66., 82.);
            p.move_to(45., 67.);
            p.line_to(88., 67.);
        }
        '忠' => {
            p.move_to(33., 24.);
            p.cubic_to(18., 43., 33., 47., 46., 44.);
            p.move_to(44., 24.);
            p.cubic_to(76., 22., 84., 25., 76., 45.);
            p.line_to(52., 44.);
            p.move_to(54., 10.);
            p.quad_to(55., 29., 51., 60.);
            p.move_to(22., 57.);
            p.quad_to(17., 73., 9., 75.);
            p.move_to(36., 63.);
            p.cubic_to(30., 69., 68., 94., 90., 79.);
            p.move_to(62., 66.);
            p.line_to(61., 70.);
            p.move_to(79., 67.);
            p.line_to(78., 72.);
        }
        '誠' => {
            // The speech radical starts below the top of the right-hand
            // component. Its last stroke encloses a low, open counter.
            p.move_to(15., 21.);
            p.quad_to(22., 18., 33., 20.);
            p.move_to(9., 34.);
            p.quad_to(23., 31., 36., 34.);
            p.move_to(13., 45.);
            p.quad_to(24., 42., 33., 44.);
            p.move_to(13., 57.);
            p.quad_to(23., 55., 33., 56.);
            p.move_to(12., 84.);
            p.line_to(12., 69.);
            p.cubic_to(16., 66., 31., 65., 30., 72.);
            p.quad_to(31., 86., 12., 84.);
            p.move_to(46., 32.);
            p.quad_to(70., 27., 88., 29.);
            p.move_to(47., 44.);
            p.quad_to(47., 64., 38., 79.);
            p.move_to(47., 48.);
            p.cubic_to(65., 44., 64., 58., 54., 75.);
            p.move_to(68., 16.);
            p.quad_to(65., 61., 91., 84.);
            p.move_to(88., 41.);
            p.cubic_to(80., 55., 71., 59., 70., 84.);
            p.move_to(81., 16.);
            p.line_to(84., 19.);
        }
        'を' => {
            p.move_to(20., 27.);
            p.cubic_to(23., 22., 32., 29., 43., 25.);
            p.quad_to(53., 24., 69., 25.);
            p.move_to(52., 10.);
            p.quad_to(48., 29., 21., 54.);
            p.quad_to(35., 42., 42., 42.);
            p.move_to(55., 41.);
            p.quad_to(63., 44., 60., 63.);
            p.move_to(85., 40.);
            p.quad_to(50., 50., 38., 61.);
            p.move_to(35., 72.);
            p.cubic_to(41., 83., 61., 76., 82., 76.);
        }
        'そ' => {
            p.move_to(23., 13.);
            p.line_to(44., 10.);
            p.move_to(62., 8.);
            p.cubic_to(93., 2., 44., 31., 13., 39.);
            p.quad_to(67., 27., 87., 34.);
            p.move_to(57., 33.);
            p.quad_to(37., 46., 38., 56.);
            p.move_to(45., 67.);
            p.quad_to(58., 77., 74., 71.);
        }
        'い' => {
            p.move_to(18., 15.);
            p.line_to(21., 21.);
            p.move_to(16., 34.);
            p.quad_to(13., 54., 25., 70.);
            p.line_to(43., 47.);
            p.move_to(69., 18.);
            p.quad_to(85., 34., 84., 53.);
        }
        'つ' => {
            p.move_to(13., 24.);
            p.line_to(20., 22.);
            p.move_to(36., 20.);
            p.cubic_to(111., 4., 86., 63., 34., 65.);
        }
        'ら' => {
            p.move_to(39., 12.);
            p.quad_to(54., 12., 68., 19.);
            p.move_to(27., 24.);
            p.quad_to(18., 41., 24., 55.);
            p.cubic_to(30., 37., 61., 37., 76., 42.);
            p.move_to(81., 55.);
            p.quad_to(75., 76., 38., 76.);
        }
        'と' => {
            p.move_to(34., 12.);
            p.quad_to(32., 22., 41., 37.);
            p.move_to(69., 26.);
            p.line_to(77., 22.);
            p.move_to(52., 32.);
            p.cubic_to(0., 56., 23., 82., 78., 72.);
        }
        'じ' => {
            p.move_to(29., 17.);
            p.line_to(26., 25.);
            p.move_to(25., 41.);
            p.cubic_to(14., 90., 66., 91., 81., 58.);
            p.move_to(59., 18.);
            p.line_to(68., 31.);
            p.move_to(71., 14.);
            p.line_to(80., 26.);
        }
        '同' => {
            p.move_to(24., 20.);
            p.quad_to(17., 23., 14., 84.);
            p.move_to(36., 19.);
            p.quad_to(88., 12., 83., 26.);
            p.move_to(83., 40.);
            p.line_to(84., 83.);
            p.move_to(31., 35.);
            p.line_to(68., 34.);
            p.move_to(41., 50.);
            p.quad_to(34., 49., 36., 69.);
            p.line_to(65., 68.);
            p.quad_to(67., 47., 54., 50.);
        }
        'ゾ' => {
            p.move_to(10., 28.);
            p.quad_to(18., 37., 20., 46.);
            p.move_to(68., 26.);
            p.cubic_to(82., 41., 61., 71., 28., 82.);
            p.move_to(77., 9.);
            p.line_to(86., 21.);
            p.move_to(87., 4.);
            p.line_to(95., 16.);
        }
        'フ' => {
            p.move_to(16., 14.);
            p.cubic_to(42., 14., 61., 9., 74., 13.);
            p.cubic_to(93., 26., 58., 62., 33., 66.);
        }
        '兵' => {
            p.move_to(45., 17.);
            p.quad_to(57., 16., 67., 9.);
            p.move_to(34., 18.);
            p.quad_to(27., 20., 31., 52.);
            p.move_to(34., 29.);
            p.line_to(80., 30.);
            p.move_to(66., 30.);
            p.line_to(66., 36.);
            p.move_to(66., 47.);
            p.line_to(67., 55.);
            p.move_to(9., 59.);
            p.quad_to(56., 52., 92., 58.);
            p.move_to(35., 70.);
            p.quad_to(28., 78., 11., 82.);
            p.move_to(66., 70.);
            p.quad_to(72., 77., 90., 82.);
        }
        'は' => {
            p.move_to(20., 9.);
            p.line_to(18., 15.);
            p.move_to(16., 29.);
            p.quad_to(10., 54., 16., 72.);
            p.move_to(34., 22.);
            p.quad_to(52., 19., 85., 19.);
            p.move_to(70., 6.);
            p.cubic_to(72., 32., 80., 75., 54., 72.);
            p.cubic_to(27., 70., 41., 41., 67., 50.);
            p.quad_to(83., 55., 89., 70.);
        }
        'に' => {
            p.move_to(21., 10.);
            p.line_to(21., 16.);
            p.move_to(18., 30.);
            p.quad_to(14., 58., 19., 69.);
            p.move_to(42., 17.);
            p.quad_to(63., 9., 82., 15.);
            p.line_to(71., 19.);
            p.move_to(42., 46.);
            p.cubic_to(32., 64., 54., 68., 83., 65.);
        }
        'の' => {
            p.move_to(12., 48.);
            p.cubic_to(23., -8., 97., 0., 87., 46.);
            p.quad_to(82., 64., 58., 68.);
            p.move_to(31., 14.);
            p.cubic_to(64., 12., 31., 66., 20., 59.);
        }
        '永' => {
            p.move_to(17., 12.);
            p.line_to(24., 13.);
            p.move_to(38., 12.);
            p.line_to(84., 12.);
            p.move_to(25., 27.);
            p.quad_to(42., 23., 54., 27.);
            p.quad_to(50., 50., 51., 82.);
            p.move_to(17., 46.);
            p.quad_to(38., 39., 37., 47.);
            p.quad_to(25., 76., 9., 76.);
            p.move_to(54., 45.);
            p.quad_to(70., 40., 76., 32.);
            p.move_to(65., 59.);
            p.quad_to(82., 76., 94., 77.);
        }
        '遠' => {
            p.move_to(14., 16.);
            p.line_to(20., 18.);
            p.move_to(11., 35.);
            p.line_to(18., 37.);
            p.move_to(10., 58.);
            p.line_to(22., 55.);
            p.quad_to(31., 69., 6., 80.);
            p.move_to(24., 66.);
            p.quad_to(46., 87., 91., 77.);
            p.move_to(39., 14.);
            p.quad_to(59., 11., 80., 13.);
            p.move_to(58., 7.);
            p.line_to(55., 23.);
            p.move_to(31., 24.);
            p.line_to(36., 23.);
            p.move_to(47., 24.);
            p.quad_to(65., 21., 89., 23.);
            p.move_to(46., 33.);
            p.cubic_to(39., 33., 35., 45., 46., 45.);
            p.line_to(72., 44.);
            p.cubic_to(81., 44., 80., 32., 71., 32.);
            p.quad_to(60., 30., 46., 33.);
            p.close();
            p.move_to(55., 44.);
            p.quad_to(52., 52., 36., 60.);
            p.move_to(56., 50.);
            p.line_to(56., 68.);
            p.move_to(76., 47.);
            p.line_to(65., 53.);
            p.move_to(56., 53.);
            p.quad_to(72., 64., 87., 64.);
        }
        'お' => {
            p.move_to(20., 21.);
            p.line_to(24., 19.);
            p.move_to(39., 20.);
            p.line_to(60., 17.);
            p.move_to(45., 5.);
            p.cubic_to(43., 23., 47., 47., 42., 62.);
            p.quad_to(39., 72., 31., 66.);
            p.move_to(17., 56.);
            p.cubic_to(42., 23., 82., 32., 84., 53.);
            p.cubic_to(86., 66., 72., 76., 57., 72.);
            p.move_to(73., 9.);
            p.quad_to(81., 14., 84., 24.);
        }
        '前' => {
            p.move_to(28., 7.);
            p.line_to(34., 14.);
            p.move_to(72., 8.);
            p.line_to(63., 20.);
            p.move_to(9., 22.);
            p.line_to(15., 22.);
            p.move_to(24., 22.);
            p.quad_to(55., 19., 89., 23.);
            p.move_to(19., 33.);
            p.quad_to(22., 65., 12., 78.);
            p.move_to(33., 33.);
            p.quad_to(46., 31., 43., 43.);
            p.line_to(42., 80.);
            for y in [46., 60.] {
                p.move_to(20., y);
                p.line_to(31., y);
            }
            p.move_to(61., 36.);
            p.line_to(60., 67.);
            p.move_to(80., 34.);
            p.line_to(79., 40.);
            p.move_to(79., 51.);
            p.quad_to(82., 78., 74., 82.);
        }
        _ => return false,
    }
    let stroke = tiny_skia::Stroke {
        width: match ch {
            'に' | 'お' | 'の' | 'は' | 'フ' | 'い' | 'つ' => 10.,
            'そ' | 'ら' | 'と' | 'じ' | 'を' | '忠' => 9.,
            'ゾ' | '幸' | '全' | '様' | '上' => 8.,
            'え' | 'ば' | 'げ' | 'が' => 9.5,
            'て' | 'ね' | 'な' | 'る' | 'さ' => 9.,
            '誓' | '織' => 6.,
            '組' | '誠' => 7.,
            _ => 7.5,
        },
        line_cap: tiny_skia::LineCap::Round,
        line_join: tiny_skia::LineJoin::Round,
        ..Default::default()
    };
    let scale = em / 100.;
    let (left, inset) = match ch {
        'さ' => (-0.495, 0.05),
        '誓' => (-0.51, 0.065),
        '受' | '取' => (-0.5, 0.045),
        '奇' => (-0.517, 0.009),
        '声' => (-0.53, 0.04),
        '組' => (-0.488, 0.056),
        '織' => (-0.506, 0.127),
        'げ' => (-0.5, 0.01),
        'が' => (-0.51, 0.04),
        'え' => (-0.55, 0.075),
        'ば' => (-0.585, 0.02),
        '上' => (-0.525, 0.09),
        '様' => (-0.475, 0.12),
        '意' => (-0.53, 0.09),
        '思' => (-0.525, 0.095),
        'な' => (-0.575, 0.03),
        'る' => (-0.535, 0.065),
        '忠' => (-0.51, 0.02),
        '全' | '幸' | '委' | '福' => (-0.52, 0.04),
        'て' | 'ね' => (-0.53, 0.04),
        '誠' => (-0.49, 0.03),
        'そ' => (-0.525, 0.04),
        'い' => (-0.53, 0.08),
        'つ' => (-0.53, 0.065),
        'ら' | 'と' => (-0.525, 0.06),
        'じ' => (-0.525, 0.01),
        '同' => (-0.53, 0.09),
        'を' => (-0.545, 0.),
        'ゾ' => (-0.5, 0.),
        'フ' => (-0.5, 0.105),
        '兵' => (-0.5, 0.04),
        'お' => (-0.555, 0.07),
        'に' => (-0.5, 0.11),
        'の' => (-0.5, 0.115),
        '遠' => (-0.5, 0.11),
        '永' => (-0.5, 0.1),
        _ => (-0.49, 0.08),
    };
    let transform = Transform::from_row(
        scale * width,
        0.,
        0.,
        scale,
        left * em * width,
        top + inset * em,
    );
    let Some(outline) = p
        .finish()
        .and_then(|p| p.stroke(&stroke, scale.max(1.)))
        .and_then(|p| p.transform(transform))
    else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn condensed_seal_speech_radical_keeps_the_lower_counter_open() {
    for width in [1., 0.75] {
        let mut path = PathBuilder::new();
        assert!(seal_paragraph_letter(&mut path, '誠', 0., 100., width));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &path.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        let x = (50. - 28. * width) as u32;
        for y in [22, 35, 46, 59, 70, 86] {
            assert!(image.pixel(x, y).unwrap().alpha() > 200, "{width} {y}");
        }
        for y in [29, 41, 53, 64, 78] {
            assert!(image.pixel(x, y).unwrap().alpha() < 40, "{width} {y}");
        }
    }
}

#[test]
fn seal_thread_keeps_its_counter_when_condensed() {
    for (ch, y) in [('組', 49), ('織', 56)] {
        let mut path = PathBuilder::new();
        assert!(seal_paragraph_letter(&mut path, ch, 0., 100., 0.75));
        let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
        image.fill_path(
            &path.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        assert_eq!(image.pixel(29, y).unwrap().alpha(), 0);
        assert_eq!(image.pixel(29, y - 22).unwrap().alpha(), 0);
        assert_eq!(image.pixel(29, y + 12).unwrap().alpha(), 255);
    }
}

#[test]
fn compact_seal_letters_keep_their_vertical_bearings_when_condensed() {
    for ch in [
        'お', '前', 'に', 'の', '永', '遠', 'は', 'ゾ', 'フ', '兵', 'い', 'じ', 'そ', 'つ', 'と',
        'ら', 'を', '同', '忠', '誠', '幸', '全', 'て', '委', 'ね', '福', 'な', 'る', 'さ', '誓',
        '意', '思', '上', '様', 'え', 'ば', 'げ', 'が', '組', '織', '奇', '声',
    ] {
        let bounds = |width| {
            let mut p = PathBuilder::new();
            assert!(seal_paragraph_letter(&mut p, ch, 25., 100., width));
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let normal = bounds(1.);
        let narrow = bounds(0.75);
        assert!(normal.top() >= 25. - 0.01, "{ch}: {normal:?}");
        let limit = 25. + 100. * (1. - seal_paragraph_trim(ch, None));
        assert!(normal.bottom() < limit, "{ch}: {normal:?}, limit {limit}");
        assert!((normal.width() * 0.75 - narrow.width()).abs() < 0.01);
        assert!((normal.height() - narrow.height()).abs() < 0.01);
    }
}

fn seal_paragraph_ink(ch: char, previous: Option<char>) -> (f32, f32) {
    match ch {
        // Leave room for tall strokes and voicing marks. A low kana
        // like の needs only the regular leading bearing.
        '一'..='鿿' if matches!(previous, Some('と' | 'は' | 'じ')) => (0.89, 0.135),
        '一'..='鿿' if previous == Some('に') => (0.89, 0.08),
        '一'..='鿿' => (0.89, 0.055),
        'つ' => (1., -0.09),
        _ => (1., 0.),
    }
}

#[test]
fn seal_kanji_pair_bearing_does_not_cross_column_breaks() {
    assert_eq!(seal_paragraph_trim('前', Some('の')), 0.16);
    for next in [None, Some('は'), Some('後')] {
        assert_eq!(seal_paragraph_trim('前', next), 0.03);
    }
    assert_eq!(seal_paragraph_trim('山', Some('の')), 0.03);
}

#[test]
fn short_seal_kana_tighten_only_within_a_hiragana_run() {
    assert!(seal_paragraph_trim('て', Some('を')) > seal_paragraph_trim('て', Some('山')));
    assert_eq!(
        seal_paragraph_trim('て', None),
        seal_advance_reduction('て')
    );
    for ch in ['い', 'つ', 'そ'] {
        let normal = seal_advance_reduction(ch);
        assert!(seal_paragraph_trim(ch, Some('つ')) > normal);
        for next in [None, Some('森'), Some('…'), Some('カ')] {
            assert_eq!(seal_paragraph_trim(ch, next), normal);
        }
    }
    assert_eq!(seal_paragraph_trim('い', Some('な')), 0.13);
    assert_eq!(seal_paragraph_trim('じ', Some('山')), 0.03);
    assert_eq!(seal_paragraph_trim('じ', None), 0.13);
    assert_eq!(seal_paragraph_trim('っ', Some('た')), 0.4);
    assert!(seal_paragraph_trim('え', Some('ば')) < seal_paragraph_trim('え', Some('は')));
}

#[test]
fn seal_kanji_bearing_tracks_preceding_kana_height() {
    let (scale, start) = seal_paragraph_ink('山', None);
    let (after_scale, after) = seal_paragraph_ink('山', Some('は'));
    assert_eq!(scale, after_scale);
    assert!(after > start);
    assert_eq!(seal_paragraph_ink('山', Some('の')), (scale, start));
    assert_eq!(seal_paragraph_ink('山', Some('海')), (scale, start));
    assert!(seal_paragraph_ink('つ', None).1 < 0.);
}

// In vertical all-katakana captions the seal face uses proportional
// bearings. Narrow strokes need less space, while kana with a voicing
// mark often occupy nearly the full cell.
// A full-height ideograph already reserves space above chi. Keep its
// regular advance there so the column does not expand a second time.
fn seal_column_pitch(previous: Option<char>, ch: char, next: Option<char>) -> f32 {
    if ch == 'チ' && matches!(previous, Some('ァ'..='ヺ')) {
        0.95
    } else {
        seal_katakana_pitch(ch, next)
    }
}

fn seal_katakana_pitch(ch: char, next: Option<char>) -> f32 {
    match ch {
        '一'..='鿿' => 1.,
        // Leave a gap before a folded mark or a full-size symbol.
        '…' if matches!(next, Some('!' | '?' | '♥')) => 0.96,
        '…' => 0.89,
        '♥' => 0.94,
        'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' | 'ャ' | 'ュ' | 'ョ' => 0.73,
        'ッ' => 0.65,
        'ニ' | 'エ' | 'ハ' => 0.71,
        'ン' | 'レ' | 'ル' | 'ア' | 'ノ' | 'ワ' | 'コ' => 0.8,
        'キ' if next == Some('モ') => 0.94,
        // Allow clearance under the sweeping tail before shi.
        'ナ' if next == Some('シ') => 0.91,
        'モ' => 0.83,
        'イ' if next == Some('ィ') => 0.86,
        'ト' | 'イ' | 'タ' => 0.91,
        // The chevron leaves the center of the next dotted cell clear.
        'ベ' if next == Some('…') => 0.76,
        'ガ' | 'ギ' | 'グ' | 'ゲ' | 'ゴ' | 'ジ' | 'ゾ' | 'デ' | 'ポ' | 'ベ' => 0.98,
        'ァ'..='ヺ' => 0.86,
        _ => 1. - seal_advance_reduction(ch),
    }
}

// The low terminal stroke of sa needs extra clearance above ra.
// Ma ends higher, leaving room for the upper bar in its own cell.
fn seal_ra_inset(previous: Option<char>) -> f32 {
    match previous {
        Some('サ') => 0.08,
        Some('マ') => 0.,
        _ => 0.03,
    }
}

// Rounded strokes for the vertical seal substitute, in hundredths of an em.
fn seal_display_strokes(ch: char, em: f32) -> Option<Path> {
    let mut p = PathBuilder::new();
    match ch {
        '順' => {
            // The three uprights have separate entries; the leftmost
            // sweeps outward while the other two remain nearly vertical.
            p.move_to(13., 18.);
            p.line_to(13., 26.);
            p.move_to(12., 38.);
            p.quad_to(14., 65., 7., 79.);
            p.move_to(26., 22.);
            p.line_to(24., 68.);
            p.move_to(37., 17.);
            p.line_to(37., 75.);
            p.move_to(47., 18.);
            p.quad_to(62., 14., 91., 16.);
            p.move_to(67., 18.);
            p.line_to(66., 31.);
            p.move_to(71., 33.);
            p.quad_to(48., 31., 50., 37.);
            p.line_to(51., 67.);
            p.quad_to(79., 72., 83., 64.);
            p.line_to(83., 37.);
            p.line_to(80., 33.);
            for y in [44., 57.] {
                p.move_to(51., y);
                p.line_to(71., y - 2.);
            }
            p.move_to(60., 76.);
            p.quad_to(53., 84., 41., 86.);
            p.move_to(75., 76.);
            p.quad_to(83., 83., 92., 86.);
        }
        'ベ' => {
            // Leave the crest open between the two strokes.
            p.move_to(13., 38.);
            p.cubic_to(36., 9., 40., 12., 46., 22.);
            p.move_to(57., 33.);
            p.quad_to(74., 57., 86., 63.);
            p.move_to(62., 11.);
            p.line_to(70., 22.);
            p.move_to(72., 8.);
            p.line_to(80., 17.);
        }
        '焼' => {
            // The fire radical has three separated downstrokes and a
            // short spur. Leave a break under the central brush tip.
            p.move_to(13., 24.);
            p.line_to(12., 57.);
            p.move_to(24., 18.);
            p.line_to(24., 23.);
            p.move_to(24., 33.);
            p.quad_to(25., 70., 9., 78.);
            p.move_to(34., 24.);
            p.line_to(35., 53.);
            p.move_to(30., 64.);
            p.line_to(36., 73.);
            p.move_to(48., 21.);
            p.quad_to(64., 19., 82., 21.);
            p.move_to(65., 14.);
            p.line_to(65., 29.);
            for x in [53., 75.] {
                p.move_to(x, 33.);
                p.line_to(x, 50.);
                p.move_to(x - 8., 40.);
                p.quad_to(x, 37., x + 11., 39.);
            }
            p.move_to(44., 53.);
            p.quad_to(64., 49., 88., 51.);
            p.move_to(56., 62.);
            p.quad_to(51., 80., 42., 84.);
            p.move_to(72., 59.);
            p.cubic_to(66., 86., 85., 86., 92., 76.);
        }
        '脳' => {
            p.move_to(10., 85.);
            p.quad_to(15., 60., 12., 19.);
            p.quad_to(30., 16., 33., 25.);
            p.move_to(32., 39.);
            p.line_to(33., 85.);
            for y in [36., 55.] {
                p.move_to(14., y);
                p.line_to(23., y);
            }
            p.move_to(44., 23.);
            p.line_to(55., 35.);
            p.move_to(59., 17.);
            p.line_to(69., 27.);
            p.move_to(88., 15.);
            p.line_to(87., 18.);
            p.move_to(83., 26.);
            p.quad_to(79., 36., 69., 40.);
            p.move_to(45., 50.);
            p.line_to(44., 81.);
            p.quad_to(45., 86., 55., 83.);
            p.quad_to(69., 81., 85., 84.);
            p.quad_to(90., 84., 88., 49.);
            p.move_to(57., 53.);
            p.quad_to(72., 60., 77., 69.);
            p.move_to(76., 49.);
            p.quad_to(69., 64., 55., 72.);
        }
        '続' => {
            // Align the lower loop with the roof of the right component.
            let mut thread = PathBuilder::new();
            seal_thread_radical(&mut thread, 1.16);
            p.push_path(
                &thread
                    .finish()?
                    .transform(Transform::from_translate(1., 11.))?,
            );
            p.move_to(46., 26.);
            p.quad_to(72., 23., 92., 25.);
            p.move_to(68., 18.);
            p.line_to(68., 37.);
            p.move_to(49., 41.);
            p.quad_to(64., 36., 88., 39.);
            p.move_to(46., 61.);
            p.line_to(49., 54.);
            p.move_to(63., 51.);
            p.quad_to(97., 48., 89., 61.);
            p.move_to(58., 66.);
            p.quad_to(61., 80., 47., 92.);
            p.move_to(75., 66.);
            p.cubic_to(69., 82., 68., 98., 93., 85.);
        }
        '切' => {
            p.move_to(22., 26.);
            p.cubic_to(26., 40., 15., 69., 29., 69.);
            p.quad_to(40., 69., 44., 60.);
            p.move_to(8., 47.);
            p.quad_to(26., 41., 41., 42.);
            p.move_to(49., 31.);
            p.cubic_to(60., 26., 90., 24., 89., 35.);
            p.cubic_to(83., 55., 85., 86., 69., 86.);
            p.move_to(61., 30.);
            p.quad_to(67., 31., 67., 37.);
            p.move_to(65., 47.);
            p.quad_to(59., 73., 39., 87.);
        }
        'ケ' => {
            p.move_to(30., 16.);
            p.cubic_to(41., 25., 24., 43., 15., 49.);
            p.move_to(32., 31.);
            p.line_to(35., 32.);
            p.move_to(47., 34.);
            p.quad_to(60., 36., 86., 34.);
            p.move_to(60., 36.);
            p.line_to(61., 40.);
            p.move_to(57., 57.);
            p.quad_to(53., 73., 30., 79.);
        }
        'ポ' => {
            // The handakuten has two lifted ends. Avoid closing the
            // lower gap when the column is condensed.
            p.move_to(17., 38.);
            p.cubic_to(26., 42., 39., 33., 55., 37.);
            p.quad_to(73., 40., 85., 30.);
            p.move_to(49., 21.);
            p.quad_to(46., 45., 48., 81.);
            p.move_to(29., 51.);
            p.quad_to(25., 70., 14., 75.);
            p.move_to(68., 53.);
            p.line_to(82., 76.);
            p.move_to(74., 15.);
            p.quad_to(67., 26., 77., 29.);
            p.move_to(83., 11.);
            p.quad_to(90., 12., 91., 17.);
        }
        'ヲ' => {
            p.move_to(18., 13.);
            p.line_to(28., 13.);
            p.move_to(46., 11.);
            p.cubic_to(81., 5., 92., 15., 77., 25.);
            p.move_to(23., 36.);
            p.cubic_to(42., 35., 60., 28., 75., 36.);
            p.move_to(78., 28.);
            p.quad_to(72., 65., 39., 71.);
        }
        '形' => {
            p.move_to(14., 17.);
            p.quad_to(36., 15., 53., 16.);
            p.move_to(10., 45.);
            p.quad_to(33., 41., 52., 42.);
            p.move_to(23., 28.);
            p.cubic_to(25., 59., 20., 69., 8., 79.);
            p.move_to(41., 17.);
            p.line_to(41., 79.);
            // Three descending sweeps, with a lifted entry on the middle one.
            p.move_to(79., 13.);
            p.quad_to(72., 26., 60., 26.);
            p.move_to(85., 32.);
            p.line_to(82., 35.);
            p.move_to(76., 42.);
            p.quad_to(68., 51., 60., 53.);
            p.move_to(91., 50.);
            p.quad_to(80., 74., 56., 79.);
        }
        '空' | '実' => {
            // Both share the same broken roof.
            p.move_to(49., 15.);
            p.line_to(51., 20.);
            p.move_to(18., 36.);
            p.line_to(18., 25.);
            p.line_to(23., 25.);
            p.move_to(35., 24.);
            p.cubic_to(69., 17., 92., 21., 81., 35.);
            if ch == '空' {
                p.move_to(39., 34.);
                p.quad_to(31., 49., 11., 51.);
                p.move_to(60., 34.);
                p.quad_to(66., 50., 89., 51.);
                p.move_to(27., 63.);
                p.quad_to(46., 59., 74., 61.);
                p.move_to(51., 62.);
                p.line_to(50., 82.);
                p.move_to(18., 86.);
                p.quad_to(48., 80., 83., 85.);
            } else {
                p.move_to(28., 39.);
                p.quad_to(45., 36., 73., 37.);
                p.move_to(30., 51.);
                p.line_to(70., 49.);
                p.move_to(17., 62.);
                p.line_to(23., 62.);
                p.move_to(36., 61.);
                p.quad_to(54., 57., 84., 60.);
                p.move_to(50., 29.);
                p.cubic_to(51., 59., 43., 77., 12., 84.);
                p.move_to(61., 69.);
                p.quad_to(76., 81., 91., 83.);
            }
        }
        '命' | '令' => {
            p.move_to(10., 40.);
            p.quad_to(40., 32., 48., 13.);
            p.quad_to(51., 7., 55., 16.);
            p.move_to(61., 25.);
            p.quad_to(75., 37., 92., 39.);
            p.move_to(35., 41.);
            p.quad_to(48., 38., 60., 40.);
            if ch == '命' {
                p.move_to(34., 60.);
                p.cubic_to(34., 46., 13., 53., 20., 74.);
                p.quad_to(40., 76., 41., 67.);
                p.move_to(57., 87.);
                p.line_to(56., 52.);
                p.quad_to(62., 48., 79., 52.);
                p.quad_to(80., 71., 70., 75.);
            } else {
                p.move_to(24., 59.);
                p.cubic_to(48., 51., 82., 46., 67., 72.);
                p.line_to(63., 78.);
                p.move_to(48., 55.);
                p.line_to(47., 87.);
            }
        }
        '行' | '従' => {
            p.move_to(12., 26.);
            p.quad_to(22., 26., 32., 14.);
            p.move_to(12., 45.);
            p.quad_to(25., 46., 35., 30.);
            p.move_to(20., 45.);
            p.line_to(22., 49.);
            p.move_to(19., 60.);
            p.line_to(18., 84.);
            if ch == '行' {
                p.move_to(47., 21.);
                p.line_to(82., 19.);
                p.move_to(42., 43.);
                p.quad_to(65., 38., 91., 41.);
                p.move_to(68., 42.);
                p.quad_to(69., 78., 63., 84.);
            } else {
                p.move_to(47., 15.);
                p.line_to(52., 21.);
                p.move_to(81., 14.);
                p.line_to(73., 29.);
                p.move_to(44., 34.);
                p.quad_to(63., 30., 88., 32.);
                p.move_to(65., 35.);
                p.line_to(63., 73.);
                p.move_to(65., 56.);
                p.quad_to(86., 63., 83., 46.);
                p.move_to(45., 49.);
                p.quad_to(49., 67., 32., 81.);
                p.move_to(48., 72.);
                p.quad_to(67., 85., 90., 82.);
            }
        }
        '生' => {
            // The upper arms curl up on both sides of the stem.
            p.move_to(21., 18.);
            p.cubic_to(18., 25., 12., 37., 23., 34.);
            p.quad_to(53., 31., 74., 33.);
            p.quad_to(82., 35., 77., 22.);
            p.move_to(46., 13.);
            p.quad_to(46., 42., 47., 75.);
            p.move_to(19., 54.);
            p.cubic_to(32., 51., 68., 47., 77., 52.);
            p.move_to(8., 81.);
            p.line_to(15., 81.);
            p.move_to(25., 80.);
            p.quad_to(42., 76., 47., 70.);
            p.quad_to(49., 78., 58., 78.);
            p.line_to(88., 80.);
        }
        '全' => seal_zen_strokes(&mut p),
        '部' => {
            p.move_to(30., 13.);
            p.quad_to(29., 23., 10., 25.);
            p.quad_to(29., 21., 50., 24.);
            p.move_to(17., 36.);
            p.line_to(20., 42.);
            p.move_to(43., 33.);
            p.quad_to(39., 52., 29., 52.);
            p.move_to(8., 54.);
            p.quad_to(29., 49., 51., 53.);
            p.move_to(18., 64.);
            p.cubic_to(8., 85., 20., 85., 44., 82.);
            p.quad_to(48., 58., 30., 63.);
            p.move_to(61., 38.);
            p.line_to(62., 86.);
            p.move_to(60., 28.);
            p.cubic_to(59., 7., 106., 16., 74., 38.);
            p.cubic_to(98., 32., 84., 67., 76., 71.);
        }
        '飛' => {
            p.move_to(19., 19.);
            p.cubic_to(42., 11., 73., 10., 65., 25.);
            p.quad_to(59., 41., 84., 44.);
            p.move_to(79., 22.);
            p.line_to(85., 18.);
            p.move_to(78., 32.);
            p.line_to(86., 35.);
            p.move_to(12., 38.);
            p.quad_to(22., 36., 30., 28.);
            p.move_to(25., 36.);
            p.quad_to(37., 70., 7., 83.);
            p.move_to(12., 54.);
            p.cubic_to(63., 44., 74., 44., 67., 62.);
            p.cubic_to(57., 88., 81., 91., 91., 82.);
            p.move_to(47., 26.);
            p.line_to(47., 31.);
            p.move_to(47., 41.);
            p.line_to(47., 84.);
            p.move_to(80., 57.);
            p.line_to(84., 55.);
            p.move_to(79., 68.);
            p.line_to(88., 72.);
        }
        '声' => seal_voice_strokes(&mut p),
        '気' => {
            p.move_to(26., 12.);
            p.quad_to(27., 27., 12., 33.);
            p.move_to(26., 23.);
            p.line_to(34., 21.);
            p.move_to(47., 20.);
            p.quad_to(68., 17., 76., 21.);
            p.move_to(32., 33.);
            p.quad_to(47., 30., 65., 31.);
            p.move_to(19., 48.);
            p.cubic_to(27., 42., 68., 38., 74., 44.);
            p.cubic_to(80., 49., 61., 80., 91., 86.);
            p.move_to(27., 57.);
            p.quad_to(43., 58., 53., 82.);
            p.move_to(51., 51.);
            p.quad_to(38., 82., 9., 84.);
        }
        '持' => {
            p.move_to(9., 31.);
            p.line_to(34., 27.);
            p.move_to(23., 15.);
            p.cubic_to(24., 36., 27., 75., 18., 84.);
            p.move_to(5., 54.);
            p.line_to(36., 39.);
            p.move_to(45., 22.);
            p.quad_to(62., 18., 84., 20.);
            p.move_to(65., 13.);
            p.line_to(65., 34.);
            p.move_to(42., 36.);
            p.quad_to(57., 32., 91., 34.);
            p.move_to(41., 51.);
            p.quad_to(63., 47., 94., 49.);
            p.move_to(76., 39.);
            p.line_to(76., 50.);
            p.move_to(79., 62.);
            p.quad_to(82., 81., 73., 84.);
            p.move_to(48., 64.);
            p.line_to(55., 76.);
        }
        '何' => {
            p.move_to(30., 14.);
            p.quad_to(24., 31., 8., 36.);
            p.move_to(20., 34.);
            p.quad_to(23., 52., 19., 84.);
            p.move_to(37., 25.);
            p.quad_to(67., 21., 89., 22.);
            p.move_to(75., 23.);
            p.line_to(76., 31.);
            p.move_to(76., 46.);
            p.quad_to(81., 79., 71., 85.);
            p.move_to(38., 47.);
            p.quad_to(43., 42., 57., 44.);
            p.line_to(57., 66.);
            p.line_to(38., 67.);
            p.close();
        }
        '度' => {
            p.move_to(53., 13.);
            p.line_to(54., 20.);
            p.move_to(39., 20.);
            p.quad_to(59., 19., 82., 21.);
            p.move_to(28., 20.);
            p.quad_to(21., 20., 20., 27.);
            p.move_to(21., 40.);
            p.quad_to(26., 68., 9., 86.);
            p.move_to(30., 36.);
            p.quad_to(55., 35., 81., 36.);
            p.move_to(44., 29.);
            p.line_to(44., 48.);
            p.line_to(66., 48.);
            p.line_to(66., 29.);
            p.move_to(38., 65.);
            p.cubic_to(43., 54., 75., 55., 64., 68.);
            p.quad_to(52., 82., 28., 86.);
            p.move_to(45., 73.);
            p.quad_to(70., 86., 88., 85.);
        }
        'ゾ' => {
            p.move_to(13., 29.);
            p.quad_to(23., 39., 21., 45.);
            p.move_to(70., 24.);
            p.cubic_to(80., 46., 59., 70., 31., 84.);
            p.move_to(75., 10.);
            p.line_to(83., 21.);
            p.move_to(85., 5.);
            p.line_to(93., 15.);
        }
        'フ' | 'ブ' => {
            p.move_to(17., 14.);
            p.cubic_to(32., 11., 49., 14., 66., 11.);
            p.cubic_to(93., 11., 65., 59., 31., 67.);
        }
        'ァ' => {
            // The smaller vowel has a detached lead-in and an open counter.
            p.move_to(36., 11.);
            p.line_to(41., 10.);
            p.move_to(57., 6.);
            p.cubic_to(99., -2., 79., 36., 62., 23.);
            p.move_to(59., 22.);
            p.quad_to(61., 49., 45., 55.);
        }
        'ワ' => {
            p.move_to(19., 11.);
            p.quad_to(11., 14., 19., 34.);
            p.move_to(33., 10.);
            p.cubic_to(64., 12., 91., 4., 82., 26.);
            p.quad_to(75., 60., 41., 66.);
        }
        '二' => {
            p.move_to(20., 23.);
            p.line_to(27., 21.);
            p.move_to(39., 20.);
            p.quad_to(61., 18., 76., 20.);
            p.move_to(11., 70.);
            p.quad_to(50., 64., 88., 69.);
        }
        'ク' => {
            p.move_to(38., 9.);
            p.cubic_to(47., 17., 28., 35., 15., 40.);
            p.move_to(54., 14.);
            p.quad_to(68., 16., 77., 23.);
            p.line_to(73., 28.);
            p.move_to(70., 40.);
            p.quad_to(59., 66., 24., 75.);
        }
        'ル' => {
            p.move_to(27., 10.);
            p.line_to(29., 18.);
            p.move_to(26., 31.);
            p.quad_to(25., 52., 10., 68.);
            p.move_to(58., 9.);
            p.cubic_to(51., 19., 53., 56., 58., 66.);
            p.quad_to(63., 74., 89., 46.);
        }
        'エ' | 'テ' => {
            let (bar, end) = if ch == 'エ' { (57., 65.) } else { (37., 77.) };
            p.move_to(21., 13.);
            p.line_to(29., 15.);
            p.move_to(40., 13.);
            p.quad_to(55., 10., 75., 10.);
            p.move_to(12., bar);
            p.line_to(20., bar + 1.);
            p.move_to(33., bar);
            p.quad_to(54., bar - 4., 85., bar);
            if ch == 'エ' {
                p.move_to(48., 22.);
                p.quad_to(53., 32., 49., end - 10.);
            } else {
                p.move_to(54., 37.);
                p.quad_to(61., 65., 28., end);
            }
        }
        'サ' => {
            p.move_to(12., 33.);
            p.quad_to(45., 29., 85., 32.);
            p.move_to(31., 12.);
            p.quad_to(28., 24., 30., 49.);
            p.move_to(65., 9.);
            p.cubic_to(73., 17., 77., 64., 37., 77.);
        }
        'ト' => {
            p.move_to(34., 11.);
            p.cubic_to(30., 31., 37., 51., 32., 78.);
            p.move_to(53., 39.);
            p.line_to(72., 50.);
        }
        '股' => {
            p.move_to(10., 85.);
            p.cubic_to(23., 72., 14., 30., 18., 20.);
            p.quad_to(21., 13., 38., 16.);
            p.line_to(39., 24.);
            p.move_to(39., 38.);
            p.line_to(39., 85.);
            for y in [36., 56.] {
                p.move_to(18., y);
                p.line_to(29., y - 1.);
            }
            p.move_to(50., 40.);
            p.quad_to(59., 36., 57., 18.);
            p.quad_to(62., 14., 75., 16.);
            p.cubic_to(74., 31., 76., 43., 90., 33.);
            p.move_to(57., 52.);
            p.cubic_to(65., 42., 87., 47., 77., 61.);
            p.quad_to(64., 80., 49., 85.);
            p.move_to(57., 62.);
            p.quad_to(78., 82., 92., 84.);
        }
        '間' => {
            for (x, dir) in [(19., 1.), (84., -1.)] {
                p.move_to(x - dir * 4., 86.);
                p.quad_to(x - dir, 53., x, 16.);
                p.quad_to(x + dir * 11., 11., x + dir * 23., 15.);
                p.quad_to(x + dir * 26., 25., x + dir * 23., 38.);
                p.line_to(x, 39.);
                p.move_to(x + dir * 10., 26.);
                p.line_to(x + dir * 22., 25.);
            }
            p.move_to(37., 52.);
            p.quad_to(48., 50., 63., 51.);
            p.quad_to(66., 61., 63., 76.);
            p.line_to(36., 77.);
            p.close();
            p.move_to(46., 63.);
            p.line_to(53., 63.);
        }
        '疼' => {
            p.move_to(10., 35.);
            p.line_to(20., 42.);
            p.move_to(8., 64.);
            p.quad_to(23., 58., 27., 46.);
            p.move_to(15., 86.);
            p.quad_to(29., 77., 24., 25.);
            p.quad_to(24., 18., 31., 21.);
            p.move_to(43., 20.);
            p.line_to(87., 19.);
            p.move_to(58., 11.);
            p.line_to(60., 18.);
            p.move_to(59., 30.);
            p.quad_to(52., 40., 42., 42.);
            p.move_to(69., 35.);
            p.line_to(76., 38.);
            p.quad_to(57., 61., 35., 65.);
            p.move_to(58., 47.);
            p.quad_to(74., 62., 93., 63.);
            p.move_to(58., 63.);
            p.line_to(71., 69.);
            p.move_to(50., 74.);
            p.line_to(53., 74.);
            p.move_to(62., 79.);
            p.line_to(76., 86.);
        }
        'ニ' => {
            p.move_to(24., 5.);
            p.quad_to(45., 8., 75., 5.);
            p.move_to(12., 50.);
            p.line_to(20., 49.);
            p.move_to(35., 48.);
            p.quad_to(53., 50., 83., 49.);
        }
        'ナ' => {
            p.move_to(15., 31.);
            p.line_to(20., 32.);
            p.move_to(34., 31.);
            p.quad_to(55., 29., 84., 31.);
            p.move_to(51., 12.);
            p.cubic_to(44., 22., 70., 57., 24., 74.);
        }
        'ウ' => {
            p.move_to(48., 6.);
            p.line_to(51., 17.);
            p.move_to(20., 22.);
            p.quad_to(12., 28., 17., 39.);
            p.move_to(34., 18.);
            p.cubic_to(51., 12., 80., 10., 80., 27.);
            p.move_to(75., 41.);
            p.quad_to(65., 67., 39., 73.);
        }
        'ヨ' => {
            p.move_to(23., 11.);
            p.cubic_to(81., 9., 79., 8., 73., 40.);
            p.quad_to(81., 69., 65., 63.);
            p.quad_to(39., 66., 19., 62.);
            p.move_to(27., 36.);
            p.line_to(33., 36.);
            p.move_to(47., 37.);
            p.line_to(73., 36.);
        }
        'モ' => {
            p.move_to(21., 14.);
            p.quad_to(47., 14., 72., 10.);
            p.move_to(14., 40.);
            p.quad_to(42., 38., 81., 39.);
            p.move_to(40., 16.);
            p.line_to(44., 21.);
            p.move_to(41., 37.);
            p.cubic_to(47., 48., 24., 83., 81., 66.);
        }
        '壊' => {
            p.move_to(17., 18.);
            p.quad_to(21., 38., 19., 53.);
            p.move_to(9., 40.);
            p.line_to(28., 36.);
            p.move_to(10., 62.);
            p.line_to(29., 52.);
            p.move_to(35., 19.);
            p.line_to(40., 18.);
            p.move_to(50., 17.);
            p.quad_to(64., 14., 85., 16.);
            p.move_to(60., 10.);
            p.line_to(59., 24.);
            p.move_to(39., 40.);
            p.line_to(37., 29.);
            p.quad_to(51., 24., 82., 26.);
            p.line_to(81., 38.);
            p.quad_to(60., 36., 39., 40.);
            p.move_to(52., 26.);
            p.line_to(53., 37.);
            p.move_to(68., 26.);
            p.line_to(65., 37.);
            p.move_to(39., 54.);
            p.quad_to(58., 50., 83., 50.);
            p.move_to(61., 46.);
            p.quad_to(47., 65., 29., 70.);
            p.move_to(47., 62.);
            p.line_to(46., 81.);
            p.line_to(60., 73.);
            p.move_to(80., 58.);
            p.line_to(71., 63.);
            p.move_to(65., 61.);
            p.quad_to(80., 75., 91., 80.);
        }
        'カ' | 'ガ' => {
            let dy = if ch == 'ガ' { 10. } else { 0. };
            p.move_to(15., 26. + dy);
            p.line_to(20., 26. + dy);
            p.move_to(33., 25. + dy);
            p.quad_to(54., 24. + dy, 77., 21. + dy);
            p.cubic_to(73., 63. + dy, 73., 85. + dy, 54., 67. + dy);
            p.move_to(48., 7. + dy);
            p.quad_to(42., 49. + dy, 15., 72. + dy);
            if ch == 'ガ' {
                p.move_to(67., 2.);
                p.line_to(73., 11.);
                p.move_to(80., -3.);
                p.line_to(87., 7.);
            }
        }
        _ => return None,
    }
    p.finish()?.stroke(
        &tiny_skia::Stroke {
            width: if matches!(
                ch,
                '壊' | '股'
                    | '順'
                    | '脳'
                    | '焼'
                    | '続'
                    | '切'
                    | '形'
                    | '空'
                    | '実'
                    | '命'
                    | '令'
                    | '行'
                    | '従'
                    | '間'
                    | '疼'
                    | '何'
                    | '度'
                    | '気'
                    | '持'
                    | '声'
                    | '全'
                    | '部'
                    | '飛'
                    | '生'
            ) {
                7.5
            } else {
                10.5
            },
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        },
        (em / 100.).max(1.),
    )
}

#[test]
fn seal_display_strokes_respect_cell_width_and_voicing() {
    for ch in [
        '順', 'ベ', '壊', 'カ', 'ガ', '股', '間', '疼', '何', '度', '気', '持', '声', '全', '部',
        '飛', '生',
    ] {
        let outline = seal_display_strokes(ch, 120.).unwrap();
        let b = outline.compute_tight_bounds().unwrap();
        assert!(b.left() > 0. && b.right() < 100.);
        assert_eq!(b.top() < 0., ch == 'ガ');
        assert!(b.bottom() < 100. * seal_katakana_pitch(ch, None));
    }
}

#[test]
fn seal_voiced_chevron_clears_a_following_ellipsis() {
    let pitch = seal_katakana_pitch('ベ', Some('…'));
    assert!(pitch < seal_katakana_pitch('ベ', Some('ア')));
    let b = seal_display_strokes('ベ', 100.)
        .unwrap()
        .compute_tight_bounds()
        .unwrap();
    assert!(b.bottom() < pitch * 100.);
    assert_eq!(
        seal_katakana_pitch('ガ', Some('…')),
        seal_katakana_pitch('ガ', None)
    );
}

#[test]
fn seal_na_tail_reserves_extra_space_only_before_shi() {
    assert!(seal_katakana_pitch('ナ', Some('シ')) > seal_katakana_pitch('ナ', None));
    assert_eq!(
        seal_katakana_pitch('ナ', Some('イ')),
        seal_katakana_pitch('ナ', None)
    );
}

#[test]
fn seal_fire_radical_keeps_the_entry_separate_from_the_lower_sweep() {
    let path = seal_display_strokes('焼', 100.).unwrap();
    let mut img = tiny_skia::Pixmap::new(100, 100).unwrap();
    img.fill_path(
        &path,
        &Paint::default(),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    for y in [19, 23, 34, 43] {
        assert_eq!(img.pixel(24, y).unwrap().alpha(), 255);
    }
    assert_eq!(img.pixel(24, 28).unwrap().alpha(), 0);
    for x in [18, 29] {
        assert_eq!(img.pixel(x, 43).unwrap().alpha(), 0);
    }
}

#[test]
fn seal_gate_keeps_space_above_and_below_its_inner_bar() {
    let outline = seal_display_strokes('間', 100.).unwrap();
    let mut image = tiny_skia::Pixmap::new(100, 100).unwrap();
    image.fill_path(
        &outline,
        &Paint::default(),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    for (y, alpha) in [(57, 0), (63, 255), (70, 0)] {
        assert_eq!(image.pixel(50, y).unwrap().alpha(), alpha);
    }
}

// In full-size vertical seal lettering the brush lifts at the start
// of a crossbar and around tight corners. Build each dab separately.
// The voicing marks extend just above the cell without adding advance.
fn seal_display_kana(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    let dot = |p: &mut PathBuilder, x: f32, y: f32| {
        p.move_to(x, y);
        p.cubic_to(x + 2., y - 9., x + 22., y - 7., x + 17., y + 1.);
        p.cubic_to(x + 12., y + 5., x + 1., y + 10., x, y);
        p.close();
    };
    match ch {
        '人' => {
            // The right sweep starts below the spur of the left one.
            p.move_to(43., 18.);
            p.cubic_to(41., 6., 57., 6., 53., 19.);
            p.cubic_to(48., 39., 59., 43., 51., 43.);
            p.cubic_to(45., 42., 51., 54., 20., 79.);
            p.quad_to(11., 84., 5., 75.);
            p.cubic_to(28., 66., 49., 46., 43., 18.);
            p.close();
            p.move_to(55., 48.);
            p.quad_to(54., 44., 58., 48.);
            p.quad_to(71., 66., 94., 73.);
            p.quad_to(86., 86., 78., 79.);
            p.quad_to(62., 67., 55., 48.);
        }
        'シ' => {
            for (x, y) in [(18., 8.), (15., 31.)] {
                p.move_to(x, y + 6.);
                p.quad_to(x + 1., y - 3., x + 9., y + 1.);
                p.cubic_to(x + 15., y + 5., x + 30., y + 7., x + 25., y + 15.);
                p.quad_to(x + 23., y + 20., x + 15., y + 13.);
                p.quad_to(x + 1., y + 11., x, y + 6.);
                p.close();
            }
            p.move_to(15., 72.);
            p.quad_to(16., 65., 28., 69.);
            p.cubic_to(52., 69., 73., 44., 81., 38.);
            p.cubic_to(88., 36., 79., 55., 71., 60.);
            p.cubic_to(51., 77., 18., 85., 15., 72.);
        }
        'ア' => {
            dot(&mut p, 13., 16.);
            p.move_to(36., 14.);
            p.cubic_to(33., 6., 75., 4., 83., 13.);
            p.quad_to(90., 21., 75., 23.);
            p.quad_to(66., 14., 52., 16.);
            p.quad_to(39., 18., 36., 14.);
            p.close();
            p.move_to(40., 33.);
            p.quad_to(44., 21., 51., 37.);
            p.quad_to(56., 46., 70., 31.);
            p.cubic_to(80., 23., 83., 44., 50., 47.);
            p.cubic_to(44., 64., 37., 80., 16., 75.);
            p.quad_to(11., 71., 24., 68.);
            p.quad_to(46., 62., 40., 33.);
        }
        'セ' => {
            p.move_to(29., 20.);
            p.cubic_to(29., 7., 48., 12., 39., 23.);
            p.quad_to(32., 36., 50., 32.);
            p.cubic_to(65., 32., 42., 41., 38., 43.);
            p.cubic_to(32., 80., 50., 81., 77., 72.);
            p.cubic_to(87., 68., 85., 78., 74., 81.);
            p.cubic_to(38., 91., 25., 84., 28., 54.);
            p.quad_to(29., 44., 15., 52.);
            p.cubic_to(5., 56., 4., 43., 18., 41.);
            p.quad_to(32., 37., 29., 20.);
            p.close();
            p.move_to(60., 34.);
            p.cubic_to(79., 27., 98., 39., 73., 57.);
            p.cubic_to(66., 64., 55., 57., 66., 51.);
            p.quad_to(81., 39., 64., 39.);
            p.quad_to(55., 38., 60., 34.);
        }
        'ス' => {
            p.move_to(19., 13.);
            p.quad_to(20., 3., 37., 8.);
            p.cubic_to(65., 1., 88., 10., 65., 24.);
            p.cubic_to(60., 10., 50., 15., 36., 12.);
            p.quad_to(24., 25., 19., 13.);
            p.close();
            p.move_to(13., 61.);
            p.quad_to(42., 52., 61., 29.);
            p.quad_to(68., 28., 62., 38.);
            p.cubic_to(58., 45., 88., 46., 86., 68.);
            p.quad_to(81., 75., 75., 67.);
            p.quad_to(58., 42., 52., 49.);
            p.cubic_to(36., 64., 8., 79., 13., 61.);
        }
        'ッ' => {
            for (x, y) in [(30., 3.), (49., 2.)] {
                p.move_to(x, y + 6.);
                p.cubic_to(x + 1., y - 12., x + 15., y + 10., x + 13., y + 22.);
                p.quad_to(x + 6., y + 29., x + 4., y + 17.);
                p.close();
            }
            p.move_to(82., 16.);
            p.cubic_to(67., -8., 104., -3., 84., 19.);
            p.cubic_to(84., 37., 72., 48., 54., 54.);
            p.quad_to(46., 55., 47., 47.);
            p.quad_to(76., 33., 82., 16.);
        }
        'キ' => {
            dot(&mut p, 4., 55.);
            p.move_to(10., 34.);
            p.cubic_to(5., 16., 47., 35., 36., 14.);
            p.cubic_to(30., 3., 52., 3., 47., 15.);
            p.cubic_to(41., 31., 72., 12., 72., 25.);
            p.cubic_to(72., 32., 49., 28., 45., 36.);
            p.cubic_to(41., 42., 33., 27., 20., 35.);
            p.quad_to(11., 40., 10., 34.);
            p.close();
            p.move_to(25., 52.);
            p.cubic_to(25., 46., 37., 51., 42., 42.);
            p.cubic_to(45., 37., 47., 45., 66., 42.);
            p.cubic_to(87., 39., 88., 55., 66., 52.);
            p.cubic_to(47., 49., 68., 68., 62., 82.);
            p.cubic_to(55., 94., 50., 72., 46., 60.);
            p.cubic_to(42., 50., 25., 58., 25., 52.);
            p.close();
        }
        'チ' => {
            dot(&mut p, 4., 43.);
            p.move_to(17., 21.);
            p.cubic_to(17., 13., 29., 19., 36., 16.);
            p.cubic_to(57., 11., 69., -1., 71., 9.);
            p.cubic_to(74., 18., 52., 17., 51., 29.);
            p.cubic_to(49., 41., 80., 30., 84., 40.);
            p.cubic_to(87., 51., 70., 46., 62., 45.);
            p.cubic_to(40., 44., 66., 81., 24., 82.);
            p.cubic_to(15., 83., 16., 73., 24., 73.);
            p.cubic_to(42., 69., 46., 48., 29., 48.);
            p.cubic_to(18., 46., 22., 40., 33., 39.);
            p.cubic_to(46., 38., 42., 20., 32., 25.);
            p.quad_to(18., 29., 17., 21.);
            p.close();
        }
        'ラ' => {
            p.move_to(16., 5.);
            p.cubic_to(18., -5., 41., 8., 65., 1.);
            p.cubic_to(78., 0., 75., 13., 61., 11.);
            p.cubic_to(47., 9., 15., 17., 16., 5.);
            p.close();
            p.move_to(10., 28.);
            p.cubic_to(10., 20., 34., 24., 64., 21.);
            p.cubic_to(101., 15., 73., 61., 36., 70.);
            p.cubic_to(22., 74., 22., 62., 33., 61.);
            p.cubic_to(53., 58., 77., 32., 62., 30.);
            p.cubic_to(43., 26., 11., 42., 10., 28.);
        }
        'ィ' => {
            // Retain the detached brush tip above the sloping stroke.
            dot(&mut p, 70., 4.);
            p.move_to(27., 31.);
            p.cubic_to(25., 24., 46., 28., 68., 11.);
            p.cubic_to(78., 7., 75., 17., 61., 24.);
            p.quad_to(56., 32., 51., 29.);
            p.cubic_to(46., 29., 30., 40., 27., 31.);
            p.close();
            p.move_to(54., 35.);
            p.cubic_to(58., 29., 63., 41., 61., 49.);
            p.cubic_to(62., 65., 51., 65., 53., 50.);
            p.quad_to(50., 45., 54., 35.);
        }
        'コ' | 'ゴ' => {
            let dy = if ch == 'ゴ' { 11. } else { 0. };
            dot(&mut p, 15., 14. + dy);
            p.move_to(39., 13. + dy);
            p.cubic_to(39., 4. + dy, 51., 11. + dy, 59., 9. + dy);
            p.cubic_to(74., 1. + dy, 95., 17. + dy, 79., 29. + dy);
            p.quad_to(72., 32. + dy, 72., 27. + dy);
            p.quad_to(68., 15. + dy, 61., 17. + dy);
            p.quad_to(43., 23. + dy, 39., 13. + dy);
            p.close();
            p.move_to(74., 39. + dy);
            p.cubic_to(86., 32. + dy, 75., 48. + dy, 80., 54. + dy);
            p.cubic_to(80., 78. + dy, 71., 69. + dy, 59., 66. + dy);
            p.line_to(40., 67. + dy);
            p.cubic_to(28., 62. + dy, 27., 64. + dy, 21., 69. + dy);
            p.cubic_to(11., 74. + dy, 7., 57. + dy, 23., 57. + dy);
            p.line_to(32., 60. + dy);
            p.quad_to(46., 55. + dy, 62., 56. + dy);
            p.quad_to(69., 59. + dy, 74., 39. + dy);
        }
        'デ' => {
            p.move_to(14., 16.);
            p.cubic_to(16., 7., 25., 16., 32., 11.);
            p.cubic_to(49., 13., 68., 6., 70., 15.);
            p.cubic_to(70., 22., 58., 18., 46., 21.);
            p.cubic_to(25., 15., 24., 29., 14., 18.);
            p.close();
            dot(&mut p, 3., 38.);
            p.move_to(28., 36.);
            p.quad_to(34., 30., 46., 34.);
            p.cubic_to(55., 32., 87., 28., 78., 42.);
            p.cubic_to(76., 46., 49., 36., 46., 49.);
            p.cubic_to(44., 64., 41., 74., 17., 81.);
            p.quad_to(10., 80., 11., 73.);
            p.cubic_to(23., 69., 36., 60., 39., 49.);
            p.quad_to(40., 43., 28., 39.);
        }
        'マ' => {
            dot(&mut p, 8., 16.);
            p.move_to(33., 14.);
            p.cubic_to(35., 2., 91., 1., 83., 22.);
            p.quad_to(79., 32., 57., 53.);
            p.cubic_to(52., 56., 69., 56., 65., 68.);
            p.cubic_to(43., 74., 49., 46., 25., 42.);
            p.cubic_to(18., 41., 22., 29., 32., 36.);
            p.quad_to(43., 47., 49., 44.);
            p.cubic_to(89., 19., 77., 13., 55., 13.);
            p.quad_to(31., 18., 33., 14.);
        }
        'レ' => {
            p.move_to(24., 22.);
            p.cubic_to(21., 13., 21., 3., 32., 4.);
            p.cubic_to(46., 7., 27., 16., 30., 24.);
            p.cubic_to(38., 41., 26., 70., 45., 62.);
            p.cubic_to(70., 55., 83., 31., 88., 39.);
            p.cubic_to(93., 48., 48., 82., 30., 72.);
            p.cubic_to(15., 68., 26., 35., 24., 22.);
        }
        'イ' => {
            dot(&mut p, 70., 5.);
            p.move_to(11., 36.);
            p.cubic_to(12., 28., 36., 32., 49., 23.);
            p.cubic_to(61., 19., 75., 6., 73., 16.);
            p.cubic_to(69., 26., 57., 30., 53., 39.);
            p.quad_to(51., 42., 45., 35.);
            p.cubic_to(35., 36., 16., 49., 11., 36.);
            p.close();
            p.move_to(48., 46.);
            p.quad_to(54., 38., 56., 48.);
            p.line_to(58., 61.);
            p.cubic_to(55., 68., 56., 83., 46., 73.);
            p.quad_to(43., 60., 48., 46.);
        }
        'ノ' => {
            p.move_to(70., 12.);
            p.cubic_to(58., 0., 89., -10., 84., 4.);
            p.cubic_to(70., 33., 52., 62., 21., 66.);
            p.quad_to(11., 67., 15., 58.);
            p.line_to(31., 52.);
            p.quad_to(64., 29., 70., 12.);
        }
        _ => {
            let Some(outline) = seal_display_strokes(ch, em) else {
                return false;
            };
            p.push_path(&outline);
        }
    }
    p.close();
    if matches!(ch, 'ゴ' | 'デ' | 'ブ') {
        // Leave the sloping shoulder clear of the two voicing strokes.
        let marks = if ch == 'ブ' {
            [(75., -3.), (84., -8.)]
        } else {
            [(69., 3.), (79., -2.)]
        };
        for (x, y) in marks {
            p.move_to(x, y);
            p.quad_to(x + 3., y - 6., x + 7., y - 1.);
            p.line_to(x + 16., y + 12.);
            p.quad_to(x + 16., y + 17., x + 10., y + 16.);
            p.quad_to(x + 9., y + 11., x, y);
            p.close();
        }
    }
    let (left, inset) = match ch {
        'ケ' => (-0.505, -0.018),
        '脳' => (-0.506, -0.007),
        '焼' => (-0.513, -0.027),
        '切' => (-0.507, -0.04),
        '続' => (-0.5, -0.02),
        '形' => (-0.51, 0.067),
        '人' => (-0.5, 0.05),
        'ポ' => (-0.495, 0.025),
        '空' => (-0.506, 0.007),
        '令' => (-0.506, 0.027),
        'ヲ' => (-0.5, 0.04),
        '行' => (-0.493, 0.033),
        '従' => (-0.513, 0.04),
        'ッ' => (-0.5, 0.067),
        '全' => (-0.5, 0.046),
        'ブ' => (-0.535, 0.095),
        '飛' => (-0.506, -0.025),
        'ゾ' => (-0.493, 0.055),
        'フ' | 'ァ' => (-0.48, 0.055),
        '声' => (-0.535, 0.06),
        'キ' | 'チ' => (-0.475, 0.),
        '壊' => (-0.53, 0.03),
        'サ' => (-0.5, 0.03),
        'ィ' => (-0.44, 0.06),
        'ラ' => (-0.48, 0.),
        _ => (-0.5, 0.),
    };
    let transform = Transform::from_row(
        em * width / 100.,
        0.,
        0.,
        em / 100.,
        em * width * left,
        top + em * inset,
    );
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn seal_display_ideographs_keep_their_counters_and_pitch() {
    for width in [0.7, 1., 1.4] {
        for ch in "ポヲ人形空実命令行従焼脳続切ケ".chars() {
            let mut p = PathBuilder::new();
            assert!(seal_display_kana(&mut p, ch, 0., 100., width));
            let outline = p.finish().unwrap();
            let b = outline.compute_tight_bounds().unwrap();
            assert!(
                b.top() > 0. && b.bottom() < seal_katakana_pitch(ch, None) * 100.,
                "{ch}: {b:?}"
            );
            assert!(b.left() > -50. * width && b.right() < 50. * width);
            if ch == 'ポ' || ch == '命' {
                let mut img = tiny_skia::Pixmap::new(160, 100).unwrap();
                img.fill_path(
                    &outline,
                    &Paint::default(),
                    FillRule::Winding,
                    Transform::from_translate(80., 0.),
                    None,
                );
                let alpha = |x: f32, y| {
                    img.pixel((80. + (x - 50.) * width) as u32, y)
                        .unwrap()
                        .alpha()
                };
                let (x, y) = if ch == 'ポ' { (81., 21) } else { (27., 64) };
                assert_eq!(alpha(x, y), 0);
                assert!(alpha(x - 9., y) > 200);
            }
        }
    }
}

#[test]
fn substituted_display_letters_keep_proportional_bounds() {
    for ch in ['シ', 'ア', 'セ', 'さ'] {
        let bounds = |width| {
            let mut p = PathBuilder::new();
            assert!(if ch == 'さ' {
                display_mincho_symbol(&mut p, ch, 10., 100., width)
            } else {
                seal_display_kana(&mut p, ch, 10., 100., width)
            });
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let normal = bounds(1.);
        let narrow = bounds(0.5);
        assert!(normal.left() > -50. && normal.right() < 50.);
        assert!(normal.top() >= 10. && normal.bottom() < 110.);
        assert!((normal.width() - narrow.width() * 2.).abs() < 0.01);
        assert!((normal.height() - narrow.height()).abs() < 0.01);
    }
}

#[test]
fn voiced_seal_kana_clear_their_marks_within_a_shorter_cell() {
    let bounds = |ch| {
        let mut p = PathBuilder::new();
        assert!(seal_display_kana(&mut p, ch, 30., 100., 1.));
        p.finish().unwrap().compute_tight_bounds().unwrap()
    };
    for ch in [
        'コ', 'ゴ', 'マ', 'レ', 'イ', 'ノ', 'デ', 'ラ', 'ィ', 'ニ', 'ナ', 'ウ', 'ヨ', 'モ', 'ク',
        'ル', 'テ', 'エ', 'サ', 'ト', 'ワ', '二', 'キ', 'チ', 'ゾ', 'フ', 'ァ',
    ] {
        let b = bounds(ch);
        assert!(b.left() > -50. && b.right() < 50.);
        assert!(
            b.bottom() < 30. + seal_katakana_pitch(ch, None) * 100.,
            "{ch}: {b:?}"
        );
    }
    assert!(bounds('ブ').bottom() > bounds('フ').bottom());
    assert!(bounds('ブ').bottom() < 30. + 100. * seal_katakana_pitch('ブ', None));
    assert!(bounds('ゴ').top() < 30.);
    assert!(bounds('コ').top() > 30.);
    assert!(bounds('ゴ').bottom() > bounds('コ').bottom());
    assert!(bounds('ィ').left() > bounds('イ').left());
    assert!(bounds('ァ').left() > bounds('フ').left());
    assert!(bounds('ゾ').top() < bounds('フ').top());
    assert!(bounds('ィ').height() < bounds('イ').height());
    assert!(seal_ra_inset(Some('サ')) > seal_ra_inset(Some('マ')));
    assert!(
        bounds('ラ').bottom() + 100. * seal_ra_inset(Some('サ'))
            < 30. + 100. * seal_katakana_pitch('ラ', None)
    );
}

// Inline dots sit closer to a preceding ideograph. Final dots
// keep their own cell, as do dots following proportional kana.
fn seal_display_dot_inset(line: &str, at: usize) -> f32 {
    if let Some(before) = line.get(..at)
        && before.ends_with(|c| matches!(c, '一'..='鿿'))
        && line[at..]
            .strip_prefix('…')
            .is_some_and(|tail| !tail.is_empty())
    {
        -0.08
    } else {
        seal_small_tsu_inset(line, at)
    }
}

#[test]
fn seal_inline_dots_after_ideographs_have_a_higher_bearing() {
    let after = |s: &str| seal_display_dot_inset(s, '山'.len_utf8());
    assert!(after("山…カ") < 0.);
    assert_eq!(after("山…"), 0.);
    assert_eq!(after("カ…山"), 0.);
    assert_eq!(after("カ…ッ"), seal_small_tsu_inset("…ッ", 0));
}

// Raise the dots with the small kana to keep the last dot clear of
// the first stroke. Changing advance would recenter the entire column.
fn seal_small_tsu_inset(line: &str, at: usize) -> f32 {
    let Some(tail) = line.get(at..) else {
        return 0.;
    };
    if tail.starts_with('!') && line[..at].ends_with("ッッ") {
        // Folded punctuation follows the raised pair with a small gap.
        -0.07
    } else if tail.starts_with("…ッッ") {
        -0.12
    } else if tail.starts_with("…ッ") {
        -0.04
    } else if tail.starts_with('ッ') {
        if tail.starts_with("ッッ") || line[..at].ends_with('ッ') {
            -0.09
        } else if line[..at].ends_with('…') {
            -0.035
        } else {
            0.
        }
    } else {
        0.
    }
}

#[test]
fn seal_dots_clear_single_and_repeated_small_tsu() {
    for line in ["…ッ", "…ッッ"] {
        let last_dot = seal_small_tsu_inset(line, 0) + 5. / 6. + 1. / 15.;
        let start =
            seal_katakana_pitch('…', Some('ッ')) + seal_small_tsu_inset(line, '…'.len_utf8());
        let mut p = PathBuilder::new();
        assert!(seal_display_kana(&mut p, 'ッ', start, 1., 1.));
        assert!(p.finish().unwrap().compute_tight_bounds().unwrap().top() > last_dot);
    }
    assert_eq!(
        seal_small_tsu_inset("ッッ", 0),
        seal_small_tsu_inset("ッッ", 3)
    );
    assert_eq!(seal_small_tsu_inset("…カ", 0), 0.);
    assert_eq!(seal_small_tsu_inset("山ッ", 3), 0.);
}

#[test]
fn folded_seal_marks_clear_the_raised_small_kana() {
    let line = "ッッ!!";
    let mut kana = PathBuilder::new();
    let top = seal_small_tsu_inset(line, 'ッ'.len_utf8());
    assert!(seal_display_kana(&mut kana, 'ッ', top, 1., 1.));
    let end = kana
        .finish()
        .unwrap()
        .compute_tight_bounds()
        .unwrap()
        .bottom();
    let offset = seal_small_tsu_inset(line, "ッッ".len());
    assert!(offset < 0.);
    assert_eq!(seal_small_tsu_inset("ッ!!", 'ッ'.len_utf8()), 0.);
    for marks in ["!!", "!!!", "!!!!"] {
        let mut p = PathBuilder::new();
        assert!(seal_exclamations(
            &mut p,
            marks,
            seal_katakana_pitch('ッ', Some('!')) + offset,
            1.
        ));
        assert!(p.finish().unwrap().compute_tight_bounds().unwrap().top() > end);
    }
}

#[test]
fn seal_small_tsu_and_su_fit_their_vertical_cells() {
    for ch in ['ス', 'ッ'] {
        let mut p = PathBuilder::new();
        assert!(seal_display_kana(&mut p, ch, 0., 100., 1.));
        let bounds = p.finish().unwrap().compute_tight_bounds().unwrap();
        assert!(bounds.top() > 0. && bounds.bottom() < 100. * seal_katakana_pitch(ch, None));
        assert!(bounds.right() < 50.);
        assert_eq!(bounds.left() > -25., ch == 'ッ');
    }
}

#[test]
fn seal_katakana_reserves_space_for_small_vowels_and_voicing() {
    let pitch = |ch| seal_katakana_pitch(ch, None);
    assert!(pitch('ィ') < pitch('イ'));
    assert!(pitch('ィ') > pitch('ッ'));
    assert!(pitch('カ') < pitch('ガ'));
    assert!(pitch('ニ') < pitch('カ'));
    assert_eq!(pitch(' '), 1.);
    assert!(seal_katakana_pitch('…', Some('!')) > pitch('…'));
    assert!(seal_katakana_pitch('イ', Some('ィ')) < pitch('イ'));
    assert!(seal_katakana_pitch('キ', Some('モ')) > pitch('キ'));
    assert!(seal_column_pitch(Some('タ'), 'チ', None) > pitch('チ'));
    assert_eq!(seal_column_pitch(Some('山'), 'チ', None), pitch('チ'));
}

// In resized columns only use brush outlines with known bearings.
// Other letters retain their proportional fallback and advance.
fn resized_seal_bearing(ch: char) -> Option<(f32, f32)> {
    match ch {
        'ク' => Some((0.04, 0.035)),
        'ル' => Some((0., 0.065)),
        _ => None,
    }
}

#[test]
fn resized_seal_bearings_are_independent_of_small_vowel_spacing() {
    let (x, top) = resized_seal_bearing('ク').unwrap();
    let (center, lower) = resized_seal_bearing('ル').unwrap();
    assert!(center < x && top < lower);
    assert_eq!(resized_seal_bearing('ゥ'), None);
}

fn enlarged_seal_kana(ch: char) -> Option<(f32, f32)> {
    // The pair is the leading inset and advance reduction in em.
    match ch {
        'ァ' | 'ィ' | 'ゥ' | 'ェ' | 'ォ' => Some((0.055, 0.25)),
        'ッ' => Some((0.18, 0.40)),
        _ => None,
    }
}

// Scale the ink independently of the proportional advance. A column
// starting in katakana has less top bearing than a mixed column.
fn seal_column_ink(ch: char, initial_kana: bool, enlarged: bool) -> (f32, f32) {
    match ch {
        '一'..='鿿' if !enlarged => (0.9, 0.095),
        'ァ'..='ヺ' if enlarged => (0.92, 0.),
        'ァ'..='ヺ' if initial_kana => (1., -0.085),
        'ァ'..='ヺ' => (0.94, 0.),
        _ => (1., 0.),
    }
}

#[test]
fn mixed_seal_columns_keep_kana_clear_of_leading_kanji() {
    let (_, lead) = seal_column_ink('カ', true, false);
    let (_, mixed) = seal_column_ink('カ', false, false);
    assert!(lead < mixed);
    assert_eq!(
        seal_column_ink('カ', true, true),
        seal_column_ink('カ', false, true)
    );
    assert_eq!(seal_column_ink('あ', false, false), (1., 0.));
}

#[test]
fn enlarged_seal_small_vowels_leave_more_room_than_small_tsu() {
    let vowel = enlarged_seal_kana('ゥ').unwrap();
    let tsu = enlarged_seal_kana('ッ').unwrap();
    assert!(vowel.0 < tsu.0 && vowel.1 < tsu.1);
    assert_eq!(enlarged_seal_kana('ウ'), None);
    assert_eq!(enlarged_seal_kana('っ'), None);
}

fn column_span(
    text: &str,
    size: f32,
    spacing: &[(usize, usize, f32)],
    allow_spacer: bool,
) -> Option<f32> {
    let mut span = size;
    let mut rows = lines(text).peekable();
    while let Some((offset, line)) = rows.next() {
        // An interior empty paragraph with a saved pitch reserves a
        // vertical column. Never infer spacing from a blank end column.
        if line.trim().is_empty()
            && !(allow_spacer
                && line.is_empty()
                && offset > 0
                && rows.peek().is_some()
                && value_at(spacing, offset).is_some())
        {
            return None;
        }
        if rows.peek().is_some() {
            span += (size + value_at(spacing, offset).unwrap_or_default()).round();
        }
    }
    (span > size).then_some(span)
}

fn single_seal_heading(text: &str, size: f32, width: f32, height: f32) -> bool {
    !text.contains(['\r', '\n'])
        && (width - size).abs() <= 1.
        && terminal_group_fits(text, size, height)
}

#[test]
fn a_single_seal_heading_needs_one_column_and_a_grouped_advance() {
    assert!(single_seal_heading("空気!!!", 100., 100., 280.));
    assert!(!single_seal_heading("空気!!!", 100., 170., 280.));
    assert!(!single_seal_heading("空気!!!", 100., 100., 500.));
    assert!(!single_seal_heading("空\n気!!!", 100., 100., 180.));
}

fn seal_columns(text: &str, size: f32, width: f32, spacing: &[(usize, usize, f32)]) -> bool {
    column_span(text, size, spacing, true).is_some_and(|span| (span - width).abs() <= size * 0.04)
}

// A whole-column size override scales the percentage gap following
// that column. The last column contributes only its own em.
fn sized_seal_columns(
    text: &str,
    base: f32,
    width: f32,
    spacing: &[(usize, usize, f32)],
    sizes: &[(usize, usize, f32)],
) -> bool {
    let mut span = 0.;
    let mut count = 0;
    let mut columns = lines(text).peekable();
    while let Some((offset, column)) = columns.next() {
        let em = value_at(sizes, offset).unwrap_or(base).round();
        if column.trim().is_empty()
            || em < base.round()
            || column
                .char_indices()
                .any(|(i, _)| value_at(sizes, offset + i).unwrap_or(base).round() != em)
        {
            return false;
        }
        count += 1;
        let gap = if columns.peek().is_some() {
            value_at(spacing, offset).unwrap_or_default() * em / base.round().max(1.)
        } else {
            0.
        };
        span += (em + gap).round();
    }
    count > 1 && (width - span).abs() <= base * 0.04
}

#[test]
fn seal_column_width_tracks_overrides_and_percentage_spacing() {
    let spacing = [(0, 10, 20.)];
    let fits = |width, sizes: &[(usize, usize, f32)]| {
        sized_seal_columns("春\n夏秋", 100., width, &spacing, sizes)
    };
    assert!(fits(270., &[(4, 10, 150.)]));
    assert!(fits(300., &[(0, 3, 150.), (4, 10, 120.)]));
    assert!(!fits(220., &[(4, 10, 150.)]));
    assert!(!fits(270., &[(4, 7, 150.)]));
}

#[test]
fn seal_spacer_column_requires_saved_pitch_and_matching_width() {
    let spacing = [(0, 10, 20.)];
    assert!(seal_columns("空\r\n\r\n海", 100., 340., &spacing));
    assert!(!seal_columns("空\r\n\r\n海", 100., 220., &spacing));
    assert!(!seal_columns("空\n\n海", 100., 320., &[(0, 3, 20.)]));
    assert!(!seal_columns("\n海", 100., 220., &spacing));
    assert!(!seal_columns("空\n\n", 100., 220., &spacing));
    assert_eq!(column_span("空\n\n海", 100., &spacing, false), None);
}

#[test]
fn proportional_seal_columns_preserve_the_cross_axis_pitch() {
    assert!(seal_columns("空き\n文字", 100., 231., &[(0, 6, 30.)]));
    assert!(!seal_columns("空き\n文字", 100., 201., &[(0, 6, 30.)]));
    assert!(!seal_columns("空き\n\n文字", 100., 300., &[]));
    assert!(!seal_columns("文字", 100., 100., &[]));
    assert!(seal_advance_reduction('ァ') > seal_advance_reduction('ア'));
    assert!(seal_advance_reduction('ア') > seal_advance_reduction('漢'));
    assert_eq!(seal_advance_reduction('!'), 0.);
}

// The display face fits paired punctuation into one vertical cell
// even in a column with multiple point sizes.
fn mystery_pair(text: &str, index: usize) -> bool {
    matches!(text.as_bytes().get(index), Some(b'!' | b'?'))
        && mark_pair(text, index)
        && punctuation_cell(text, index)
}

#[test]
fn mystery_pairs_include_interior_marks_but_exclude_longer_groups() {
    let text = "甲!?乙!!";
    for (i, c) in text.char_indices() {
        assert_eq!(mystery_pair(text, i), c.is_ascii());
    }
    for s in ["!!?", "!1", "A?", "!", "12"] {
        assert!(!(0..s.len()).any(|i| mystery_pair(s, i)));
    }
}

fn mystery_face(family: &str, postscript: Option<&str>) -> bool {
    matches!(family, "FOT-コミックミステリ Std DB" | "ComicMysteryStd-DB")
        || postscript == Some("ComicMysteryStd-DB")
}

// Explicit style runs store the PostScript name, even if they repeat
// the object's default family. A different run face takes precedence.
fn mystery_run(family: &str, postscript: Option<&str>, requested: Option<&str>) -> bool {
    match requested {
        Some(name) => mystery_face(name, None),
        None => mystery_face(family, postscript),
    }
}

#[test]
fn mystery_symbol_fallback_resolves_the_active_run() {
    let family = "FOT-コミックミステリ Std DB";
    let ps = Some("ComicMysteryStd-DB");
    assert!(mystery_run(family, ps, None));
    assert!(mystery_run(family, ps, ps));
    assert!(mystery_run("Other", None, ps));
    assert!(!mystery_run(family, ps, Some("Other")));
}

// A final paragraph break may leave fractional space after folded
// punctuation in HG Mincho. Keep the upright origin instead of fitting
// the first ink edge to the padded rectangle.
fn folded_mincho_tail(text: &str, em: f32, spare: f32) -> bool {
    let Some(row) = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\r', '\n']))
    else {
        return false;
    };
    !row.contains(['\r', '\n'])
        && ["!!", "!?", "?!", "??"]
            .iter()
            .any(|suffix| row.ends_with(suffix))
        && (0.0..em).contains(&spare)
}

#[test]
fn folded_mincho_tail_allows_only_partial_unused_cells() {
    assert!(folded_mincho_tail("空!!\r\n", 100., 60.));
    assert!(folded_mincho_tail("空!?\n", 100., 75.));
    for s in ["空!!", "空!\n", "朝\n空!!\n", "空!!\n\n"] {
        assert!(!folded_mincho_tail(s, 100., 60.));
    }
    assert!(!folded_mincho_tail("空!!\n", 100., 100.));
    assert!(!folded_mincho_tail("空!!\n", 100., -5.));
}

// A trailing paragraph break can carry spacing records without
// reserving a visible column. Accept its rounded em only when both
// the column advances and the longest line fit the stored rectangle.
fn visible_column_size(
    text: &str,
    size: f32,
    width: f32,
    height: f32,
    spacing: &[(usize, usize, f32)],
) -> Option<f32> {
    let visible = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\r', '\n']))?;
    let em = dialogue_size(size, height, visible);
    if em == size || !visible.contains(['\r', '\n']) {
        return None;
    }
    let span = column_span(visible, em, spacing, false)?;
    ((width - span).abs() <= em * 0.06).then_some(em)
}

#[test]
fn trailing_break_requires_matching_visible_column_span() {
    let pitch = [(0, 16, 20.)];
    let select = |w, h| visible_column_size("甲乙\r\n丙丁\r\n", 99.6, w, h, &pitch);
    assert_eq!(select(220., 200.), Some(100.));
    // A final break does not reserve a fourth cell when all three
    // visible columns account for the saved width and rounded height.
    assert_eq!(
        visible_column_size("あいう\nえお\nかき\n", 89.7, 324., 271., &[(0, 32, 27.)]),
        Some(90.)
    );
    assert_eq!(select(340., 200.), None);
    assert_eq!(select(220., 190.), None);
    assert!(visible_column_size("甲\n\n乙\n", 99.6, 340., 100., &pitch).is_none());
}

// Converted ComicStudio GA and GT advance an ASCII space by 30% of
// the upright cell. Imported overrides keep the parent face's quarter em.
fn converted_space_advance(layout: &TextGlyphLayout<'_>, imported: bool, em: f32) -> Option<f32> {
    (layout.converted_vertical()
        && matches!(layout.font, "ComicStudio-GA" | "ComicStudio-GT")
        && !imported)
        .then_some(em * 0.30)
}

#[test]
fn converted_gothic_spaces_use_the_same_pitch_inside_and_before_text() {
    let mut layout = vertical_spacing_layout();
    layout.font = "ComicStudio-GT";
    let pitch = converted_space_advance(&layout, false, 141.).unwrap();
    assert!((pitch * 2. - 84.6).abs() < 0.001);
    assert_eq!(converted_space_advance(&layout, true, 141.), None);
    layout.font = "HG明朝B";
    assert_eq!(converted_space_advance(&layout, false, 141.), None);
}

#[test]
fn antique_inline_spaces_accumulate_without_cell_rounding() {
    let mut layout = vertical_spacing_layout();
    layout.font = "ComicStudio-GA";
    let space = converted_space_advance(&layout, false, 125.).unwrap();
    assert_eq!(space * 2., 75.);
    assert_eq!(converted_space_advance(&layout, true, 125.), None);
    layout.vertical = false;
    assert_eq!(converted_space_advance(&layout, false, 125.), None);
}

// Converted dialogue can store a nominal full-cell frame even
// when small kana shorten the line. The outlines use the rounded em,
// but the pen advances by the truncated source em before kana spacing.
fn converted_pitch(font: &str, text: &str, source: f32, em: f32, extent: f32) -> Option<f32> {
    let mincho = font == "ＤＦＧ極太明朝体" && text.contains(['\r', '\n']);
    let gothic = font == "ComicStudio-GT" && text.contains(['\r', '\n']);
    if !(mincho || gothic || matches!(font, "ComicStudio-GA" | "ComicStudio-PGA"))
        || source < 1.
        || em <= source
        || text.chars().any(|ch| ch.is_ascii_alphanumeric())
        || !text.chars().any(|ch| converted_spacing(ch, em).1 > 0.)
    {
        return None;
    }
    let cells = lines(text).map(|(_, row)| row.chars().count()).max()?;
    let tolerance = if text.contains(['\r', '\n']) { 2. } else { 0. };
    // Converted GT retains the smaller advance only when the saved
    // frame falls short of the rounded cells. Exact frames keep full pitch.
    let residual = extent - cells as f32 * em;
    (residual.abs() <= tolerance && (!gothic || residual < 0.)).then(|| source.floor())
}

#[test]
fn converted_gothic_uses_source_pitch_in_short_multicolumn_frames() {
    let pitch = |text, height| converted_pitch("ComicStudio-GT", text, 79.67, 80., height);
    assert_eq!(pitch("森\nきっと", 239.), Some(79.));
    assert_eq!(pitch("森\nきっと", 238.), Some(79.));
    for height in [237., 240., 241.] {
        assert_eq!(pitch("森\nきっと", height), None);
    }
    assert_eq!(pitch("森\nあいう", 239.), None);
    assert_eq!(pitch("きっと", 239.), None);
}

#[test]
fn converted_mincho_retains_the_source_pitch_in_full_multicolumn_frames() {
    let pitch = |text, height| converted_pitch("ＤＦＧ極太明朝体", text, 99.75, 100., height);
    assert_eq!(pitch("次\nショー", 301.), Some(99.));
    assert_eq!(pitch("ショー", 300.), None);
    assert_eq!(pitch("次\nショー", 275.), None);
    assert_eq!(pitch("次\nあいう", 300.), None);
}

#[test]
fn converted_kana_keep_source_pitch_in_nominal_frames() {
    let pitch = |text, size, extent| {
        converted_pitch(
            "ComicStudio-GA",
            text,
            size,
            dialogue_size(size, extent, text),
            extent,
        )
    };
    assert_eq!(pitch("きっと", 66.67, 201.), Some(66.));
    assert_eq!(pitch("きっと\r\n空", 66.67, 199.), Some(66.));
    assert_eq!(pitch("きっと", 66.67, 199.), None);
    assert_eq!(pitch("きっと", 67., 201.), None);
    assert_eq!(pitch("あした", 66.67, 201.), None);
    assert_eq!(pitch("きっA", 66.67, 201.), None);
    assert_eq!(converted_pitch("Other", "きっと", 66.67, 67., 201.), None);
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

// Imported block capitals use even side bearings and a few distinct
// ink widths. Keep those proportions when fitting the saved row.
fn gothic_cap_metrics(ch: u8, size: f32) -> (f32, f32) {
    let width = size
        * match ch {
            b'I' => 0.15,
            b'J' => 0.5,
            b'E' | b'F' | b'L' => 0.59,
            b'C' | b'G' | b'O' | b'Q' => 0.68,
            b'M' | b'W' => 0.85,
            _ => 0.63,
        };
    (width, width + size * 0.10)
}

#[test]
fn gothic_caps_have_even_gaps_and_proportional_ink() {
    let cell = |ch| gothic_cap_metrics(ch, 100.);
    assert!(cell(b'I').0 < cell(b'E').0);
    assert!(cell(b'E').0 < cell(b'N').0);
    assert_eq!(cell(b'O'), cell(b'C'));
    assert!(cell(b'W').0 > cell(b'O').0);
    for ch in b'A'..=b'Z' {
        let (width, advance) = cell(ch);
        assert!((advance - width - 10.).abs() < 0.001);
    }
}

// The em-high box of a mixed caption includes trailing space. Keep
// natural advances there. An all-capital display line instead fills
// the span between its two narrow side bearings.
fn gothic_row_placement(
    width: f32,
    height: f32,
    ink: Rect,
    caps: bool,
) -> Option<(f32, f32, f32, f32)> {
    if !caps {
        return Some((1., 1., 0., height * 0.895));
    }
    let bearing = height * 0.047;
    let sx = (width - 2. * bearing) / ink.width();
    let sy = height * 0.88 / ink.height();
    ((0.65..=1.6).contains(&sx) && (0.65..=1.6).contains(&sy)).then_some((
        sx,
        sy,
        bearing - ink.left() * sx,
        (height - (ink.top() + ink.bottom()) * sy) * 0.5,
    ))
}

#[test]
fn proportional_gothic_captions_reserve_trailing_space_except_for_capitals() {
    let ink = Rect::from_xywh(8., -76., 300., 80.).unwrap();
    let (sx, sy, x, y) = gothic_row_placement(360., 100., ink, true).unwrap();
    assert!((x + sx * ink.left() - 4.7).abs() < 0.001);
    assert!((x + sx * ink.right() - 355.3).abs() < 0.001);
    assert!((y + sy * ink.top() - 6.).abs() < 0.001);
    assert_eq!(
        gothic_row_placement(360., 100., ink, false),
        Some((1., 1., 0., 89.5))
    );
    assert!(gothic_row_placement(900., 100., ink, true).is_none());
}

// If the full advance agrees with the saved width, preserve the
// outer bearings and center only the ink height.
fn display_placement(
    area: Rect,
    ink: Rect,
    left: f32,
    width: f32,
    advance: f32,
) -> Option<(f32, f32, f32)> {
    ((width - advance).abs() <= 2. && ink.height() <= area.height()).then_some((
        1.,
        left,
        area.top() + (area.height() - ink.top() - ink.bottom()) * 0.5,
    ))
}

#[test]
fn display_width_includes_outer_bearings() {
    let area = Rect::from_xywh(13., 6., 98., 40.).unwrap();
    let ink = Rect::from_xywh(4., -30., 90., 32.).unwrap();
    assert_eq!(
        display_placement(area, ink, 12., 100., 99.),
        Some((1., 12., 40.))
    );
    assert!(display_placement(area, ink, 12., 100., 90.).is_none());
}

// Approximate the advance and ink width separately in ems. In particular,
// the narrow stem of I and the wide bowls of O don't share a side bearing.
fn serif_cap(ch: char) -> (f32, f32) {
    match ch {
        'I' => (0.36, 0.28),
        'M' | 'W' => (0.93, 0.87),
        'O' | 'Q' => (0.80, 0.71),
        'D' => (0.78, 0.68),
        'G' => (0.82, 0.72),
        'A' | 'V' => (0.72, 0.77),
        'H' | 'N' | 'U' => (0.76, 0.73),
        'S' => (0.68, 0.56),
        'K' | 'X' | 'Y' => (0.71, 0.70),
        '：' => (1., 0.13),
        '１' => (1., 0.36),
        '０'..='９' => (1., 0.66),
        _ => (0.70, 0.62),
    }
}

// Advance and ink width in em for a geometric sans heading.
fn sans_cap(ch: char) -> (f32, f32) {
    match ch {
        '!' => (0.44, 0.18),
        'I' => (0.33, 0.18),
        'J' => (0.64, 0.54),
        'E' | 'F' => (0.71, 0.64),
        'L' => (0.74, 0.60),
        'A' | 'V' | 'Y' => (0.86, 0.83),
        'C' | 'G' | 'O' | 'Q' => (0.86, 0.77),
        'W' | 'M' => (1., 0.94),
        _ => (0.83, 0.71),
    }
}

fn sans_exclamation(p: &mut PathBuilder, center: f32, size: f32) {
    let point = |x: f32, y: f32| (center + size * x, -size * y);
    for (top, bottom, half, base) in [(0.785, 0.23, 0.09, 0.07), (0.165, 0., 0.083, 0.083)] {
        let (x, y) = point(-half, top);
        p.move_to(x, y);
        for (x, y) in [point(half, top), point(base, bottom), point(-base, bottom)] {
            p.line_to(x, y);
        }
        p.close();
    }
}

#[test]
fn sans_heading_mark_keeps_a_square_dot_below_the_stem() {
    let mut path = PathBuilder::new();
    sans_exclamation(&mut path, 20., 100.);
    let mut image = tiny_skia::Pixmap::new(40, 100).unwrap();
    image.fill_path(
        &path.finish().unwrap(),
        &Paint::default(),
        FillRule::Winding,
        Transform::from_translate(0., 90.),
        None,
    );
    assert_eq!(image.pixel(13, 88).unwrap().alpha(), 255);
    assert_eq!(image.pixel(20, 70).unwrap().alpha(), 0);
    assert_eq!(image.pixel(20, 60).unwrap().alpha(), 255);
    assert!(sans_cap('!').0 < sans_cap('L').0);
}

fn draw_display_caps(
    face: &Face<'_>,
    text: &str,
    size: f32,
    sans: bool,
    pen: &mut f32,
    builder: &mut PathBuilder,
) -> bool {
    let Some(caps) = text
        .chars()
        .map(|ch| {
            let id = face.glyph_index(ch)?;
            let b = face.glyph_bounding_box(id)?;
            (b.x_max > b.x_min && b.y_max > b.y_min).then_some((ch, id, b))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    for (ch, id, b) in caps {
        let (advance, width) = if sans { sans_cap(ch) } else { serif_cap(ch) };
        if sans && ch == '!' {
            sans_exclamation(builder, *pen + advance * size * 0.5, size);
            *pen += advance * size;
            continue;
        }
        let height = match ch {
            _ if sans => 0.785,
            '：' => 0.60,
            'O' | 'G' | 'S' | '０' => 0.77,
            _ => 0.75,
        };
        let sx = width * size / (f32::from(b.x_max) - f32::from(b.x_min));
        let sy = height * size / (f32::from(b.y_max) - f32::from(b.y_min));
        face.outline_glyph(
            id,
            &mut Outline {
                builder,
                // Open right sides leave more space after the stem.
                x: *pen
                    + (advance * 0.5
                        - if !sans && matches!(ch, 'E' | 'F' | 'P') {
                            0.016
                        } else {
                            0.
                        })
                        * size
                    - (f32::from(b.x_max) + f32::from(b.x_min)) * sx * 0.5,
                y: (f32::from(b.y_max) + f32::from(b.y_min)) * sy * 0.5
                    - size * if sans { height * 0.5 } else { 0.375 },
                horizontal_scale: sx / sy,
                scale: sy,
                sideways: false,
                italic: false,
            },
        );
        *pen += advance * size;
    }
    true
}

fn display_caps(layout: &TextGlyphLayout<'_>) -> bool {
    if layout.vertical
        || layout.postscript != Some("MatissePro-DB")
        || !layout.font_runs.is_empty()
        || !layout.size_runs.is_empty()
        || !layout.tracking_runs.is_empty()
        || !layout.width_runs.is_empty()
        || (layout.bounds[3] - layout.bounds[1] - layout.font_size).abs() > 1.
        || !serif_caps_text(layout.text)
    {
        return false;
    }
    let width = layout.text.chars().map(|ch| serif_cap(ch).0).sum::<f32>() * layout.font_size;
    (0.95..=1.05).contains(&((layout.bounds[2] - layout.bounds[0]) / width))
}

fn serif_caps_text(text: &str) -> bool {
    let suffix = text.trim_start_matches(|ch: char| ch.is_ascii_uppercase());
    suffix != text && suffix.chars().all(|ch| matches!(ch, '：' | '０'..='９'))
}

#[test]
fn serif_display_spacing_reserves_full_cells_for_numbers() {
    assert!(serif_caps_text("VOLUME：１２"));
    assert!(!serif_caps_text("A３B"));
    assert!(serif_cap('I').0 < serif_cap('O').0);
    for ch in ['：', '１', '９'] {
        let (advance, ink) = serif_cap(ch);
        assert_eq!(advance, 1.);
        assert!(ink < advance);
    }
}

// A one-em-high serif title keeps its cap height when fitted horizontally.
// With full-width punctuation or digits, the saved width also includes
// the final cell's side bearings. Fit the advance instead of the ink.
fn serif_title_fits(text: &str, em: f32, bounds: Rect, ink: Rect, advance: f32) -> bool {
    serif_caps_text(text)
        && (bounds.height() - em).abs() <= 1.
        && (0.9..=1.1).contains(&(bounds.width() / advance))
        && ink.height() <= bounds.height()
}

#[test]
fn substitute_serif_caps_require_a_matching_single_em_frame() {
    let bounds = Rect::from_xywh(10., 20., 380., 100.).unwrap();
    let ink = Rect::from_xywh(5., -75., 384., 80.).unwrap();
    let fits = |s, advance| serif_title_fits(s, 100., bounds, ink, advance);
    assert!(fits("ABC：３", 400.));
    assert!(fits("WIDE", 400.));
    for s in ["", "：３", "Lower", "漢字", "AB\nC"] {
        assert!(!fits(s, 400.));
    }
    assert!(!fits("ABC", 200.));
    assert!(!fits("ABC", 0.));
    assert!(!serif_title_fits("ABC", 80., bounds, ink, 400.));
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

pub(super) fn missing_family(db: &Database, family: &str) -> bool {
    RequestedFace::resolve(db, family, None, false)
        .primary
        .is_none()
}

pub(super) fn family_covers(
    db: &Database,
    family: &str,
    mut chars: impl Iterator<Item = char>,
) -> bool {
    family_id(db, family)
        .and_then(|id| {
            db.with_face_data(id, |bytes, index| {
                Face::from_slice(bytes, index)
                    .is_some_and(|face| chars.all(|c| face.glyph_index(c).is_some()))
            })
        })
        .unwrap_or(false)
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
                // CSP substitutes the fixed-width Gothic face when the
                // legacy ComicStudio GA font is unavailable on Windows.
                if ps == "ComicStudio-GA" || uses_legacy_gothic_fallback(requested) {
                    return Some([family_id(db, "MS Gothic"); 2]);
                }
                let names = if mystery_face(requested, Some(ps)) || ps == "PopFuryStd-B" {
                    ["UD Digi Kyokasho N"; 2]
                } else if requested.contains("アンチック") || ps.starts_with("IwaAnt") {
                    ["Yu Gothic", "Yu Mincho"]
                } else if requested.eq_ignore_ascii_case("popstarregular") {
                    ["Arial"; 2]
                } else if ps.starts_with("Matisse") || ps == "MinIWA-Bd-V3" {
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
    antique_mincho: Option<ID>,
    imported_antique: bool,
    fitted_kana: bool,
    folded_gap: Option<f32>,
    upright_pitch: Option<f32>,
    db: &'a Database,
    default_face: RequestedFace,
    candidates: Vec<ID>,
    full_kana: bool,
    seal: bool,
    fixed_seal: bool,
    heavy: Option<ID>,
    latin_rule: bool,
    latin_display: bool,
    proportional_rows: bool,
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
            folded_gap: None,
            upright_pitch: None,
            seal: false,
            fixed_seal: false,
            full_kana: false,
            imported_antique: false,
            antique_mincho: None,
            fitted_kana: false,
            heavy: None,
            latin_rule: false,
            latin_display: false,
            proportional_rows: false,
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
    LatinCell,
}

// Converted vertical Mincho uses a wide percent sign in the fixed
// Gothic substitute, with additional room below the symbol.
fn wide_percent(ch: char, family: &str, substitute: bool, heavy: bool) -> bool {
    ch == '%' && substitute && !heavy && family == "ＤＦＧ極太明朝体"
}

#[test]
fn converted_percent_is_specific_to_the_fixed_substitute() {
    let family = "ＤＦＧ極太明朝体";
    assert!(wide_percent('%', family, true, false));
    for ch in ['％', '0', '０'] {
        assert!(!wide_percent(ch, family, true, false));
    }
    assert!(!wide_percent('%', family, false, false));
    assert!(!wide_percent('%', family, true, true));
    assert!(!wide_percent('%', "HG明朝B", true, false));
}

#[derive(Clone, Copy)]
struct Run {
    imported_antique: bool,
    antique_mincho: bool,
    proportional_bearings: bool,
    rodin_substitute: bool,
    heavy_gothic_kana: bool,
    compact: bool,
    terminal_bold: bool,
    round_bold_dots: bool,
    antique_circle: bool,
    wide_percent: bool,
    brush_symbols: bool,
    mystery_symbols: bool,
    mark_face: Option<MarkFace>,
    width_factor: f32,
    seal: bool,
    fixed_seal: bool,
    seal_katakana: bool,
    seal_display_column: bool,
    heavy_mincho: bool,
    display_mincho: bool,
    full_kana: bool,
    cell_pitch: f32,
    substituted_heading: bool,
    latin_display: bool,
    proportional_rows: bool,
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
    ends_in_dots: bool,
    folded: bool,
    largest: f32,
    pitch: f32,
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
// Converted dialogue can put a short horizontal group of ASCII
// punctuation anywhere in a vertical column, including between words.
fn punctuation_cell(text: &str, index: usize) -> bool {
    let is_mark = |c: &u8| matches!(c, b'!' | b'?');
    let (left, right) = text.as_bytes().split_at(index);
    let after = right.iter().take(5).take_while(|c| is_mark(c)).count();
    if after == 0 {
        return false;
    }
    let before = left.iter().rev().take(5).take_while(|c| is_mark(c)).count();
    (2..=4).contains(&(before + after))
}

#[test]
fn punctuation_cell_stops_at_word_boundaries() {
    let row = "前!?！中!!!後";
    let marks: String = row
        .char_indices()
        .filter_map(|(i, ch)| punctuation_cell(row, i).then_some(ch))
        .collect();
    assert_eq!(marks, "!?!!!");
    assert!(!punctuation_cell("!!!!!", 2));
    assert!(!punctuation_cell("!A", 0));
}

#[derive(Clone, Copy)]
enum MarkFace {
    Antique,
    HeavyGothic,
}

impl MarkFace {
    fn cell(self, text: &str, index: usize, size: f32) -> Option<(f32, f32, f32)> {
        match self {
            Self::Antique => antique_pair_cell(text, index, size),
            // Heavy Gothic exclamation marks retain a constant pitch
            // across a pair and a triple even with a narrower substitute.
            Self::HeavyGothic if matches!(text, "!!" | "!!!") && index < text.len() => {
                let offset = index as f32 - (text.len() - 1) as f32 * 0.5;
                Some((offset * 0.4 * size, size * 0.18, size * 0.78))
            }
            _ => None,
        }
    }
}

fn square_exclamations(path: &mut PathBuilder, text: &str, top: f32, em: f32) -> bool {
    if !matches!(text, "!!" | "!!!") {
        return false;
    }
    for i in 0..text.len() {
        let (x, width, height) = MarkFace::HeavyGothic.cell(text, i, em).unwrap();
        let y = top + (em - height) * 0.5 - em * 0.01;
        let r = width * 0.5;
        let tip = y + em * 0.536;
        path.move_to(x - r, y);
        path.line_to(x + r, y);
        path.line_to(x + r * 0.8, tip);
        path.line_to(x - r * 0.8, tip);
        path.close();
        let bottom = y + height;
        path.move_to(x - r, bottom - em * 0.172);
        path.line_to(x + r, bottom - em * 0.172);
        path.line_to(x + r, bottom);
        path.line_to(x - r, bottom);
        path.close();
    }
    true
}

#[test]
fn square_exclamations_keep_the_same_vertical_span_for_pairs_and_triples() {
    let mut path = PathBuilder::new();
    assert!(!square_exclamations(&mut path, "!?", 0., 100.));
    assert!(path.finish().is_none());
    for (text, width) in [("!!", 58.), ("!!!", 98.)] {
        let mut p = PathBuilder::new();
        assert!(square_exclamations(&mut p, text, 20., 100.));
        let b = p.finish().unwrap().bounds();
        assert!((b.width() - width).abs() < 0.001);
        assert_eq!((b.top(), b.bottom()), (30., 108.));
    }
}

#[test]
fn heavy_gothic_marks_keep_their_pitch_in_one_cell() {
    let cell = |s, i| MarkFace::HeavyGothic.cell(s, i, 100.);
    assert_eq!(cell("!!", 0), Some((-20., 18., 78.)));
    assert_eq!(cell("!!", 1), Some((20., 18., 78.)));
    assert_eq!(cell("!!!", 1), Some((0., 18., 78.)));
    assert_eq!(cell("!!!", 2), Some((40., 18., 78.)));
    assert!(cell("!?", 1).is_none());
    assert!(cell("!!!!", 1).is_none());
}

// The two upright punctuation marks in an Antique dialogue cell have
// nearly equal center spacing even when their fallback advances differ.
fn antique_pair_cell(text: &str, index: usize, size: f32) -> Option<(f32, f32, f32)> {
    if text.len() != 2 || !text.bytes().all(|c| matches!(c, b'!' | b'?')) {
        return None;
    }
    let width = if *text.as_bytes().get(index)? == b'!' {
        0.125
    } else {
        0.35
    };
    Some((
        if index == 0 { -0.2 * size } else { 0.2 * size },
        width * size,
        0.72 * size,
    ))
}

#[test]
fn antique_pairs_preserve_pitch_across_wide_and_narrow_marks() {
    let a = antique_pair_cell("!?", 0, 100.).unwrap();
    let b = antique_pair_cell("!?", 1, 100.).unwrap();
    assert_eq!(a.0, -b.0);
    assert!(a.1 < b.1);
    assert_eq!(a.2, b.2);
    assert_eq!(antique_pair_cell("!!", 1, 100.).unwrap().0, b.0);
    for t in ["!", "!!!", "1?", "？"] {
        assert!(antique_pair_cell(t, 0, 100.).is_none());
    }
}

// An isolated capital before Japanese text in converted dialogue uses
// a horizontal Latin cell, including its trailing line gap. A pair,
// a title or a Latin word has its own layout.
fn embedded_capital(row: &str, index: usize) -> bool {
    row.as_bytes()
        .get(index)
        .is_some_and(u8::is_ascii_uppercase)
        && (index == 0 || !row.as_bytes()[index - 1].is_ascii())
        && row.as_bytes().get(index + 1).is_some_and(|b| !b.is_ascii())
}

#[test]
fn isolated_capital_can_start_a_japanese_column() {
    assert!(embedded_capital("B組", 0));
    for text in ["B", "BC組", "B 組", "b組", "1組"] {
        assert!(!embedded_capital(text, 0));
    }
}

#[test]
fn embedded_capital_requires_non_ascii_neighbors_on_both_sides() {
    assert!(embedded_capital("星B組", 3));
    for text in ["星BC組", "星b組", "星1組", "星B", "星 B組"] {
        assert!(!embedded_capital(text, 3));
    }
}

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

// A pair of capitals in a converted HG column shares one Latin
// cell. The same unit must be counted when fitting terminal marks.
fn folded_capital_pair(family: &str, text: &str, index: usize) -> bool {
    if !matches!(family, "HG重ね角ｺﾞｼｯｸH" | "HG明朝B") || !mark_pair(text, index) {
        return false;
    }
    let bytes = text.as_bytes();
    let upper = |i| bytes.get(i).is_some_and(u8::is_ascii_uppercase);
    upper(index) && (upper(index + 1) || (index > 0 && upper(index - 1)))
}

// A two-digit group occupies one cell plus its trailing gap. Count
// both digits at half that pitch when fitting the final punctuation.
fn gothic_digit_pair(family: &str, text: &str, index: usize) -> bool {
    if family != "HGS重ね角ｺﾞｼｯｸH" || !mark_pair(text, index) {
        return false;
    }
    let digit = |i| text.as_bytes().get(i).is_some_and(u8::is_ascii_digit);
    digit(index) && (digit(index + 1) || (index > 0 && digit(index - 1)))
}

#[test]
fn terminal_punctuation_fit_counts_both_digits_in_a_folded_pair() {
    let folded = |s, i| gothic_digit_pair("HGS重ね角ｺﾞｼｯｸH", s, i);
    assert!(folded("第12号", 3) && folded("第12号", 4));
    for text in ["1", "123", "2!", "1B", "１２"] {
        assert!(!folded(text, 0));
    }
    assert!(!gothic_digit_pair("ComicStudio-GA", "12", 0));
}

#[test]
fn folded_capitals_exclude_words_and_mixed_pairs() {
    let pair = |s, i| folded_capital_pair("HG重ね角ｺﾞｼｯｸH", s, i);
    assert!(pair("字AB字", 3) && pair("字AB字", 4));
    assert!(!pair("ABC", 1));
    assert!(!pair("A1", 0));
    assert!(!pair("!!", 1));
    assert!(!folded_capital_pair("ComicStudio-GA", "AB", 0));
}

// With a missing display face the fallback advances cannot tell us
// whether terminal marks were set horizontally. Require the saved
// height to rule out stacked marks and agree with one punctuation cell.
// Allow up to one em of proportional kana trimming in the longest line.
fn terminal_group_fits(text: &str, size: f32, height: f32) -> bool {
    let mut stacked = 0;
    let mut grouped = 0;
    let mut has_long_group = false;
    for (_, row) in lines(text) {
        let prefix = row.trim_end_matches(['!', '?']);
        let count = row.chars().count();
        let marks = row.len() - prefix.len();
        // Pair-only paragraphs already use vertical_cells. A longer
        // group can establish the same layout for shorter columns.
        has_long_group |= (3..=4).contains(&marks) && !prefix.is_empty();
        stacked = stacked.max(count);
        grouped = grouped.max(if (2..=4).contains(&marks) && !prefix.is_empty() {
            count - marks + 1
        } else {
            count
        });
    }
    let excess = grouped as f32 * size - height;
    has_long_group && grouped < stacked && (-2.0..size).contains(&excess)
}

#[test]
fn terminal_marks_use_the_longest_saved_column() {
    assert!(terminal_group_fits("春夏秋冬\r\n山川!!!", 100., 401.));
    assert!(terminal_group_fits("花ぁ!!!!", 100., 272.));
    assert!(terminal_group_fits("木々!!\r\n川沿い!!!", 100., 400.));
    assert!(!terminal_group_fits("木々!!\r\n川沿い!!!", 100., 600.));
    assert!(!terminal_group_fits("木々!!", 100., 300.));
    assert!(!terminal_group_fits("花ぁ!!!!", 100., 600.));
    assert!(!terminal_group_fits("!!!!", 100., 100.));
    assert!(!terminal_group_fits("空!!!雲", 100., 300.));
    assert!(!terminal_group_fits("空!!!\r\n春夏秋冬", 100., 400.));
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

// Legacy all-Latin vertical titles use separate, upright cells even
// for consecutive digits. A space consumes only a quarter cell.
fn latin_title_pitch(text: &str, size: f32, height: f32) -> Option<f32> {
    if !text.bytes().any(|b| b.is_ascii_alphabetic())
        || !text.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    {
        return None;
    }
    let units: f32 = text
        .bytes()
        .map(|b| if b == b' ' { 0.25 } else { 1. })
        .sum();
    let pitch = height / units;
    ((1.08..=1.15).contains(&(pitch / size))).then_some(pitch)
}

#[test]
fn separate_vertical_latin_cells_require_a_matching_saved_height() {
    assert_eq!(latin_title_pitch("AB.12", 100., 560.), Some(112.));
    assert_eq!(latin_title_pitch("A BC", 100., 364.), Some(112.));
    assert_eq!(latin_title_pitch("AB.12", 100., 448.), None);
    assert_eq!(latin_title_pitch("!?", 100., 224.), None);
    assert_eq!(latin_title_pitch("A\nB", 100., 336.), None);
}

// ComicStudio Antique also falls back to the Gothic outline when its
// original face is unavailable. Installed faces and Mincho kana bypass
// this adjustment through the selected glyph face below.
// A converted column may start with Latin lettering in the HGP
// face. In that case the object default follows the lettering, while
// the embedded HGS kana retain their own proportional ink centers.
fn mixed_kana_bearings(default: &str, runs: &[(usize, usize, &str)]) -> bool {
    // Family ranges matching the object default are omitted by the
    // reader. Only the override needs to appear in this sparse list.
    default == "HGP創英角ｺﾞｼｯｸUB" && runs.iter().any(|&(_, _, face)| face == "HGS重ね角ｺﾞｼｯｸH")
}

#[test]
fn mixed_gothic_kana_use_the_explicit_face() {
    let default = "HGP創英角ｺﾞｼｯｸUB";
    let runs = [(3, 6, "HGS重ね角ｺﾞｼｯｸH")];
    assert!(mixed_kana_bearings(default, &runs));
    assert!(!mixed_kana_bearings("HG明朝B", &runs));
    assert!(!mixed_kana_bearings(default, &[(3, 6, "HG重ね角ｺﾞｼｯｸH")]));
    assert!(!mixed_kana_bearings(default, &[]));
}

fn uses_proportional_kana(family: &str) -> bool {
    matches!(
        family,
        "HGP重ね角ｺﾞｼｯｸH"
            | "HGS重ね角ｺﾞｼｯｸH"
            | "ComicStudio-GA"
            | "ComicStudio-PGA"
            | "ＤＦＧ極太明朝体"
    )
}

// When an imported Mincho override is recomposed using the auxiliary
// Antique setting, Gothic kana use proportional side bearings as well.
fn antique_kana_bearings(family: &str, auxiliary: Option<&str>) -> bool {
    matches!(family, "ＤＦＧ極太明朝体" | "HG明朝B" | "CRＣ＆Ｇ半古印")
        && auxiliary == Some("I-OTFアンチックStd B")
}

// The upright Antique eighth note has a short flag and a nearly
// round head. Retain the full advance of the surrounding kana.
fn antique_eighth_note(path: &mut PathBuilder, pen: f32, em: f32, width: f32) {
    let x = |u: f32| u * width * em;
    let y = |v: f32| pen + v * em;
    path.move_to(x(-0.02), y(0.23));
    path.line_to(x(0.055), y(0.23));
    path.cubic_to(x(0.19), y(0.23), x(0.225), y(0.30), x(0.225), y(0.41));
    path.line_to(x(0.225), y(0.47));
    path.line_to(x(0.18), y(0.47));
    path.quad_to(x(0.18), y(0.34), x(0.03), y(0.34));
    path.line_to(x(0.03), y(0.79));
    path.cubic_to(x(0.03), y(0.95), x(-0.235), y(0.95), x(-0.235), y(0.81));
    path.cubic_to(x(-0.235), y(0.70), x(-0.12), y(0.66), x(-0.02), y(0.70));
    path.close();
}

#[test]
fn antique_note_scales_across_the_column_without_changing_its_height() {
    let bounds = |width| {
        let mut path = PathBuilder::new();
        antique_eighth_note(&mut path, 50., 100., width);
        path.finish().unwrap().compute_tight_bounds().unwrap()
    };
    let full = bounds(1.);
    let narrow = bounds(0.5);
    assert_eq!(full.top(), 73.);
    assert!(full.bottom() < 150.);
    assert_eq!(narrow.height(), full.height());
    assert_eq!(narrow.width(), full.width() * 0.5);
}

#[test]
fn antique_uses_gothic_kana_bearings_only_for_known_substitutions() {
    assert!(uses_proportional_kana("ＤＦＧ極太明朝体"));
    assert!(uses_proportional_kana("ComicStudio-GA"));
    assert!(uses_proportional_kana("ComicStudio-PGA"));
    // HGS keeps the fixed-width outline but shares HGP's kana bearings.
    assert!(uses_proportional_kana("HGS重ね角ｺﾞｼｯｸH"));
    assert!(!uses_proportional_kana("ComicStudio-GT"));
    assert!(!uses_proportional_kana("HG明朝B"));
    let antique = Some("I-OTFアンチックStd B");
    assert!(antique_kana_bearings("ＤＦＧ極太明朝体", antique));
    assert!(!antique_kana_bearings("ＤＦＧ極太明朝体", None));
    for family in ["HG明朝B", "CRＣ＆Ｇ半古印"] {
        assert!(antique_kana_bearings(family, antique));
        assert!(!antique_kana_bearings(family, None));
    }
}

// A proportional Gothic substitute uses the horizontal bearings of
// the proportional face, but the upright outlines and vertical advances
// of its fixed-width companion. Small kana retain their corner offsets.
fn proportional_kana(ch: char) -> bool {
    ('ぁ'..='ヾ').contains(&ch) && ch != 'ー' && converted_spacing(ch, 100.).1 == 0.
}

// Use opposite winding for the counter. The caller adds the heavy
// face's common stroke to both contours after positioning the column.
fn gothic_oval(path: &mut PathBuilder, center: (f32, f32), rx: f32, ry: f32) {
    let (x, y) = center;
    let k = 0.552_284_8;
    let (a, b) = (rx * k, ry * k);
    path.move_to(x + rx, y);
    path.cubic_to(x + rx, y + b, x + a, y + ry, x, y + ry);
    path.cubic_to(x - a, y + ry, x - rx, y + b, x - rx, y);
    path.cubic_to(x - rx, y - b, x - a, y - ry, x, y - ry);
    path.cubic_to(x + a, y - ry, x + rx, y - b, x + rx, y);
    path.close();
}

// Square terminals and upright stems in the converted heavy Gothic
// face differ from the angled strokes of the general fallback. Keep
// these simplified outlines relative to the top center of a full cell.
fn heavy_gothic_outline(
    path: &mut PathBuilder,
    ch: char,
    (center, top): (f32, f32),
    size: f32,
    width: f32,
) -> bool {
    let x = |u: f32| center + (u - 50.) * size * width / 100.;
    let y = |v: f32| top + v * size / 100.;
    match ch {
        '０' => {
            let center = (x(50.), y(49.5));
            gothic_oval(path, center, size * width * 0.313, size * 0.388);
            gothic_oval(path, center, -size * width * 0.195, size * 0.304);
        }
        '１' => {
            path.move_to(x(27.), y(26.));
            path.quad_to(x(45.), y(24.), x(48.), y(13.));
            path.line_to(x(58.), y(13.));
            path.line_to(x(58.), y(87.));
            path.line_to(x(47.), y(87.));
            path.line_to(x(47.), y(34.));
            path.line_to(x(27.), y(34.));
            path.close();
        }
        '％' => {
            for center in [(x(27.), y(31.)), (x(72.), y(69.))] {
                gothic_oval(path, center, size * width * 0.127, size * 0.195);
                gothic_oval(path, center, -size * width * 0.073, size * 0.14);
            }
            path.move_to(x(13.), y(84.));
            path.line_to(x(82.), y(13.));
            path.line_to(x(86.), y(17.));
            path.line_to(x(17.), y(88.));
            path.close();
        }
        'て' | 'で' => {
            path.move_to(x(7.), y(7.));
            path.line_to(x(93.), y(7.));
            path.line_to(x(93.), y(23.));
            path.cubic_to(x(64.), y(23.), x(41.), y(35.), x(41.), y(55.));
            path.cubic_to(x(41.), y(73.), x(62.), y(77.), x(85.), y(73.));
            path.line_to(x(85.), y(90.));
            path.cubic_to(x(51.), y(96.), x(25.), y(85.), x(25.), y(59.));
            path.quad_to(x(25.), y(39.), x(45.), y(23.));
            path.line_to(x(7.), y(23.));
            path.close();
            if ch == 'で' {
                for (u, v) in [(68., 33.), (82., 30.)] {
                    path.move_to(x(u), y(v));
                    path.line_to(x(u + 7.), y(v - 2.));
                    path.line_to(x(u + 11.), y(v + 10.));
                    path.line_to(x(u + 4.), y(v + 12.));
                    path.close();
                }
            }
        }
        'し' => {
            path.move_to(x(15.), y(6.));
            path.line_to(x(31.), y(6.));
            path.line_to(x(31.), y(66.));
            path.cubic_to(x(31.), y(85.), x(60.), y(84.), x(76.), y(48.));
            path.line_to(x(88.), y(61.));
            path.cubic_to(x(64.), y(107.), x(15.), y(102.), x(15.), y(68.));
            path.close();
        }
        'そ' => {
            path.move_to(x(20.), y(6.));
            path.line_to(x(76.), y(6.));
            path.line_to(x(80.), y(22.));
            path.line_to(x(47.), y(39.));
            path.line_to(x(91.), y(39.));
            path.line_to(x(91.), y(54.));
            path.line_to(x(65.), y(54.));
            path.cubic_to(x(36.), y(54.), x(35.), y(83.), x(82.), y(76.));
            path.line_to(x(81.), y(93.));
            path.cubic_to(x(35.), y(97.), x(19.), y(78.), x(35.), y(54.));
            path.line_to(x(8.), y(54.));
            path.line_to(x(8.), y(42.));
            path.line_to(x(53.), y(22.));
            path.line_to(x(20.), y(22.));
            path.close();
        }
        'の' => {
            // Keep the return just clear of the outer bowl, even
            // after the common stroke has been applied.
            path.move_to(x(44.), y(30.));
            path.line_to(x(60.), y(29.));
            path.cubic_to(x(57.), y(65.), x(45.), y(95.), x(29.), y(95.));
            path.cubic_to(x(14.), y(95.), x(4.), y(78.), x(4.), y(57.));
            path.cubic_to(x(4.), y(28.), x(25.), y(6.), x(53.), y(6.));
            path.cubic_to(x(80.), y(6.), x(97.), y(23.), x(97.), y(50.));
            path.cubic_to(x(97.), y(73.), x(80.), y(92.), x(58.), y(95.));
            path.line_to(x(51.), y(79.));
            path.cubic_to(x(70.), y(77.), x(81.), y(66.), x(81.), y(49.));
            path.cubic_to(x(81.), y(31.), x(69.), y(21.), x(54.), y(21.));
            path.cubic_to(x(35.), y(21.), x(20.), y(37.), x(20.), y(58.));
            path.quad_to(x(20.), y(70.), x(29.), y(77.));
            path.quad_to(x(39.), y(74.), x(44.), y(30.));
            path.close();
        }
        'た' => {
            path.move_to(x(30.), y(5.));
            path.line_to(x(45.), y(7.));
            path.line_to(x(44.), y(22.));
            path.line_to(x(59.), y(22.));
            path.line_to(x(59.), y(26.));
            path.line_to(x(46.), y(28.));
            path.line_to(x(46.), y(38.));
            path.line_to(x(41.), y(38.));
            path.quad_to(x(35.), y(71.), x(24.), y(95.));
            path.line_to(x(9.), y(89.));
            path.quad_to(x(21.), y(61.), x(25.), y(38.));
            path.line_to(x(9.), y(38.));
            path.line_to(x(9.), y(22.));
            path.line_to(x(29.), y(22.));
            path.close();
            path.move_to(x(52.), y(33.));
            path.quad_to(x(72.), y(29.), x(92.), y(32.));
            path.line_to(x(92.), y(48.));
            path.quad_to(x(72.), y(45.), x(52.), y(49.));
            path.close();
            path.move_to(x(44.), y(62.));
            path.line_to(x(59.), y(66.));
            path.cubic_to(x(52.), y(82.), x(71.), y(80.), x(90.), y(77.));
            path.line_to(x(91.), y(93.));
            path.cubic_to(x(55.), y(101.), x(33.), y(91.), x(44.), y(62.));
            path.close();
        }
        'と' | 'ど' => {
            path.move_to(x(38.), y(3.));
            path.line_to(x(58.), y(3.));
            path.line_to(x(58.), y(28.));
            path.quad_to(x(72.), y(25.), x(88.), y(25.));
            path.line_to(x(88.), y(46.));
            path.cubic_to(x(51.), y(46.), x(30.), y(53.), x(30.), y(66.));
            path.cubic_to(x(30.), y(78.), x(57.), y(79.), x(92.), y(73.));
            path.line_to(x(92.), y(93.));
            path.cubic_to(x(40.), y(101.), x(8.), y(95.), x(8.), y(67.));
            path.quad_to(x(8.), y(44.), x(38.), y(33.));
            path.close();
            if ch == 'ど' {
                for (u, v) in [(65., 9.), (79., 6.)] {
                    path.move_to(x(u), y(v));
                    path.line_to(x(u + 8.), y(v - 2.));
                    path.line_to(x(u + 11.), y(v + 10.));
                    path.line_to(x(u + 3.), y(v + 12.));
                    path.close();
                }
            }
        }
        'こ' => {
            path.move_to(x(12.), y(5.));
            path.line_to(x(76.), y(5.));
            path.line_to(x(85.), y(24.));
            path.line_to(x(56.), y(43.));
            path.line_to(x(38.), y(32.));
            path.line_to(x(50.), y(24.));
            path.line_to(x(12.), y(24.));
            path.close();
            path.move_to(x(20.), y(47.));
            path.line_to(x(38.), y(59.));
            path.cubic_to(x(12.), y(81.), x(68.), y(75.), x(88.), y(66.));
            path.line_to(x(93.), y(86.));
            path.cubic_to(x(35.), y(106.), x(-18.), y(85.), x(20.), y(47.));
            path.close();
        }
        '着' => {
            // Leave room for the extra stroke on both sides of each
            // horizontal bar, especially the three counters in 目.
            let mut bar = |left, upper, right, lower| {
                path.move_to(x(left), y(upper));
                path.line_to(x(right), y(upper));
                path.line_to(x(right), y(lower));
                path.line_to(x(left), y(lower));
                path.close();
            };
            bar(9., 12.5, 92., 20.);
            bar(13., 26., 87., 33.5);
            bar(6., 39., 94., 46.5);
            bar(43., 19., 57., 41.);
            bar(36., 53., 48., 95.);
            bar(73., 53., 87., 95.);
            for upper in [53., 64., 75.] {
                bar(44., upper, 78., upper + 4.5);
            }
            bar(44., 86., 78., 94.);
            for sign in [-1.0_f32, 1.] {
                let dot = |u: f32| x(50. + sign * u);
                path.move_to(dot(10.), y(5.));
                path.line_to(dot(24.), y(7.));
                path.line_to(dot(20.), y(15.));
                path.line_to(dot(8.), y(15.));
                path.close();
            }
            path.move_to(x(18.), y(45.));
            path.line_to(x(32.), y(45.));
            path.quad_to(x(30.), y(73.), x(17.), y(93.));
            path.line_to(x(4.), y(84.));
            path.quad_to(x(16.), y(66.), x(18.), y(45.));
            path.close();
        }
        'い' => {
            path.move_to(x(9.), y(9.));
            path.line_to(x(25.), y(11.));
            path.cubic_to(x(19.), y(70.), x(23.), y(82.), x(43.), y(61.));
            path.line_to(x(50.), y(76.));
            path.cubic_to(x(38.), y(91.), x(18.), y(99.), x(9.), y(80.));
            path.quad_to(x(2.), y(67.), x(9.), y(9.));
            path.close();
            path.move_to(x(63.), y(20.));
            path.line_to(x(79.), y(14.));
            path.quad_to(x(95.), y(39.), x(95.), y(72.));
            path.line_to(x(78.), y(75.));
            path.quad_to(x(78.), y(47.), x(63.), y(20.));
            path.close();
        }
        'に' => {
            path.move_to(x(13.), y(6.));
            path.line_to(x(29.), y(9.));
            path.quad_to(x(21.), y(49.), x(29.), y(90.));
            path.line_to(x(13.), y(93.));
            path.quad_to(x(4.), y(52.), x(13.), y(6.));
            path.close();
            path.move_to(x(39.), y(14.));
            path.quad_to(x(63.), y(17.), x(86.), y(15.));
            path.line_to(x(86.), y(31.));
            path.quad_to(x(59.), y(33.), x(38.), y(30.));
            path.close();
            path.move_to(x(38.), y(52.));
            path.line_to(x(54.), y(56.));
            path.cubic_to(x(44.), y(76.), x(69.), y(72.), x(90.), y(69.));
            path.line_to(x(90.), y(86.));
            path.cubic_to(x(50.), y(92.), x(26.), y(86.), x(38.), y(52.));
            path.close();
        }
        _ => return false,
    }
    true
}

#[test]
fn vertical_gothic_numbers_keep_open_counters_and_full_width_forms() {
    for (ch, holes, ink) in [
        ('０', &[(100, 100)][..], (160, 100)),
        ('％', &[(54, 62), (144, 138)][..], (100, 100)),
        ('１', &[][..], (105, 120)),
    ] {
        let mut path = PathBuilder::new();
        assert!(heavy_gothic_outline(&mut path, ch, (0., 0.), 200., 1.));
        let path = path.finish().unwrap();
        let mut image = tiny_skia::Pixmap::new(200, 200).unwrap();
        let transform = Transform::from_translate(100., 0.);
        let paint = Paint::default();
        let stroke = tiny_skia::Stroke {
            width: 200. * 0.039,
            ..Default::default()
        };
        image.stroke_path(&path, &paint, &stroke, transform, None);
        image.fill_path(&path, &paint, FillRule::Winding, transform, None);
        assert_eq!(image.pixel(ink.0, ink.1).unwrap().alpha(), 255);
        for &(x, y) in holes {
            assert_eq!(image.pixel(x, y).unwrap().alpha(), 0);
        }
    }
    let mut path = PathBuilder::new();
    for ch in ['0', '1', '%'] {
        assert!(!heavy_gothic_outline(&mut path, ch, (0., 0.), 100., 1.));
    }
}

#[test]
fn voiced_gothic_to_separates_both_marks_from_the_stem() {
    let mut path = PathBuilder::new();
    assert!(heavy_gothic_outline(&mut path, 'ど', (100., 0.), 200., 1.));
    let path = path.finish().unwrap();
    let mut image = tiny_skia::Pixmap::new(200, 200).unwrap();
    let paint = Paint::default();
    let stroke = tiny_skia::Stroke {
        width: 200. * 0.039,
        ..Default::default()
    };
    image.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    image.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    for (x, y) in [(140, 27), (168, 24), (140, 60)] {
        assert_eq!(image.pixel(x, y).unwrap().alpha(), 255);
    }
    // Count connected ink regions instead of sampling the antialiased
    // edge at a single subpixel boundary.
    let mut ink: Vec<bool> = image.pixels().iter().map(|p| p.alpha() >= 128).collect();
    let mut regions = 0;
    for index in 0..ink.len() {
        if !ink[index] {
            continue;
        }
        regions += 1;
        let mut stack = vec![index];
        ink[index] = false;
        while let Some(i) = stack.pop() {
            let (x, y) = (i % 200, i / 200);
            for row in y.saturating_sub(1)..=(y + 1).min(199) {
                for col in x.saturating_sub(1)..=(x + 1).min(199) {
                    let j = row * 200 + col;
                    if std::mem::take(&mut ink[j]) {
                        stack.push(j);
                    }
                }
            }
        }
    }
    assert_eq!(regions, 3);
}

#[test]
fn heavy_gothic_counters_remain_open_after_emboldening() {
    let mut path = PathBuilder::new();
    assert!(heavy_gothic_outline(&mut path, '着', (0., 0.), 200., 1.));
    let path = path.finish().unwrap();
    let mut image = tiny_skia::Pixmap::new(200, 200).unwrap();
    let transform = Transform::from_translate(100., 0.);
    let paint = Paint::default();
    let stroke = tiny_skia::Stroke {
        width: 200. * 0.039,
        ..Default::default()
    };
    image.stroke_path(&path, &paint, &stroke, transform, None);
    image.fill_path(&path, &paint, FillRule::Winding, transform, None);
    for y in [110, 132, 154] {
        assert_eq!(image.pixel(120, y).unwrap().alpha(), 255);
        assert_eq!(image.pixel(120, y + 11).unwrap().alpha(), 0);
    }
    assert_eq!(image.pixel(120, 188).unwrap().alpha(), 255);
}

#[test]
fn square_gothic_strokes_scale_with_the_cell_and_keep_their_bearings() {
    for ch in ['と', 'ど', 'の', 'た', 'こ', 'い', 'に', '着'] {
        for width in [0.75, 1., 1.5] {
            let mut path = PathBuilder::new();
            assert!(heavy_gothic_outline(&mut path, ch, (0., 30.), 100., width));
            let b = path.finish().unwrap().compute_tight_bounds().unwrap();
            assert!((30. ..41.).contains(&b.top()));
            assert!((118. ..130.).contains(&b.bottom()));
            assert!((-50. ..-35.).contains(&(b.left() / width)));
            assert!((35. ..50.).contains(&(b.right() / width)));
        }
    }
    let mut path = PathBuilder::new();
    assert!(!heavy_gothic_outline(&mut path, 'ぃ', (0., 30.), 100., 1.));
    assert!(path.finish().is_none());
}

#[test]
fn heavy_gothic_row_places_kana_above_the_baseline_in_their_own_cell() {
    for ch in ['そ', 'し', 'て', 'で'] {
        let mut path = PathBuilder::new();
        assert!(heavy_gothic_outline(&mut path, ch, (250., -88.), 100., 1.));
        let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
        assert!(bounds.left() > 200. && bounds.right() < 300.);
        assert!(bounds.top() < -75. && bounds.bottom() > 0. && bounds.bottom() < 12.);
    }
}

// The small forms in vertical extra-bold Rodin retain full advances.
// Their ink sits slightly right of center, with a lower katakana bowl.
fn rodin_small_cell(ch: char, pen: f32, em: f32) -> Option<(f32, f32, f32, f32)> {
    let (middle, span, height) = match ch {
        'ぁ' => (0.50, 0.724, 0.76),
        'ッ' => (0.536, 0.70, 0.696),
        _ => return None,
    };
    Some((em * 0.066, pen + em * middle, em * span, em * height))
}

#[test]
fn small_rodin_forms_preserve_their_own_vertical_bearings() {
    for ch in ['ぁ', 'ッ'] {
        let (x, y, w, h) = rodin_small_cell(ch, 30., 100.).unwrap();
        assert!(x > 0. && x + w * 0.5 < 50.);
        assert!(y - h * 0.5 > 30. && y + h * 0.5 < 130.);
        let (_, next, _, _) = rodin_small_cell(ch, 130., 100.).unwrap();
        assert!((next - y - 100.).abs() < 0.001);
    }
    assert_eq!(rodin_small_cell('あ', 0., 100.), None);
    assert_eq!(rodin_small_cell('ツ', 0., 100.), None);
}

// In vertical heavy Gothic the regular kana fill nearly the entire
// square. Fit the substitute's ink independently of the pen advance.
fn heavy_kana_cell(ch: char, pen: f32, size: f32) -> Option<(f32, f32, f32, f32)> {
    (proportional_kana(ch) && matches!(ch, 'あ'..='ろ' | 'わ'..='ゔ' | 'ア'..='ロ' | 'ワ'..='ヴ'))
        .then_some((0., pen + size * 0.5, size * 0.88, size * 0.90))
}

// Fullwidth Latin in the vertical extra-bold Mincho substitute shares
// a baseline near the bottom of the cell. Centering each glyph separately
// would raise lowercase bowls relative to the capitals.
fn mincho_latin_cell(ch: char, pen: f32, size: f32) -> Option<(f32, f32, f32, f32)> {
    let (span, height, bottom) = match ch {
        'ａ' => (0.55, 0.53, 0.88),
        'ｅ' => (0.51, 0.53, 0.88),
        'ｍ' => (0.92, 0.54, 0.86),
        'ｉ' => (0.32, 0.74, 0.86),
        'Ｓ' => (0.58, 0.75, 0.88),
        'Ｇ' => (0.75, 0.77, 0.88),
        'Ｄ' => (0.76, 0.73, 0.86),
        'Ｉ' => (0.34, 0.73, 0.86),
        'Ｎ' => (0.77, 0.74, 0.87),
        'Ａ' => (0.84, 0.73, 0.86),
        'Ｐ' => (0.65, 0.72, 0.86),
        'Ｚ' => (0.62, 0.72, 0.86),
        _ => return None,
    };
    Some((
        0.,
        pen + size * (bottom - height * 0.5),
        size * span,
        size * height,
    ))
}

#[test]
fn vertical_mincho_latin_keeps_bowls_below_the_cap_line() {
    let cell = |ch| mincho_latin_cell(ch, 20., 100.).unwrap();
    let (_, middle, _, height) = cell('Ｓ');
    for ch in ['ｅ', 'ａ'] {
        let (_, y, _, h) = cell(ch);
        assert!(y > middle && h < height);
        assert!((y + h / 2. - middle - height / 2.).abs() < 0.001);
    }
    assert!(cell('ｍ').2 > cell('ｉ').2);
    assert!(cell('Ｉ').2 < cell('Ｎ').2);
    for ch in ['あ', 'a', '０'] {
        assert_eq!(mincho_latin_cell(ch, 0., 100.), None);
    }
}

// The small forms in the extra-bold Mincho substitute have different
// vertical bearings. Center the ink on the shortened advance so that
// consecutive small kana do not touch the preceding full-size glyph.
fn mincho_small_cell(ch: char, pen: f32, size: f32, trim: f32) -> Option<(f32, f32, f32, f32)> {
    let (width, height) = match ch {
        'っ' => (0.71, 0.56),
        'ぁ' => (0.68, 0.75),
        _ => return None,
    };
    let advance = size - trim;
    Some((size * 0.1, pen + advance * 0.5, size * width, size * height))
}

#[test]
fn small_mincho_ink_stays_within_the_shortened_advance() {
    for ch in ['っ', 'ぁ'] {
        let (_, trim) = vertical_cell_spacing("", ch, 150., true, "ＤＦＧ極太明朝体", true);
        let (x, y, w, h) = mincho_small_cell(ch, 150., 150., trim).unwrap();
        assert_eq!(y, 150. + (150. - trim) * 0.5);
        assert!(y - h * 0.5 > 150. && y + h * 0.5 < 300. - trim);
        assert!(x > 0. && x + w * 0.5 < 75.);
    }
    assert!(mincho_small_cell('つ', 0., 100., 0.).is_none());
}

// The centered dot in a converted heavy Gothic run occupies half
// a cell. Trim both bearings equally to keep its center on the advance.
fn heavy_dot_spacing(size: f32) -> (f32, f32) {
    let trim = (size * 0.5).round();
    (trim * 0.5, trim)
}

#[test]
fn heavy_dot_centers_ink_between_adjacent_full_cells() {
    let (inset, trim) = heavy_dot_spacing(150.);
    assert_eq!(150. - trim, 75.);
    assert_eq!(75. - inset, 37.5);
    assert_eq!(heavy_dot_spacing(100.), (25., 50.));
}

#[test]
fn heavy_kana_ink_tracks_each_cell_without_expanding_small_forms() {
    assert_eq!(heavy_kana_cell('か', 0., 100.), Some((0., 50., 88., 90.)));
    assert_eq!(
        heavy_kana_cell('ゾ', 100., 100.),
        Some((0., 150., 88., 90.))
    );
    for ch in ['ァ', 'っ', 'ゃ', '・', 'ー', '。', '字'] {
        assert_eq!(heavy_kana_cell(ch, 0., 100.), None);
    }
}

fn kana_center(min: i16, max: i16, advance: u16, em: i32) -> f32 {
    (f32::from(min) + f32::from(max) - f32::from(advance)) * 0.5 / em as f32
}

fn kana_centers(db: &Database, text: &str) -> Option<HashMap<char, f32>> {
    let id = family_id(db, "MS PGothic")?;
    db.with_face_data(id, |data, index| {
        let face = Face::from_slice(data, index)?;
        let mut centers = HashMap::new();
        for ch in text.chars().filter(|&ch| proportional_kana(ch)) {
            if let std::collections::hash_map::Entry::Vacant(entry) = centers.entry(ch)
                && let Some(glyph) = face.glyph_index(ch)
                && let Some(bounds) = face.glyph_bounding_box(glyph)
                && let Some(width) = face.glyph_hor_advance(glyph)
            {
                entry.insert(kana_center(
                    bounds.x_min,
                    bounds.x_max,
                    width,
                    face.units_per_em(),
                ));
            }
        }
        Some(centers)
    })?
}

#[test]
fn proportional_kana_preserve_asymmetric_bearings_without_shifting_small_forms() {
    assert!(proportional_kana('ぐ'));
    assert!(proportional_kana('カ'));
    for ch in ['っ', 'ァ', 'ー', '・', '字'] {
        assert!(!proportional_kana(ch));
    }
    assert_eq!(kana_center(10, 90, 100, 128), 0.);
    assert_eq!(kana_center(14, 94, 100, 128), 0.03125);
    assert_eq!(kana_center(6, 86, 100, 128), -0.03125);
}

fn shape_block(
    fonts: &FontLookup<'_>,
    layout: &TextGlyphLayout<'_>,
    compact: bool,
    pairs: bool,
) -> ShapedBlock {
    let mut block = ShapedBlock::default();
    let katakana_paragraph = fonts.seal
        && layout.vertical
        && layout.text.contains(['\n', '\r'])
        && layout.text.chars().any(|ch| matches!(ch, 'ァ'..='ヺ'))
        && !layout.text.chars().any(|ch| matches!(ch, 'ぁ'..='ん'));
    let mixed_kana = mixed_kana_bearings(layout.font, layout.font_runs);
    let kana = if layout.converted_vertical()
        && (mixed_kana
            || uses_proportional_kana(layout.font)
            || (fonts.antique_mincho.is_none()
                && antique_kana_bearings(layout.font, layout.auxiliary_font))
            || layout
                .text
                .char_indices()
                .any(|(index, _)| folded_capital_pair(layout.font, layout.text, index)))
        && fonts.default_face.primary.is_none()
    {
        family_id(fonts.db, "MS Gothic").zip(kana_centers(fonts.db, layout.text))
    } else {
        None
    };
    let terminal_group = layout.vertical
        && layout.postscript.is_some()
        && layout.size_runs.is_empty()
        && fonts.default_face.primary.is_none()
        && terminal_group_fits(
            layout.text,
            layout.font_size,
            layout.bounds[3] - layout.bounds[1],
        );
    let ascii_column =
        !terminal_group && !pairs && layout.balloon && layout.vertical && layout.text.is_ascii();
    let inline_pair = layout.balloon
        && layout.vertical
        && digit_pair_fits(
            layout.text,
            layout.font_size,
            layout.bounds[3] - layout.bounds[1],
        );
    let mut cache = HashMap::new();
    let mut faces = HashMap::new();
    // Converted dialogue uses proportional Latin advances in a horizontal
    // punctuation cell, even when the surrounding Japanese is fixed-pitch.
    let latin_marks = (!fonts.latin_display
        && (layout.converted_vertical() || layout.legacy_heading() || fonts.proportional_rows)
        && fonts.default_face.primary.is_none())
    .then(|| family_id(fonts.db, "Arial"))
    .flatten();
    let proportional = ((layout.legacy_heading() || fonts.proportional_rows)
        && fonts.default_face.primary.is_none())
    .then(|| family_id(fonts.db, "MS PGothic"))
    .flatten();
    let title_pitch = if layout.converted_vertical() && latin_marks.is_some() {
        latin_title_pitch(
            layout.text,
            layout.font_size,
            layout.bounds[3] - layout.bounds[1],
        )
    } else {
        None
    };
    let mut baseline = 0.0;
    let mut cross_start = 0.0_f32;
    for (offset, text) in lines(layout.text) {
        // sized_seal_columns requires each column to have a uniform size.
        // An enlarged neighbour does not change a base column's bearings.
        let seal_katakana = katakana_paragraph && value_at(layout.size_runs, offset).is_none();
        let mut runs: Vec<Run> = Vec::new();
        let mut has_folded = false;
        let prefix = text.trim_end_matches(['!', '?']);
        let heavy_mincho = fonts.heavy.is_some() && layout.font == "ＤＦＧ極太明朝体";
        let folded_marks = layout.converted_vertical()
            && (2..=4).contains(&(text.len() - prefix.len()))
            && layout.font_size
                + prefix
                    .char_indices()
                    .map(|(index, ch)| {
                        if folded_capital_pair(layout.font, prefix, index)
                            || gothic_digit_pair(layout.font, text, index)
                        {
                            return layout.font_size * 0.555;
                        }
                        layout.font_size
                            - layout_cell_spacing(
                                layout,
                                &prefix[..index],
                                ch,
                                layout.font_size,
                                fonts.full_kana,
                                heavy_mincho,
                                fonts.imported_antique,
                            )
                            .1
                    })
                    .sum::<f32>()
                <= layout.bounds[3] - layout.bounds[1] + 0.5 * layout.font_size;
        let mut largest = if layout.converted_vertical() && !text.is_empty() {
            0.0
        } else {
            layout.font_size
        };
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
            if fonts.proportional_rows {
                size = if matches!(
                    layout.font,
                    "ＤＦＧ極太明朝体" | "CRＣ＆Ｇ半古印" | "HG明朝B"
                ) {
                    size.floor()
                } else {
                    size.round()
                }
                .max(1.);
            }
            if layout.vertical && !layout.size_runs.is_empty() {
                size = if layout.converted_vertical() {
                    size.floor()
                } else {
                    size.round()
                }
                .max(1.);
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
            // A lone terminal mark can also have an explicit bold
            // Latin face. In that case it reserves a horizontal cell.
            let single_mark = layout.converted_vertical()
                && index == prefix.len()
                && end == text.len()
                && bold
                && requested.is_some_and(uses_legacy_gothic_fallback);
            let folded = (terminal_group
                && !prefix.is_empty()
                && (2..=4).contains(&(text.len() - prefix.len()))
                && index >= prefix.len())
                || single_mark
                || (folded_marks && index >= prefix.len())
                || (layout.converted_vertical()
                    && index < prefix.len()
                    && punctuation_cell(text, index));
            let capital = layout.converted_vertical()
                && layout.font == "ComicStudio-GA"
                && face.primary.is_none()
                && requested.is_none_or(uses_legacy_gothic_fallback)
                && embedded_capital(text, index);
            let digit = layout.converted_vertical()
                && ch.is_ascii_digit()
                && (mark_pair(text, index)
                    || (!text[..index].ends_with(|c: char| c.is_ascii_alphanumeric())
                        && !text[end..].starts_with(|c: char| c.is_ascii_alphanumeric())));
            let mystery = layout.vertical
                && face.primary.is_none()
                && mystery_run(layout.font, layout.postscript, requested);
            let folded = folded
                || (layout.converted_vertical() && folded_capital_pair(layout.font, text, index))
                || digit
                || capital
                || (mystery && mystery_pair(text, index))
                || (layout.vertical && fonts.seal && seal_mark_group(text, index));
            has_folded |= folded;
            let folded_latin = (folded || title_pitch.is_some())
                && requested.is_none_or(uses_legacy_gothic_fallback);
            if folded_latin && face.primary.is_none() {
                flags |= layout.folded_style;
            }
            let heading_mark =
                layout.legacy_heading() && heavy_heading_mark(layout.font, requested, ch);
            let font = if (folded_latin || heading_mark) && flags & 1 != 0 && face.primary.is_none()
            {
                fonts
                    .db
                    .query(&Query {
                        families: &[Family::Name("Arial")],
                        weight: fontdb::Weight::BOLD,
                        style: if flags & 2 != 0 {
                            fontdb::Style::Italic
                        } else {
                            fontdb::Style::Normal
                        },
                        ..Query::default()
                    })
                    .or(latin_marks)
                    .or(font)
            } else if (folded_latin
                || (layout.legacy_heading() || fonts.proportional_rows)
                    && latin_caption_glyph(ch, layout.legacy_heading(), fonts.latin_rule))
                && face.primary.is_none()
            {
                latin_marks.or(font)
            } else if face.primary.is_none() && (layout.legacy_heading() || fonts.proportional_rows)
            {
                proportional.or(font)
            } else {
                font
            };
            if !ch.is_whitespace() && !is_shaping_control(ch) {
                block.fallback |=
                    font.is_some() && font != face.primary && !(bold && font == face.bold_face);
                block.missing_glyphs += usize::from(font.is_none());
            }
            let orientation = if !layout.vertical {
                Orientation::Horizontal
            } else if title_pitch.is_some() {
                Orientation::LatinCell
            } else if ascii_column {
                Orientation::Sideways
            } else if (inline_pair && ch.is_ascii_digit())
                || (pairs && mark_pair(text, index))
                || folded
            {
                Orientation::DigitPair
            } else {
                Orientation::Upright
            };
            let width_factor = if layout.vertical {
                value_at(layout.width_runs, absolute).unwrap_or(1.)
            } else {
                1.
            };
            let tracking = value_at(layout.tracking_runs, absolute).unwrap_or(0.);
            let upright_substitute = orientation == Orientation::Upright && face.primary.is_none();
            // Distinct requested faces can resolve to the same fixed Gothic.
            // Preserve an HGS override boundary even in that case.
            let proportional_bearings = kana.is_some()
                && if mixed_kana {
                    requested == Some("HGS重ね角ｺﾞｼｯｸH")
                } else {
                    layout.font != "HGS重ね角ｺﾞｼｯｸH" || requested.is_none()
                };
            let wide_percent = wide_percent(ch, layout.font, upright_substitute, heavy_mincho)
                && layout.converted_vertical();
            let antique_circle = upright_substitute
                && ch == '○'
                && layout.font == "ComicStudio-PGA"
                && requested == Some("ComicStudio-GA")
                && layout.converted_vertical();
            let brush_symbols =
                upright_substitute && brush_face(layout.font, layout.postscript, requested);
            let mystery_symbols =
                mystery && matches!(orientation, Orientation::Upright | Orientation::DigitPair);
            if let Some(run) = runs.last_mut().filter(|run| {
                title_pitch.is_none()
                    && run.proportional_bearings == proportional_bearings
                    && run.antique_circle == antique_circle
                    && run.wide_percent == wide_percent
                    && run.brush_symbols == brush_symbols
                    && run.mystery_symbols == mystery_symbols
                    && run.width_factor == width_factor
                    && run.tracking == tracking
                    && run.flags == flags
                    && run.font == font
                    && run.size == size
                    && run.orientation == orientation
            }) {
                run.end = end;
            } else {
                runs.push(Run {
                    imported_antique: fonts.imported_antique,
                    antique_mincho: font.is_some() && font == fonts.antique_mincho,
                    proportional_bearings,
                    antique_circle,
                    wide_percent,
                    brush_symbols,
                    mystery_symbols,
                    rodin_substitute: upright_substitute
                        && font.is_some()
                        && font == fonts.heavy
                        && extra_bold_gothic(layout.vertical, layout.postscript),
                    heavy_gothic_kana: matches!(
                        orientation,
                        Orientation::Upright | Orientation::Horizontal
                    ) && fonts.fitted_kana
                        && font == fonts.heavy,
                    compact,
                    round_bold_dots: orientation == Orientation::Upright
                        && (bold || layout.folded_style & 1 != 0)
                        && face.primary.is_none()
                        && (layout.converted_vertical()
                            || legacy_mincho_bold(layout.font, layout.vertical, flags))
                        && matches!(
                            requested.unwrap_or(layout.font),
                            "HG明朝B" | "HGP明朝B" | "ComicStudio-GA" | "ComicStudio-PGA"
                        ),
                    terminal_bold: orientation == Orientation::DigitPair
                        && layout.converted_vertical()
                        && face.primary.is_none()
                        && flags & 1 != 0
                        && requested.unwrap_or(layout.font) == "HGP創英角ｺﾞｼｯｸUB",
                    mark_face: if orientation == Orientation::DigitPair
                        && layout.font_runs.is_empty()
                        && face.primary.is_none()
                    {
                        match layout.postscript {
                            Some("IwaAntStd-Bd") => Some(MarkFace::Antique),
                            Some("RodinPro-EB") => Some(MarkFace::HeavyGothic),
                            _ => None,
                        }
                    } else {
                        None
                    },
                    heavy_mincho,
                    display_mincho: upright_substitute
                        && font.is_some()
                        && font == fonts.heavy
                        && layout.font_runs.is_empty()
                        && display_mincho_fallback(layout.vertical, layout.postscript).is_some(),
                    width_factor,
                    seal: fonts.seal,
                    fixed_seal: fonts.fixed_seal && upright_substitute,
                    seal_katakana,
                    // A size override changes the advance but retains the brush style.
                    seal_display_column: katakana_paragraph,
                    full_kana: fonts.full_kana,
                    latin_display: fonts.latin_display,
                    proportional_rows: fonts.proportional_rows && face.primary.is_none(),
                    cell_pitch: if orientation == Orientation::Upright {
                        fonts.upright_pitch.unwrap_or_default()
                    } else {
                        title_pitch.unwrap_or_default() * if ch == ' ' { 0.25 } else { 1. }
                    },
                    substituted_heading: layout.legacy_heading()
                        && face.primary.is_none()
                        && fonts.default_face.primary.is_none(),
                    flags,
                    tracking,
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
            && layout.tracking_runs.is_empty()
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
        let line_end = text.len();
        let line = text;
        for run in runs {
            let text = &line[run.start..run.end];
            if let Some(id) = run.font {
                fonts.db.with_face_data(id, |data, index| {
                    if let Some(mut face) = Face::from_slice(data, index) {
                        let gothic_caps = run.latin_display && layout.font == "HGP重ね角ｺﾞｼｯｸH";
                        if Some(id) == fonts.heavy || gothic_caps {
                            face.set_variations(&[rustybuzz::Variation {
                                tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"),
                                value: if gothic_caps { 600. } else { 900. },
                            }]);
                        }
                        ascent = ascent
                            .max(face.ascender() as f32 * run.size / face.units_per_em() as f32);
                        let latin_cell = run.orientation == Orientation::DigitPair
                            && layout.converted_vertical()
                            && (text.bytes().all(|b| matches!(b, b'!' | b'?' | b'0'..=b'9'))
                                || folded_capital_pair(layout.font, text, 0)
                                || (layout.font == "ComicStudio-GA"
                                    && text.len() == 1
                                    && text.as_bytes()[0].is_ascii_uppercase()));
                        // Explicit tracking is a leading adjustment. A change
                        // of run must not leak the preceding run's spacing.
                        if !layout.tracking_runs.is_empty() && run.start != 0 {
                            pen += run.tracking;
                        }
                        let start = pen;
                        let centers = kana
                            .as_ref()
                            .filter(|(fixed, _)| *fixed == id)
                            .filter(|_| run.proportional_bearings)
                            .map(|(_, centers)| centers);
                        let half_em_pair = (layout.font == "HG明朝B" || fonts.imported_antique)
                            && layout.auxiliary_font.is_none()
                            && text == "!!";
                        let sans = layout.font == "A-OTF 新ゴ Pro H"
                            && Some(id) == fonts.heavy
                            && run.orientation == Orientation::Horizontal
                            && run.width_factor == 1.
                            && text == layout.text
                            && text.bytes().all(|c| c.is_ascii_uppercase() || c == b'!');
                        if fonts.default_face.primary.is_none()
                            && (sans || display_caps(layout))
                            && draw_display_caps(
                                &face,
                                text,
                                run.size,
                                sans,
                                &mut pen,
                                &mut builder,
                            )
                        {
                            // The display metrics already advanced the pen.
                        } else if matches!(run.mark_face, Some(MarkFace::HeavyGothic))
                            && run.tracking == 0.
                            && run.width_factor == 1.
                            && square_exclamations(&mut builder, text, pen, run.size)
                        {
                            pen += run.size;
                        } else if run.seal
                            && run.orientation == Orientation::DigitPair
                            && run.tracking == 0.
                            && run.width_factor == 1.
                            && seal_exclamations(
                                &mut builder,
                                text,
                                if run.seal_katakana {
                                    pen + run.size * seal_small_tsu_inset(line, run.start)
                                } else {
                                    pen
                                },
                                run.size,
                            )
                        {
                            pen += run.size * if run.seal_katakana { 0.92 } else { 1. };
                        } else if run.mystery_symbols
                            && run.orientation == Orientation::DigitPair
                            && run.tracking == 0.
                            && run.width_factor == 1.
                            && matches!(text, "!!" | "!?")
                        {
                            mystery_marks(&mut builder, pen, run.size, text == "!?");
                            pen += run.size;
                        } else if (run.heavy_mincho || half_em_pair)
                            && run.full_kana
                            && run.orientation == Orientation::DigitPair
                            && run.end == line_end
                            && run.tracking == 0.
                            && mincho_exclamations(&mut builder, text, pen, run.size, half_em_pair)
                        {
                            pen += run.size;
                        } else {
                            draw_run(&face, line, &run, layout, centers, &mut pen, &mut builder);
                        }
                        if (run.end == line_end || !layout.tracking_runs.is_empty())
                            && run.orientation != Orientation::DigitPair
                        {
                            pen -= run.tracking;
                        }
                        // A folded Latin cell retains its line gap before
                        // the next upright glyph, but not at column end.
                        if latin_cell && run.end < line_end {
                            pen += fonts
                                .folded_gap
                                .unwrap_or_else(|| (run.size * 0.11).round());
                        }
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
                // Katakana pitch already removes the ellipsis bearing.
                ends_in_dots: !seal_katakana
                    && offset + text.len() == layout.text.len()
                    && text.ends_with('…'),
                folded: has_folded,
                largest,
                pitch: 1.
                    + value_at(layout.line_spacing_runs, offset).unwrap_or(0.) / layout.font_size,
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
        let spacing = if fonts.seal && layout.vertical && !layout.size_runs.is_empty() {
            spacing * largest / layout.font_size
        } else {
            spacing
        };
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

// A full-width digit can be shaped in the same run as the quoted title.
// Adjust only the separator, leaving all preceding digit advances intact.
fn wide_number_separator(text: &str, at: usize) -> bool {
    let Some((prefix, title)) = text.split_at_checked(at) else {
        return false;
    };
    title.starts_with("　「")
        && title.ends_with('」')
        && prefix.ends_with(|ch| matches!(ch, '０'..='９'))
        && prefix
            .chars()
            .all(|ch| ch.is_ascii() || matches!(ch, '０'..='９'))
}

#[test]
fn wide_heading_digit_keeps_the_separator_adjustment_on_the_space() {
    let caption = "A2３　「春」";
    for (at, ch) in caption.char_indices() {
        assert_eq!(wide_number_separator(caption, at), ch == '　');
    }
    for prefix in ["A23", "章３", ""] {
        assert!(!wide_number_separator(
            &format!("{prefix}　「春」"),
            prefix.len()
        ));
    }
    assert!(!wide_number_separator("A３　春", "A３".len()));
}

// When a proportional Latin prefix already fits, preserve its advance.
// A substituted Japanese title can overrun the remaining space. Center
// the bracketed run in that space, without moving the prefix.
fn heading_overhang(prefix: &str, title: &str, overflow: f32, size: f32) -> f32 {
    if prefix.is_ascii()
        && !prefix.is_empty()
        && title.starts_with("　「")
        && title.ends_with('」')
        && overflow > 0.
        && overflow <= size * 0.5
    {
        (overflow * 0.5).ceil()
    } else {
        0.
    }
}

#[test]
fn heading_overhang_is_shared_by_the_two_outer_bearings() {
    assert_eq!(heading_overhang("A2", "　「春」", 15., 60.), 8.);
    assert_eq!(heading_overhang("A2", "　「春」", -1., 60.), 0.);
    assert_eq!(heading_overhang("A2", "　春", 15., 60.), 0.);
    assert_eq!(heading_overhang("", "　「春」", 15., 60.), 0.);
}

// A heavy Latin punctuation run changes the total advance of a
// centered heading even when the surrounding kanji are regular.
fn heavy_heading_mark(default: &str, requested: Option<&str>, ch: char) -> bool {
    default == "HGP重ね角ｺﾞｼｯｸH" && requested == Some("HGP創英角ｺﾞｼｯｸUB") && matches!(ch, '!' | '?')
}

#[test]
fn heavy_heading_marks_require_the_latin_override() {
    let mark = |face, ch| heavy_heading_mark("HGP重ね角ｺﾞｼｯｸH", face, ch);
    let latin = Some("HGP創英角ｺﾞｼｯｸUB");
    assert!(mark(latin, '!') && mark(latin, '?'));
    assert!(!mark(latin, '！'));
    assert!(!mark(None, '!'));
    assert!(!mark(Some("ComicStudio-GA"), '?'));
}

// The horizontal heading uses the Latin note's half-em advance and
// ascent. The full-width Japanese note can clip the flag at the right.
fn latin_caption_glyph(ch: char, heading: bool, latin_rule: bool) -> bool {
    !ch.is_ascii_control() && (ch.is_ascii() || ch == '…' || latin_rule || (heading && ch == '♪'))
}

#[test]
fn latin_caption_note_is_specific_to_headings() {
    assert!(latin_caption_glyph('♪', true, false));
    assert!(!latin_caption_glyph('♪', false, false));
    assert!(latin_caption_glyph('…', false, false));
    assert!(!latin_caption_glyph('音', true, false));
    assert!(!latin_caption_glyph('\n', true, true));
}

// Proportional Gothic substitution compresses the full-width period.
// The leading bearing and the total advance have separate reductions.
fn heading_spacing(text: &str, size: f32) -> (f32, f32) {
    if text.starts_with('．') {
        (size / 16., size * 0.37)
    } else if text.starts_with('「') {
        (-size * 0.05, 0.)
    } else if text.starts_with('」') {
        (size * 0.05, 0.)
    } else {
        (0., 0.)
    }
}

#[test]
fn proportional_heading_brackets_move_toward_the_text_without_shifting_it() {
    assert_eq!(heading_spacing("「字", 400.), (-20., 0.));
    assert_eq!(heading_spacing("」", 400.), (20., 0.));
}

#[test]
fn full_width_period_shortens_only_the_proportional_heading_run() {
    assert_eq!(heading_spacing("．a", 400.), (25., 148.));
    assert_eq!(heading_spacing("．", 200.), (12.5, 74.));
    for s in [".", "…", "。", "a．"] {
        assert_eq!(heading_spacing(s, 400.), (0., 0.));
    }
}

fn ratio_spacing(text: &str, at: usize, size: f32) -> Option<(f32, f32)> {
    // The proportional fallback keeps the full-width colon's ink but
    // removes about 0.13 em on each side between Latin digits.
    let right = text.get(at..)?.strip_prefix('：')?;
    if !text.as_bytes()[..at].last()?.is_ascii_digit()
        || !right.as_bytes().first()?.is_ascii_digit()
    {
        return None;
    }
    let trim = (size * 0.26).round();
    Some(((trim * 0.5).round(), trim))
}

#[test]
fn ratio_spacing_requires_a_fullwidth_separator_between_digits() {
    assert_eq!(ratio_spacing("値3：4", 4, 100.), Some((13., 26.)));
    for (s, at) in [("3:4", 1), ("A：4", 1), ("3：", 1), ("：4", 0), ("3：X", 1)] {
        assert_eq!(ratio_spacing(s, at, 100.), None);
    }
}

// Converted horizontal paragraphs use the proportional Gothic advance
// with additional punctuation trims. These are not vertical cell trims.
fn antique_spacing(s: &str, size: f32) -> (f32, f32) {
    match s.chars().next() {
        Some('、' | '。') => ((size / 16.).round(), (size * 0.26).round()),
        Some('・') => ((size * 0.11).round(), (size * 0.21).round()),
        Some('「') => ((size / 12.).round(), (size * 0.12).round()),
        Some('」') => (0., (size * 0.12).round()),
        _ => (0., 0.),
    }
}

#[test]
fn proportional_paragraph_uses_line_baselines_and_horizontal_punctuation() {
    let ys = antique_rows("字\nA\n次", 108., 348., &[], true).unwrap();
    assert_eq!(ys, [105., 217., 333.]);
    assert_eq!(antique_spacing("、次", 108.), (7., 28.));
    assert_eq!(antique_spacing("字", 108.), (0., 0.));
    assert_eq!(antique_spacing("「", 108.), (9., 13.));
    assert_eq!(antique_spacing("」", 108.), (0., 13.));
}

// Italic groups include additional overhang in the saved width.
fn wide_mark_group(text: &str, width: f32, em: f32, italic: bool) -> bool {
    let minimum = if italic { 1.75 } else { 1.25 };
    (2..=4).contains(&text.len())
        && text.bytes().all(|c| matches!(c, b'!' | b'?'))
        && (minimum..=2.05).contains(&(width / em))
}

// A wide bold group at the end of one converted column keeps
// its bottom bearing even when substitute kana advances differ. Only
// use that edge when the natural end is within a fraction of a cell.
fn terminal_mark_baseline(height: f32, start: f32, em: f32, italic: bool) -> Option<f32> {
    let bearing = if italic { 0.214 } else { 0.212 };
    let baseline = height - bearing * em;
    ((baseline - (start + 0.9 * em)).abs() <= 0.15 * em).then_some(baseline)
}

#[test]
fn bold_upright_marks_do_not_require_italic_overhang() {
    assert!(wide_mark_group("!!", 130., 100., false));
    assert!(!wide_mark_group("!!", 100., 100., false));
    assert!(!wide_mark_group("!!!", 300., 100., false));
    let baseline = terminal_mark_baseline(310., 200., 100., false).unwrap();
    assert!((baseline - 288.8).abs() < 0.001);
}

#[test]
fn terminal_italic_marks_use_the_saved_bottom_bearing() {
    assert!(wide_mark_group("!!", 190., 100., true));
    assert!(wide_mark_group("!?!?", 190., 100., true));
    assert!(!wide_mark_group("!!", 130., 100., true));
    assert!(!wide_mark_group("12", 190., 100., true));
    assert!(!wide_mark_group("字!", 190., 100., true));
    let baseline = terminal_mark_baseline(310., 200., 100., true).unwrap();
    assert!((baseline - 288.6).abs() < 0.001);
    assert_eq!(
        Some(baseline),
        terminal_mark_baseline(310., 207., 100., true)
    );
    assert!(terminal_mark_baseline(380., 200., 100., true).is_none());
}

// Preserve the ink width of the substitute. Distribute a moderate
// residual across the gaps of a Japanese caption. Mixed Latin runs
// retain their own advances, including narrow terminal punctuation.
fn mincho_tracking(text: &str, count: usize, width: f32, measured: f32, em: f32) -> f32 {
    if count < 2 || text.chars().any(|c| c.is_ascii()) {
        return 0.;
    }
    let delta = (width - measured) / (count - 1) as f32;
    if delta.abs() <= em * 0.15 { delta } else { 0. }
}

// In a plain Japanese caption the Mincho substitute's kanji
// already occupy a full cell. Absorb compression in kana gaps.
fn mincho_kana_gap(text: &str, tracking: f32) -> Option<f32> {
    if tracking >= 0.
        || !text
            .chars()
            .all(|ch| matches!(ch, 'ぁ'..='ヾ' | '一'..='鿿'))
    {
        return None;
    }
    let gaps = text
        .chars()
        .skip(1)
        .filter(|c| ('ぁ'..='ヾ').contains(c))
        .count();
    (gaps > 0).then(|| tracking * (text.chars().count() - 1) as f32 / gaps as f32)
}

// A proportional Mincho row containing a prolonged sound mark
// narrows the katakana and mark independently. Keep full-width kanji
// fixed when fitting the remaining advances to the saved frame.
fn mincho_sound_pitch(ch: char, em: f32) -> f32 {
    let fraction = match ch {
        'ー' => 0.88,
        'ン' => 0.84,
        'マ' => 0.92,
        'ヤ' => 0.93,
        'ァ'..='ヺ' => 0.85,
        'で' => 0.89,
        'ぁ'..='ん' => 0.925,
        _ => 1.,
    };
    em * fraction
}

// The substitute's katakana sit lower than the ideographic body.
// Move the ink without changing advances or the saved line height.
fn mincho_sound_bearing(ch: char, em: f32) -> (f32, f32) {
    let (dx, dy) = match ch {
        'ロ' => (-0.025, -0.03),
        'ン' => (-0.015, -0.03),
        'マ' => (0.005, -0.04),
        'ー' => (0., -0.025),
        'ァ'..='ヺ' => (-0.005, -0.02),
        'で' => (-0.005, -0.025),
        _ => (0., 0.),
    };
    (dx * em, dy * em)
}

#[test]
fn mincho_katakana_bearings_scale_with_em() {
    assert_eq!(mincho_sound_bearing('森', 80.), (0., 0.));
    assert_eq!(mincho_sound_bearing('ー', 80.), (0., -2.));
    assert_eq!(mincho_sound_bearing('ー', 160.), (0., -4.));
    assert!(mincho_sound_bearing('カ', 80.).1 < 0.);
}

fn mincho_sound_fit(text: &str, width: f32, em: f32) -> Option<f32> {
    if !text.contains('ー')
        || !text.chars().any(|ch| matches!(ch, 'ァ'..='ヺ'))
        || !text
            .chars()
            .all(|ch| matches!(ch, '一'..='鿿' | 'ぁ'..='ん' | 'ァ'..='ヺ' | 'ー'))
    {
        return None;
    }
    let mut flexible = 0.;
    let mut fixed = 0.;
    for ch in text.chars() {
        let pitch = mincho_sound_pitch(ch, em);
        if pitch < em {
            flexible += pitch;
        } else {
            fixed += pitch;
        }
    }
    let ratio = (width - fixed) / flexible;
    (0.98..=1.02).contains(&ratio).then_some(ratio)
}

#[test]
fn mincho_prolonged_mark_keeps_room_for_its_neighbors() {
    let text = "空ローナ";
    let fit = mincho_sound_fit(text, 360., 100.).unwrap();
    assert!((fit * 258. - 260.).abs() < 0.001);
    assert_eq!(mincho_sound_pitch('空', 100.), 100.);
    assert!(mincho_sound_pitch('ン', 100.) < mincho_sound_pitch('ー', 100.));
    for invalid in ["空ロナ", "空ロ…ー", "空ローA", "空ーあ", "ロ\nー"] {
        assert!(mincho_sound_fit(invalid, 360., 100.).is_none());
    }
    assert!(mincho_sound_fit(text, 400., 100.).is_none());
}

// In a proportional Mincho caption split by a single ellipsis, keep
// kanji and the three dots at full pitch. Fit only the hiragana to
// the saved frame, provided it agrees with the expected bearings.
fn mincho_caption_pitch(ch: char, em: f32) -> f32 {
    match ch {
        'ん' | 'な' => em * 0.85,
        'ぁ'..='ん' => em * 0.9,
        _ => em,
    }
}

fn mincho_caption_fit(text: &str, width: f32, em: f32) -> Option<f32> {
    let (left, right) = text.split_once('…')?;
    if left.is_empty()
        || right.is_empty()
        || !left
            .chars()
            .chain(right.chars())
            .all(|c| matches!(c,'ぁ'..='ん'|'一'..='鿿'))
    {
        return None;
    }
    let kana: f32 = text
        .chars()
        .filter(|c| ('ぁ'..='ん').contains(c))
        .map(|c| mincho_caption_pitch(c, em))
        .sum();
    let fixed = text
        .chars()
        .filter(|c| matches!(c, '…' | '一'..='鿿'))
        .count() as f32
        * em;
    if kana <= 0. {
        return None;
    }
    let ratio = (width - fixed) / kana;
    (0.98..=1.02).contains(&ratio).then_some(ratio)
}

#[test]
fn mincho_caption_preserves_kanji_and_medial_dots() {
    assert_eq!(mincho_caption_fit("朝あ…ん", 375., 100.), Some(1.));
    assert_eq!(mincho_caption_pitch('朝', 100.), 100.);
    assert_eq!(mincho_caption_pitch('…', 100.), 100.);
    for text in ["朝あ…", "あ…い…う", "あ…A", "あ…\nい", "朝…夕"] {
        assert_eq!(mincho_caption_fit(text, 375., 100.), None);
    }
    assert_eq!(mincho_caption_fit("朝あ…ん", 400., 100.), None);
}

// Terminal full-width exclamation marks in short proportional
// captions have a compact pitch, independent of the fallback font.
fn mincho_terminal(text: &str, width: f32, em: f32) -> Option<f32> {
    let prefix = text.strip_suffix("！！")?;
    if prefix.is_empty() || prefix.ends_with('！') {
        return None;
    }
    let pitch = 0.305 * em;
    let body = width - pitch * 2.;
    let ratio = body / (prefix.chars().count() as f32 * em);
    (0.8..=1.05).contains(&ratio).then_some(pitch)
}

#[test]
fn mincho_caption_reserves_room_for_both_final_marks() {
    assert_eq!(mincho_terminal("アオ！！", 492., 200.), Some(61.));
    assert_eq!(mincho_terminal("アオ！！", 800., 200.), None);
    assert_eq!(mincho_terminal("アオ！", 420., 200.), None);
    assert_eq!(mincho_kana_gap("朝日あい", -4.), Some(-6.));
    assert_eq!(mincho_kana_gap("朝…あい", -4.), None);
}

#[test]
fn horizontal_mincho_tracking_keeps_outlines_and_latin_widths() {
    assert_eq!(mincho_tracking("花…空", 3, 276., 300., 100.), -12.);
    assert_eq!(mincho_tracking("花…空", 3, 150., 300., 100.), 0.);
    assert_eq!(mincho_tracking("花!!", 3, 170., 180., 100.), 0.);
    assert_eq!(mincho_tracking("花", 1, 90., 100., 100.), 0.);
}

// A folded pair has a broad rounded shoulder, a short narrow tip
// and closely spaced dots. Keep its pitch independent of the Latin face.
fn mystery_marks(path: &mut PathBuilder, top: f32, em: f32, question: bool) {
    let top = if question { top - em * 0.01 } else { top };
    let y = |offset: f32| top + offset * em;
    let centers: &[f32] = if question { &[-0.24] } else { &[-0.184, 0.184] };
    for &center in centers {
        let x = |offset: f32| (center + offset) * em;
        path.move_to(x(-0.09), y(0.24));
        path.cubic_to(x(-0.09), y(0.12), x(0.12), y(0.12), x(0.09), y(0.22));
        path.cubic_to(x(0.04), y(0.4), x(0.07), y(0.45), x(0.04), y(0.51));
        path.cubic_to(x(0.02), y(0.55), x(0.03), y(0.62), x(0.03), y(0.65));
        path.cubic_to(x(0.03), y(0.7), x(-0.03), y(0.7), x(-0.03), y(0.65));
        path.cubic_to(x(-0.03), y(0.33), x(-0.09), y(0.34), x(-0.09), y(0.24));
        path.close();
        path.push_circle(x(0.), y(0.8), em * 0.086);
    }
    if question {
        // The wider hook takes more than half the cell. Both dots
        // share the same baseline, independent of the fallback ascent.
        let x = |offset: f32| (0.24 + offset) * em;
        path.move_to(x(-0.22), y(0.34));
        path.cubic_to(x(-0.22), y(0.09), x(0.24), y(0.07), x(0.24), y(0.35));
        path.cubic_to(x(0.24), y(0.49), x(0.03), y(0.43), x(0.03), y(0.57));
        path.line_to(x(0.03), y(0.65));
        path.cubic_to(x(0.03), y(0.7), x(-0.03), y(0.7), x(-0.03), y(0.65));
        path.line_to(x(-0.06), y(0.52));
        path.cubic_to(x(-0.07), y(0.46), x(0.09), y(0.51), x(0.09), y(0.34));
        path.cubic_to(x(0.09), y(0.17), x(-0.15), y(0.2), x(-0.08), y(0.3));
        path.cubic_to(x(-0.01), y(0.4), x(-0.22), y(0.49), x(-0.22), y(0.34));
        path.close();
        path.push_circle(x(0.), y(0.8), em * 0.086);
    }
}

#[test]
fn folded_display_marks_leave_room_above_and_below() {
    let mut path = PathBuilder::new();
    mystery_marks(&mut path, 10., 100., false);
    let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
    assert!((54. ..57.).contains(&bounds.width()));
    assert!((23. ..27.).contains(&bounds.top()));
    assert!((bounds.bottom() - 98.6).abs() < 0.01);
    let mut mixed = PathBuilder::new();
    mystery_marks(&mut mixed, 10., 100., true);
    let mixed = mixed.finish().unwrap().compute_tight_bounds().unwrap();
    assert!(mixed.width() > bounds.width() && mixed.width() < 100.);
    assert!(mixed.bottom() < bounds.bottom() && mixed.top() > 10.);
}

// In substituted Mincho the folded exclamation marks have
// round dots and tapered stems. Their horizontal pitch stays fixed
// while the entire group consumes a single vertical cell.
fn mincho_exclamations(
    builder: &mut PathBuilder,
    text: &str,
    top: f32,
    size: f32,
    half_em_pair: bool,
) -> bool {
    if text != "!!" && (half_em_pair || text != "!!!!") {
        return false;
    }
    // HG Mincho and imported Antique use two half-em advances and narrower stems.
    let (pitch, center, radius, end, dot, dot_radius) = if half_em_pair {
        (0.5, 0.14, 0.075, 0.74, 0.875, 0.065)
    } else {
        (0.294, 0.21, 0.11, 0.64, 0.76, 0.10)
    };
    for i in 0..text.len() {
        let x = (i as f32 - (text.len() - 1) as f32 * 0.5) * size * pitch;
        let cy = top + size * center;
        let r = size * radius;
        let tip = top + size * end;
        builder.move_to(x - r, cy);
        builder.cubic_to(x - r, cy - r * 1.333, x + r, cy - r * 1.333, x + r, cy);
        builder.line_to(x + size * 0.015, tip);
        builder.line_to(x - size * 0.015, tip);
        builder.close();
        builder.push_circle(x, top + size * dot, size * dot_radius);
    }
    true
}

#[test]
fn folded_mincho_marks_keep_their_stem_and_dot_height() {
    for text in ["!!", "!!!!"] {
        let mut path = PathBuilder::new();
        assert!(mincho_exclamations(&mut path, text, 20., 100., false));
        let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
        assert!((bounds.top() - 30.).abs() < 0.1);
        assert!((bounds.bottom() - 106.).abs() < 0.1);
        assert!((bounds.width() - 22. - (text.len() - 1) as f32 * 29.4).abs() < 0.1);
    }
    let mut path = PathBuilder::new();
    assert!(!mincho_exclamations(&mut path, "!?", 0., 100., false));
    assert!(path.finish().is_none());
}

#[test]
fn folded_mincho_and_imported_antique_pairs_use_half_em_pitch() {
    let mut path = PathBuilder::new();
    assert!(!mincho_exclamations(&mut path, "!!!!", 0., 100., true));
    assert!(mincho_exclamations(&mut path, "!!", 0., 100., true));
    let bounds = path.finish().unwrap().compute_tight_bounds().unwrap();
    assert!((bounds.width() - 65.).abs() < 0.1);
    assert!((bounds.top() - 6.5).abs() < 0.1);
    assert!((bounds.bottom() - 94.).abs() < 0.1);
}

// The Mincho box uses hairlines around a much heavier pair of stems.
// Place the three counters at equal intervals without scaling the pen.
fn antique_mincho_box(builder: &mut PathBuilder, top: f32, em: f32, width: f32) {
    let mut p = PathBuilder::new();
    p.move_to(-10., 3.);
    p.line_to(3., 7.);
    p.quad_to(-5., 15., -10., 23.);
    p.line_to(-14., 23.);
    p.close();
    p.move_to(-34., 18.);
    p.line_to(-24., 23.);
    p.line_to(-24., 94.);
    p.quad_to(-27., 96., -34., 96.);
    p.close();
    p.move_to(21., 23.);
    p.line_to(25., 17.);
    p.line_to(34., 27.);
    p.line_to(31., 30.);
    p.line_to(31., 92.);
    p.quad_to(27., 94., 21., 94.);
    p.close();
    for y in [22.5, 43.5, 64.5, 85.5] {
        p.move_to(-25., y);
        p.line_to(22., y);
        p.line_to(22., y + 2.5);
        p.line_to(-25., y + 2.5);
        p.close();
    }
    let scale = em / 100.;
    if let Some(path) = p
        .finish()
        .and_then(|path| path.transform(Transform::from_row(scale * width, 0., 0., scale, 0., top)))
    {
        builder.push_path(&path);
    }
}

#[test]
fn antique_mincho_counters_keep_their_height_under_condensation() {
    for width in [1., 0.75] {
        let mut p = PathBuilder::new();
        antique_mincho_box(&mut p, 10., 100., width);
        let mut image = tiny_skia::Pixmap::new(100, 120).unwrap();
        image.fill_path(
            &p.finish().unwrap(),
            &Paint::default(),
            FillRule::Winding,
            Transform::from_translate(50., 0.),
            None,
        );
        for y in [33, 54, 75, 96] {
            assert_eq!(image.pixel(50, y).unwrap().alpha(), 255);
        }
        for y in [44, 65, 86] {
            assert_eq!(image.pixel(50, y).unwrap().alpha(), 0);
        }
    }
}

// Imported Antique kana use a strong downstroke, fine returns and a
// small counter. Scale these contours with each run, preserving its pen.
fn imported_antique_kana(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'な' => {
            p.move_to(30., 10.);
            p.cubic_to(33., 3., 48., 7., 44., 13.);
            p.cubic_to(39., 31., 25., 68., 19., 69.);
            p.cubic_to(12., 71., 11., 62., 16., 56.);
            p.quad_to(30., 38., 35., 15.);
            p.quad_to(36., 10., 30., 10.);
            p.close();
            p.move_to(17., 17.);
            p.cubic_to(21., 26., 48., 22., 47., 14.);
            p.cubic_to(62., 16., 44., 32., 26., 30.);
            p.quad_to(16., 29., 17., 17.);
            p.close();
            p.move_to(66., 24.);
            p.cubic_to(92., 23., 94., 47., 80., 42.);
            p.cubic_to(57., 31., 66., 63., 66., 76.);
            p.cubic_to(66., 101., 33., 95., 35., 80.);
            p.cubic_to(37., 65., 66., 65., 81., 76.);
            p.cubic_to(88., 82., 84., 91., 77., 85.);
            p.cubic_to(62., 72., 43., 72., 42., 79.);
            p.cubic_to(41., 86., 56., 87., 57., 79.);
            p.cubic_to(59., 58., 49., 46., 72., 36.);
            p.quad_to(79., 32., 66., 26.);
            p.close();
        }
        'ん' => {
            p.move_to(42., 9.);
            p.cubic_to(45., 4., 60., 15., 54., 23.);
            p.quad_to(38., 41., 30., 57.);
            p.cubic_to(45., 40., 67., 44., 60., 71.);
            p.cubic_to(55., 88., 81., 87., 88., 59.);
            p.line_to(90., 60.);
            p.cubic_to(85., 101., 47., 97., 51., 70.);
            p.cubic_to(56., 39., 28., 53., 22., 86.);
            p.cubic_to(20., 98., 7., 92., 11., 80.);
            p.cubic_to(17., 62., 43., 22., 44., 16.);
            p.quad_to(46., 11., 42., 9.);
            p.close();
        }
        'ど' => {
            p.move_to(33., 11.);
            p.cubic_to(34., 5., 53., 10., 51., 17.);
            p.quad_to(48., 27., 49., 49.);
            p.line_to(42., 54.);
            p.cubic_to(37., 31., 44., 11., 33., 11.);
            p.close();
            p.move_to(40., 53.);
            p.line_to(60., 38.);
            p.cubic_to(66., 33., 76., 48., 67., 49.);
            p.cubic_to(30., 58., 17., 89., 68., 79.);
            p.cubic_to(82., 75., 86., 89., 75., 90.);
            p.cubic_to(24., 96., 16., 72., 40., 53.);
            p.close();
            for (x, y) in [(67., 22.), (71., 15.)] {
                p.move_to(x, y);
                p.cubic_to(x + 17., y, x + 15., y + 13., x + 9., y + 10.);
                p.quad_to(x + 6., y + 3., x, y + 2.);
                p.close();
            }
        }
        'も' => {
            p.move_to(37., 9.);
            p.cubic_to(40., 2., 57., 10., 53., 18.);
            p.cubic_to(41., 46., 30., 86., 54., 83.);
            p.cubic_to(69., 81., 65., 57., 53., 46.);
            p.line_to(55., 45.);
            p.cubic_to(86., 66., 74., 95., 53., 93.);
            p.cubic_to(22., 92., 35., 57., 42., 20.);
            p.quad_to(44., 8., 37., 9.);
            p.close();
            p.move_to(28., 23.);
            p.quad_to(32., 28., 49., 29.);
            p.cubic_to(56., 29., 57., 40., 51., 40.);
            p.cubic_to(33., 39., 22., 57., 46., 57.);
            p.cubic_to(55., 57., 55., 70., 46., 68.);
            p.cubic_to(25., 66., 21., 50., 37., 37.);
            p.quad_to(29., 33., 28., 23.);
            p.close();
        }
        _ => return false,
    }
    let scale = em / 100.;
    let transform = Transform::from_row(scale * width, 0., 0., scale, -em * width * 0.5, top);
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn imported_antique_kana_scale_with_the_run_without_moving_the_cell() {
    for ch in ['な', 'ん', 'ど', 'も'] {
        let bounds = |em, width| {
            let mut p = PathBuilder::new();
            assert!(imported_antique_kana(&mut p, ch, 20., em, width));
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let a = bounds(100., 1.);
        let b = bounds(200., 0.5);
        assert!(a.top() > 20. && a.bottom() < 120.);
        assert!((a.width() - b.width()).abs() < 0.001);
        assert!((a.height() * 2. - b.height()).abs() < 0.001);
    }
}

// The auxiliary Antique face uses tapered kana. Keep the upright
// bearings independent of the parent column's width adjustment.
fn antique_mincho_letter(path: &mut PathBuilder, ch: char, top: f32, em: f32, width: f32) -> bool {
    let mut p = PathBuilder::new();
    match ch {
        'た' => {
            p.move_to(31., 8.);
            p.quad_to(36., 3., 49., 12.);
            p.cubic_to(39., 25., 31., 75., 21., 90.);
            p.quad_to(17., 93., 14., 84.);
            p.cubic_to(25., 63., 34., 28., 36., 13.);
            p.close();
            p.move_to(11., 23.);
            p.cubic_to(15., 34., 46., 27., 57., 19.);
            p.cubic_to(74., 25., 61., 28., 19., 36.);
            p.quad_to(10., 33., 11., 23.);
            p.close();
            p.move_to(45., 49.);
            p.cubic_to(57., 34., 91., 29., 89., 44.);
            p.quad_to(73., 42., 56., 53.);
            p.line_to(66., 42.);
            p.quad_to(54., 43., 45., 49.);
            p.close();
            p.move_to(47., 61.);
            p.cubic_to(45., 81., 62., 87., 87., 79.);
            p.cubic_to(104., 90., 83., 91., 67., 89.);
            p.quad_to(39., 89., 47., 61.);
            p.close();
        }
        'し' => {
            p.move_to(24., 12.);
            p.quad_to(27., 6., 42., 15.);
            p.cubic_to(37., 22., 35., 49., 36., 65.);
            p.cubic_to(37., 90., 73., 83., 92., 59.);
            p.line_to(93., 60.);
            p.cubic_to(72., 95., 27., 101., 28., 66.);
            p.line_to(30., 20.);
            p.quad_to(30., 14., 24., 12.);
            p.close();
        }
        '弱' => {
            // Each half has a hairline across the top and a hooked return.
            for dx in [0., 43.] {
                p.move_to(dx + 8., 11.);
                p.line_to(dx + 36., 11.);
                p.line_to(dx + 40., 6.);
                p.line_to(dx + 50., 16.);
                p.line_to(dx + 45., 19.);
                p.line_to(dx + 45., 36.);
                p.line_to(dx + 36., 38.);
                p.line_to(dx + 36., 32.);
                p.line_to(dx + 21., 32.);
                p.line_to(dx + 19., 45.);
                p.line_to(dx + 39., 45.);
                p.line_to(dx + 43., 39.);
                p.line_to(dx + 52., 50.);
                p.line_to(dx + 48., 52.);
                p.quad_to(dx + 48., 93., dx + 32., 95.);
                p.quad_to(dx + 32., 88., dx + 20., 84.);
                p.line_to(dx + 34., 85.);
                p.quad_to(dx + 39., 82., dx + 39., 47.);
                p.line_to(dx + 19., 47.);
                p.line_to(dx + 17., 54.);
                p.line_to(dx + 10., 55.);
                p.line_to(dx + 13., 25.);
                p.line_to(dx + 21., 29.);
                p.line_to(dx + 36., 29.);
                p.line_to(dx + 36., 14.);
                p.line_to(dx + 8., 14.);
                p.close();
                p.move_to(dx + 17., 52.);
                p.cubic_to(dx + 37., 55., dx + 31., 73., dx + 24., 65.);
                p.quad_to(dx + 22., 57., dx + 17., 52.);
                p.close();
                p.move_to(dx + 6., 76.);
                p.quad_to(dx + 18., 75., dx + 37., 67.);
                p.line_to(dx + 37., 69.);
                p.line_to(dx + 17., 82.);
                p.line_to(dx + 15., 87.);
                p.close();
            }
        }
        'で' => {
            p.move_to(9., 18.);
            p.cubic_to(14., 29., 28., 22., 71., 15.);
            p.cubic_to(84., 8., 99., 22., 88., 22.);
            p.cubic_to(48., 19., 25., 77., 68., 77.);
            p.cubic_to(77., 77., 86., 91., 74., 90.);
            p.cubic_to(30., 86., 32., 44., 56., 25.);
            p.quad_to(27., 30., 22., 35.);
            p.quad_to(9., 31., 9., 18.);
            p.close();
            for (x, y) in [(69., 35.), (78., 30.)] {
                p.move_to(x, y);
                p.cubic_to(x + 17., y + 2., x + 16., y + 17., x + 9., y + 14.);
                p.quad_to(x + 7., y + 6., x, y);
                p.close();
            }
        }
        'い' => {
            p.move_to(9., 17.);
            p.quad_to(13., 12., 26., 23.);
            p.cubic_to(22., 40., 21., 65., 27., 66.);
            p.line_to(47., 40.);
            p.line_to(48., 41.);
            p.cubic_to(27., 84., 40., 68., 35., 82.);
            p.cubic_to(18., 87., 15., 57., 16., 30.);
            p.quad_to(16., 21., 9., 17.);
            p.close();
            p.move_to(65., 25.);
            p.cubic_to(92., 35., 100., 69., 86., 66.);
            p.cubic_to(79., 64., 88., 48., 65., 26.);
            p.close();
        }
        'せ' => {
            p.move_to(7., 39.);
            p.cubic_to(15., 51., 27., 39., 79., 35.);
            p.cubic_to(92., 25., 106., 40., 90., 40.);
            p.quad_to(38., 40., 16., 53.);
            p.quad_to(5., 48., 7., 39.);
            p.close();
            p.move_to(22., 21.);
            p.quad_to(28., 15., 39., 24.);
            p.cubic_to(35., 81., 30., 80., 64., 80.);
            p.cubic_to(86., 73., 89., 91., 74., 90.);
            p.cubic_to(26., 91., 29., 86., 30., 34.);
            p.quad_to(30., 22., 22., 21.);
            p.close();
            p.move_to(55., 11.);
            p.quad_to(58., 5., 72., 15.);
            p.cubic_to(66., 24., 76., 69., 60., 72.);
            p.quad_to(55., 63., 42., 57.);
            p.quad_to(61., 64., 62., 58.);
            p.quad_to(65., 12., 55., 11.);
            p.close();
        }
        'さ' => {
            p.move_to(50., 5.);
            p.cubic_to(44., 12., 66., 42., 81., 58.);
            p.quad_to(84., 74., 75., 67.);
            p.cubic_to(25., 43., 6., 88., 63., 82.);
            p.cubic_to(74., 75., 86., 93., 65., 91.);
            p.cubic_to(9., 95., 3., 46., 69., 57.);
            p.quad_to(42., 17., 39., 17.);
            p.quad_to(42., 8., 50., 5.);
            p.close();
            p.move_to(14., 29.);
            p.cubic_to(23., 41., 62., 28., 72., 19.);
            p.cubic_to(96., 21., 83., 29., 47., 38.);
            p.quad_to(20., 45., 14., 29.);
            p.close();
        }
        'の' => {
            p.move_to(49., 87.);
            p.cubic_to(96., 69., 87., 13., 52., 21.);
            p.line_to(57., 27.);
            p.cubic_to(45., 60., 32., 84., 21., 80.);
            p.cubic_to(-5., 69., 15., 18., 53., 17.);
            p.cubic_to(108., 12., 105., 79., 49., 88.);
            p.close();
            p.move_to(45., 22.);
            p.cubic_to(18., 26., 8., 69., 25., 71.);
            p.cubic_to(31., 70., 51., 27., 45., 22.);
            p.close();
        }
        'わ' => {
            p.move_to(23., 8.);
            p.quad_to(26., 4., 40., 10.);
            p.cubic_to(37., 21., 35., 39., 36., 84.);
            p.quad_to(36., 92., 29., 93.);
            p.quad_to(27., 80., 16., 70.);
            p.line_to(29., 79.);
            p.line_to(31., 13.);
            p.close();
            p.move_to(10., 28.);
            p.cubic_to(17., 37., 30., 23., 39., 26.);
            p.quad_to(48., 28., 38., 35.);
            p.line_to(12., 80.);
            p.quad_to(7., 86., 7., 72.);
            p.quad_to(23., 54., 32., 34.);
            p.line_to(16., 39.);
            p.line_to(10., 32.);
            p.close();
            p.move_to(30., 49.);
            p.cubic_to(59., 16., 93., 26., 93., 55.);
            p.quad_to(94., 81., 50., 87.);
            p.cubic_to(102., 68., 78., 7., 33., 50.);
            p.close();
        }
        'ミ' => {
            for (x, y, end, drop) in [
                (23., 12., 64., 19.),
                (18., 37., 58., 18.),
                (16., 67., 69., 24.),
            ] {
                p.move_to(x, y);
                p.cubic_to(end - 5., y, end + 6., y + drop - 4., end - 3., y + drop);
                p.quad_to(end - 7., y + drop + 2., end - 13., y + drop - 5.);
                p.quad_to((end + x) * 0.5, y + 6., x, y + 1.);
                p.close();
            }
        }
        'キ' => {
            p.move_to(28., 11.);
            p.quad_to(34., 6., 45., 11.);
            p.cubic_to(44., 20., 60., 76., 64., 92.);
            p.quad_to(63., 98., 54., 93.);
            p.line_to(37., 14.);
            p.close();
            for (x, y, end, rise) in [(11., 37., 78., 14.), (8., 63., 94., 19.)] {
                p.move_to(x, y - 4.);
                p.cubic_to(
                    x + 5.,
                    y + 3.,
                    end - 21.,
                    y - rise + 10.,
                    end - 10.,
                    y - rise,
                );
                p.quad_to(end + 3., y - rise + 2., end, y - rise + 8.);
                p.quad_to(52., y - 6., x + 7., y + 7.);
                p.line_to(x, y + 1.);
                p.close();
            }
        }
        _ => return false,
    }
    let (left, inset) = match ch {
        'ミ' => (-0.455, 0.),
        '弱' => (-0.517, 0.),
        'さ' => (-0.525, 0.),
        'せ' | 'た' | 'し' => (-0.526, 0.),
        'の' => (-0.526, 0.017),
        'い' => (-0.517, 0.017),
        'で' => (-0.517, 0.009),
        _ => (-0.5, 0.),
    };
    let transform = Transform::from_row(
        em * width / 100.,
        0.,
        0.,
        em / 100.,
        left * em * width,
        top + em * inset,
    );
    let Some(outline) = p.finish().and_then(|p| p.transform(transform)) else {
        return false;
    };
    path.push_path(&outline);
    true
}

#[test]
fn antique_mincho_letters_keep_their_height_in_narrow_columns() {
    for ch in [
        'わ', 'ミ', 'キ', 'で', 'い', 'さ', 'せ', 'の', '弱', 'た', 'し',
    ] {
        let bounds = |width| {
            let mut p = PathBuilder::new();
            assert!(antique_mincho_letter(&mut p, ch, 25., 100., width));
            p.finish().unwrap().compute_tight_bounds().unwrap()
        };
        let a = bounds(1.);
        let b = bounds(0.75);
        assert!(a.top() > 25. && a.bottom() < 125.);
        assert!((a.width() * 0.75 - b.width()).abs() < 0.01);
        assert!((a.height() - b.height()).abs() < 0.01);
    }
}

// The auxiliary Antique kana fill more of the em than Yu Mincho.
// Enlarge the outline around the cell center without changing the pen.
const ANTIQUE_KANA_WIDTH: f32 = 1.05;
const ANTIQUE_KANA_HEIGHT: f32 = 1.065;

fn antique_kana_origin(x: f32, y: f32, pen: f32, em: f32) -> (f32, f32) {
    let inset = em / 120.;
    let middle = pen + em * 0.5;
    (
        x * ANTIQUE_KANA_WIDTH - inset,
        middle + (y - middle) * ANTIQUE_KANA_HEIGHT - inset,
    )
}

#[test]
fn antique_kana_enlargement_is_local_to_each_cell() {
    let (x, y) = antique_kana_origin(-60., 100., 0., 120.);
    let next = antique_kana_origin(-60., 220., 120., 120.);
    assert!(x < -63. && y > 100.);
    assert_eq!(x, next.0);
    assert!((next.1 - y - 120.).abs() < 0.001);
}

fn draw_run(
    face: &Face<'_>,
    line: &str,
    run: &Run,
    layout: &TextGlyphLayout<'_>,
    centers: Option<&HashMap<char, f32>>,
    pen: &mut f32,
    builder: &mut PathBuilder,
) {
    let text = &line[run.start..run.end];
    let (size, orientation, compact) = (run.size, run.orientation, run.compact);
    let mut buffer = UnicodeBuffer::new();
    if run.wide_percent && face.glyph_index('％').is_some() {
        for (index, _) in text.char_indices() {
            buffer.add('％', index as u32);
        }
    } else {
        buffer.push_str(text);
    }
    if orientation == Orientation::Upright {
        buffer.set_direction(Direction::TopToBottom);
    }
    buffer.guess_segment_properties();
    // CSP keeps a fixed pitch for full-width Japanese dialogue. Automatic
    // GPOS kerning in some Mincho faces shortens kana pairs within a line.
    let fixed = run.proportional_rows
        || run.latin_display
        || run.substituted_heading
        || (layout.postscript == Some("MinIWA-Bd-V3")
            && orientation == Orientation::Horizontal
            && text.chars().all(full_width))
        || (layout.balloon
            && matches!(orientation, Orientation::Upright | Orientation::Horizontal)
            && text.chars().all(full_width));
    let features = [rustybuzz::Feature::new(
        rustybuzz::ttf_parser::Tag::from_bytes(if orientation == Orientation::Upright {
            b"vkrn"
        } else {
            b"kern"
        }),
        0,
        ..,
    )];
    let mincho_row = run.heavy_mincho && orientation == Orientation::Horizontal;
    let proportional = [rustybuzz::Feature::new(
        rustybuzz::ttf_parser::Tag::from_bytes(b"palt"),
        1,
        ..,
    )];
    let glyphs = shape(
        face,
        if mincho_row {
            &proportional
        } else if fixed {
            &features
        } else {
            &[]
        },
        buffer,
    );
    let scale = size / face.units_per_em() as f32;
    let frame_width = layout.bounds[2] - layout.bounds[0];
    let terminal_pitch = if mincho_row && text == layout.text && run.tracking == 0. {
        mincho_terminal(text, frame_width, size)
    } else {
        None
    };
    let sound_fit = if mincho_row && text == layout.text && run.tracking == 0. {
        mincho_sound_fit(text, frame_width, size)
    } else {
        None
    };
    let caption_fit = if mincho_row && text == layout.text && run.tracking == 0. {
        sound_fit.or_else(|| mincho_caption_fit(text, frame_width, size))
    } else {
        None
    };
    let tracking = if mincho_row && (terminal_pitch.is_some() || caption_fit.is_some()) {
        0.
    } else if mincho_row && text == line && run.tracking == 0. {
        let measured = glyphs
            .glyph_positions()
            .iter()
            .map(|p| p.x_advance as f32 * scale)
            .sum();
        mincho_tracking(
            text,
            glyphs.len(),
            layout.bounds[2] - layout.bounds[0],
            measured,
            size,
        )
    } else if fixed
        && !layout.vertical
        && run.tracking == 0.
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
    let cap = if orientation == Orientation::DigitPair
        && layout.converted_vertical()
        && text
            .bytes()
            .all(|ch| matches!(ch, b'!' | b'?' | b'0'..=b'9'))
    {
        size * 0.8
    } else {
        cap
    };
    if run.substituted_heading
        && orientation == Orientation::Horizontal
        && run.end == layout.text.len()
        && run.tracking == 0.
        && text.starts_with('　')
    {
        let natural = glyphs
            .glyph_positions()
            .iter()
            .map(|p| p.x_advance as f32 * scale)
            .sum::<f32>();
        // With proportional punctuation and fixed-width Japanese, a
        // substituted title can leave unused room after the closing
        // bracket. Tighten the separator without stretching the digits.
        if layout.font == "HGS重ね角ｺﾞｼｯｸH"
            && run.full_kana
            && !layout.text[..run.start].is_empty()
            && layout.text[..run.start].is_ascii()
            && text.starts_with("　「")
            && text.ends_with('」')
            && *pen + natural + size * 0.5 < layout.bounds[2] - layout.bounds[0]
        {
            *pen -= (size * 2. / 15.).round();
        }
        *pen -= heading_overhang(
            &layout.text[..run.start],
            text,
            *pen + natural - (layout.bounds[2] - layout.bounds[0]),
            size,
        );
    }
    let start = *pen;
    let italic = run.flags & 2 != 0;
    let terminal = if run.terminal_bold
        && run.end == layout.text.len()
        && layout.alignment == TextAlignment::Start
        && !layout.text.contains(['\r', '\n'])
        && wide_mark_group(text, layout.bounds[2] - layout.bounds[0], size, italic)
    {
        terminal_mark_baseline(layout.bounds[3] - layout.bounds[1], start, size, italic).map(
            |baseline| {
                // Tracking before the change of direction shifts the
                // folded cell sideways, not the whole column.
                let offset = run
                    .start
                    .checked_sub(1)
                    .and_then(|i| value_at(layout.tracking_runs, i))
                    .unwrap_or(0.);
                (offset, baseline)
            },
        )
    } else {
        None
    };
    // Inline marks start at the untracked origin. A standalone
    // group instead centers its full tracked advance inside the box.
    let width = if matches!(orientation, Orientation::DigitPair | Orientation::LatinCell) {
        glyphs
            .glyph_positions()
            .iter()
            .map(|p| p.x_advance as f32 * scale)
            .sum::<f32>()
            + if run.start == 0 {
                glyphs.len().saturating_sub(1) as f32 * run.tracking
            } else {
                0.
            }
    } else {
        0.0
    };
    let horizontal_scale = if orientation == Orientation::DigitPair && width > 0. {
        let folded = layout.converted_vertical()
            && (text.bytes().all(|b| matches!(b, b'!' | b'?' | b'0'..=b'9'))
                || folded_capital_pair(layout.font, text, 0));
        let available = if run.seal && text.bytes().all(|b| matches!(b, b'!' | b'?')) {
            // Narrow proportional marks share one upright cell.
            size * 0.192 * text.len() as f32
        } else if folded || (text == layout.text && text.is_ascii()) {
            layout.bounds[2] - layout.bounds[0]
        } else {
            size
        };
        (available / width).clamp(
            if run.seal { 0.25 } else { 0.5 },
            if text == layout.text && !folded {
                1.6
            } else {
                1.
            },
        )
    } else {
        1.
    };
    let kana_gap = if mincho_row {
        mincho_kana_gap(text, tracking).filter(|gap| gap.abs() < size * 0.2)
    } else {
        None
    };
    let gothic_caps = run.latin_display && layout.font == "HGP重ね角ｺﾞｼｯｸH";
    for (glyph, position) in glyphs.glyph_infos().iter().zip(glyphs.glyph_positions()) {
        let cap_metrics = if gothic_caps {
            text.as_bytes()
                .get(glyph.cluster as usize)
                .map(|&ch| gothic_cap_metrics(ch, size))
        } else {
            None
        };
        if *pen > start {
            *pen += if let Some(gap) = kana_gap {
                if text
                    .get(glyph.cluster as usize..)
                    .and_then(|s| s.chars().next())
                    .is_some_and(|ch| ('ぁ'..='ヾ').contains(&ch))
                {
                    gap
                } else {
                    0.
                }
            } else {
                tracking
            };
        }
        let dx = position.x_offset as f32 * scale;
        let dy = -position.y_offset as f32 * scale;
        let advance = if orientation == Orientation::Upright {
            -position.y_advance as f32
        } else {
            position.x_advance as f32
        };
        let (inset, advance_reduction) = if layout.converted_vertical()
            && orientation == Orientation::Upright
        {
            text.get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .map_or((0., 0.), |c| {
                    if run.heavy_gothic_kana && c == '・' {
                        return heavy_dot_spacing(size);
                    }
                    let (inset, trim) = layout_cell_spacing(
                        layout,
                        &text[..glyph.cluster as usize],
                        c,
                        size,
                        run.full_kana,
                        run.heavy_mincho,
                        run.imported_antique,
                    );
                    (
                        inset + mincho_corner_offset(c, size, layout.font, layout.auxiliary_font),
                        trim,
                    )
                })
        } else {
            (0., 0.)
        };
        let (inset, advance_reduction) = if run.proportional_rows && layout.font == "ComicStudio-GA"
        {
            antique_spacing(text.get(glyph.cluster as usize..).unwrap_or_default(), size)
        } else if run.proportional_rows
            && layout.font == "A-OTF 新ゴ Pro H"
            && orientation == Orientation::Horizontal
            && let Some(spacing) =
                ratio_spacing(layout.text, run.start + glyph.cluster as usize, size)
        {
            spacing
        } else if run.substituted_heading
            && orientation == Orientation::Horizontal
            && layout.font == "HGS重ね角ｺﾞｼｯｸH"
            && run.tracking == 0.
            && wide_number_separator(layout.text, run.start + glyph.cluster as usize)
        {
            (0., (size * 2. / 15.).round())
        } else if run.substituted_heading && orientation == Orientation::Horizontal {
            heading_spacing(text.get(glyph.cluster as usize..).unwrap_or_default(), size)
        } else {
            (inset, advance_reduction)
        };
        let (x, y) = match orientation {
            Orientation::Horizontal => (*pen + dx - inset, dy),
            Orientation::Upright => {
                let offset = layout.ruby_pitch.map_or(0., |pitch| (pitch - size) * 0.5);
                (dx, *pen + dy + offset - inset)
            }
            Orientation::Sideways => (-cap * 0.5 - dy, *pen + dx),
            Orientation::LatinCell => (dx - width * 0.5, start + (run.cell_pitch + cap) * 0.5 + dy),
            Orientation::DigitPair => (
                (*pen - start - width * 0.5 + dx) * horizontal_scale,
                // Center the capitals in the 1.11 em folded Latin cell.
                start
                    + (size + cap) * 0.5
                    + dy
                    + if folded_capital_pair(layout.font, text, 0) {
                        size * 0.055
                    } else {
                        0.
                    },
            ),
        };
        let (x, y) = if let Some((offset, baseline)) = terminal {
            (x - offset, baseline + dy)
        } else {
            (x, y)
        };
        let x = if orientation == Orientation::Upright
            && let Some(centers) = centers
            && let Some(ch) = text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
            && let Some(center) = centers.get(&ch)
            && let Some(b) = face.glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
        {
            center * size - (f32::from(b.x_min) + f32::from(b.x_max)) * 0.5 * scale
        } else {
            x
        };
        let y = if compact
            && advance_reduction == 0.
            && orientation == Orientation::Upright
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with('（'))
        {
            y - size * 0.5
        } else {
            y
        };
        // Standalone ruby uses the ink edges, leaving a fixed gap
        // even around small kana with wide vertical side bearings.
        let ink = if layout.tight_ruby && orientation == Orientation::Upright && advance != 0. {
            face.glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
        } else {
            None
        };
        let y = ink.map_or(y, |b| *pen + f32::from(b.y_max) * scale);
        // Tightly spaced punctuation retains a wider stem than the
        // compressed advance suggests. Scale each outline about its own
        // center, leaving the group's centers and pen positions intact.
        let (x, horizontal_scale) =
            if run.seal && orientation == Orientation::DigitPair && horizontal_scale < 0.5 {
                let stem = 0.8;
                (
                    x + (dx - advance * scale * 0.5) * (stem - horizontal_scale),
                    stem,
                )
            } else {
                (x, horizontal_scale)
            };
        let caption_cell = caption_fit.and_then(|ratio| {
            let ch = text.get(glyph.cluster as usize..)?.chars().next()?;
            let pitch = if sound_fit.is_some() {
                mincho_sound_pitch(ch, size)
            } else {
                mincho_caption_pitch(ch, size)
            };
            Some(if pitch < size { pitch * ratio } else { pitch })
        });
        let (x, y, horizontal_scale, glyph_scale) = if let Some(cell) = caption_cell
            && let Some(b) = face.glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
            && b.x_max > b.x_min
        {
            let width = (f32::from(b.x_max) - f32::from(b.x_min)) * scale;
            let sx = ((cell - size * 0.035) / width).min(1.);
            let center = (f32::from(b.x_max) + f32::from(b.x_min)) * scale * 0.5;
            let (bx, by) = sound_fit
                .and_then(|_| text.get(glyph.cluster as usize..)?.chars().next())
                .map_or((0., 0.), |ch| mincho_sound_bearing(ch, size));
            (*pen + cell * 0.5 - sx * center + bx, y + by, sx, scale)
        } else if let Some(pitch) = terminal_pitch
            && let Some(suffix @ ("！！" | "！")) = text.get(glyph.cluster as usize..)
            && let Some(b) = face.glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
            && b.x_max > b.x_min
            && b.y_max > b.y_min
        {
            let center = frame_width - pitch * if suffix == "！！" { 1.5 } else { 0.5 };
            let sx = size * 0.22 / (f32::from(b.x_max) - f32::from(b.x_min));
            let sy = size * 0.76 / (f32::from(b.y_max) - f32::from(b.y_min));
            (
                center - sx * (f32::from(b.x_max) + f32::from(b.x_min)) * 0.5,
                size * 0.08 + sy * f32::from(b.y_min),
                sx / sy,
                sy,
            )
        } else if let Some((center, middle, span, height)) = run
            .mark_face
            .and_then(|face| face.cell(text, glyph.cluster as usize, size))
            .map(|(x, w, h)| (x, start + size * 0.49, w, h))
            .or_else(|| cap_metrics.map(|(w, _)| (*pen + w * 0.5, -size * 0.44, w, size * 0.88)))
            .or_else(|| {
                if run.rodin_substitute && advance > 0. {
                    let ch = text.get(glyph.cluster as usize..)?.chars().next()?;
                    return rodin_small_cell(ch, *pen, size);
                }
                if run.heavy_mincho && orientation == Orientation::Upright && advance > 0. {
                    let ch = text.get(glyph.cluster as usize..)?.chars().next()?;
                    if let Some(cell) = mincho_latin_cell(ch, *pen, size) {
                        return Some(cell);
                    }
                }
                if run.heavy_mincho && run.full_kana && advance_reduction > 0. && advance > 0. {
                    let ch = text.get(glyph.cluster as usize..)?.chars().next()?;
                    return mincho_small_cell(ch, *pen, size, advance_reduction);
                }
                if !run.heavy_gothic_kana || orientation != Orientation::Upright || advance <= 0. {
                    return None;
                }
                let ch = text.get(glyph.cluster as usize..)?.chars().next()?;
                heavy_kana_cell(ch, *pen, size)
            })
            && let Some(b) = face.glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
            && b.x_max > b.x_min
            && b.y_max > b.y_min
        {
            let sx = span / (f32::from(b.x_max) - f32::from(b.x_min));
            let sy = height / (f32::from(b.y_max) - f32::from(b.y_min));
            (
                center - sx * (f32::from(b.x_max) + f32::from(b.x_min)) * 0.5,
                middle + sy * (f32::from(b.y_max) + f32::from(b.y_min)) * 0.5,
                sx / sy,
                sy,
            )
        } else {
            (x, y, horizontal_scale, scale)
        };
        // Keep the advance of the full cell. The substitute has wider
        // strokes, particularly at the terminals and on ellipsis dots.
        let horizontal_seal = run.seal && orientation == Orientation::Horizontal;
        let vertical_seal = run.seal && orientation == Orientation::Upright;
        let enlarged_kana = if vertical_seal && size > layout.font_size && advance > 0. {
            text.get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .and_then(enlarged_seal_kana)
        } else {
            None
        };
        let mincho_column = run.heavy_mincho && orientation == Orientation::Upright;
        let seal_char = if (horizontal_seal
            || run.brush_symbols
            || run.display_mincho
            || vertical_seal
            || run.round_bold_dots
            || mincho_row
            || mincho_column)
            && advance > 0.
        {
            text.get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
        } else {
            None
        };
        let square_kana = run.heavy_gothic_kana
            && advance > 0.
            && text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .is_some_and(|ch| {
                    let origin = if orientation == Orientation::Horizontal {
                        (x + size * run.width_factor * 0.5, y - size * 0.88)
                    } else {
                        (0., *pen)
                    };
                    heavy_gothic_outline(builder, ch, origin, size, run.width_factor)
                });
        let mystery = run.mystery_symbols
            && advance > 0.
            && text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .is_some_and(|ch| mystery_symbol(builder, ch, *pen, size, run.width_factor));
        // Single-column headings have a different ink fit from the
        // more tightly spaced multi-column seal paragraphs.
        let seal_heading =
            vertical_seal && line.len() == layout.text.len() && layout.size_runs.is_empty();
        let (dx, dy, vowel_width) = if vertical_seal
            && !seal_heading
            && !run.seal_katakana
            && layout.size_runs.is_empty()
            && matches!(seal_char, Some('ァ' | 'ー'))
        {
            seal_vowel_ink(line, run.start + glyph.cluster as usize)
        } else {
            (0., 0., 1.)
        };
        let antique_note = orientation == Orientation::Upright
            && run.proportional_bearings
            && advance > 0.
            && antique_kana_bearings(layout.font, layout.auxiliary_font)
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with('♪'));
        if antique_note {
            antique_eighth_note(builder, *pen, size, run.width_factor);
        }
        let mincho_box = run.antique_mincho
            && orientation == Orientation::Upright
            && advance > 0.
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with('自'));
        if mincho_box {
            antique_mincho_box(builder, *pen, size, run.width_factor);
        }
        let fixed_brush = run.fixed_seal
            && advance > 0.
            && text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .is_some_and(|ch| fixed_seal_letter(builder, ch, *pen, size, run.width_factor));
        if run.antique_circle && advance > 0. {
            antique_circle(builder, *pen, size, run.width_factor);
        }
        let brush = run.antique_circle
            || fixed_brush
            || antique_note
            || mincho_box
            || (run.imported_antique
                && layout.auxiliary_font.is_none()
                && orientation == Orientation::Upright
                && run.full_kana
                && advance > 0.
                && text
                    .get(glyph.cluster as usize..)
                    .and_then(|s| s.chars().next())
                    .is_some_and(|ch| {
                        imported_antique_kana(builder, ch, *pen, size, run.width_factor)
                    }))
            || (run.antique_mincho
                && orientation == Orientation::Upright
                && advance > 0.
                && text
                    .get(glyph.cluster as usize..)
                    .and_then(|s| s.chars().next())
                    .is_some_and(|ch| {
                        antique_mincho_letter(builder, ch, *pen, size, run.width_factor)
                    }))
            || (mincho_row
                && seal_char.is_some_and(|ch| {
                    matches!(ch, 'も' | 'う' | 'お' | 'み')
                        && face
                            .glyph_bounding_box(GlyphId(glyph.glyph_id as u16))
                            .is_some_and(|bounds| {
                                mincho_row_kana(
                                    builder,
                                    ch,
                                    if caption_cell.is_some() && ch == 'み' {
                                        // The outline already includes its leading bearing.
                                        *pen - size * 0.08
                                    } else if ch == 'お' {
                                        *pen
                                    } else {
                                        x + f32::from(bounds.x_min) * scale
                                    },
                                    size,
                                )
                            })
                }))
            || (run.display_mincho
                && seal_char.is_some_and(|ch| {
                    display_mincho_symbol(builder, ch, *pen, size, run.width_factor)
                }))
            || (mincho_column
                && seal_char.is_some_and(|ch| {
                    if ch == '配' {
                        mincho_hai(builder, *pen, size, run.width_factor);
                        return true;
                    }
                    mincho_corner(builder, ch, *pen, size, run.width_factor)
                        || mincho_vertical_kana(
                            builder,
                            ch,
                            *pen,
                            size,
                            run.width_factor,
                            run.full_kana,
                        )
                        || mincho_number(builder, ch, *pen, size, run.width_factor)
                }))
            || (horizontal_seal
                && seal_char.is_some_and(|ch| horizontal_seal_kana(builder, ch, x, y, size)))
            || (run.brush_symbols
                && seal_char
                    .is_some_and(|ch| brush_symbol(builder, ch, *pen, size, run.width_factor)))
            || (vertical_seal
                && run.seal_display_column
                && !run.seal_katakana
                && seal_char.is_some_and(|ch| {
                    let Some((dx, dy)) = resized_seal_bearing(ch) else {
                        return false;
                    };
                    let mut outline = PathBuilder::new();
                    if !seal_display_kana(
                        &mut outline,
                        ch,
                        *pen + size * dy,
                        size,
                        run.width_factor,
                    ) {
                        return false;
                    }
                    let Some(path) = outline.finish().and_then(|path| {
                        path.transform(Transform::from_translate(dx * size * run.width_factor, 0.))
                    }) else {
                        return false;
                    };
                    builder.push_path(&path);
                    true
                }))
            || (vertical_seal
                && run.seal_katakana
                && seal_char.is_some_and(|ch| {
                    let mut top = *pen;
                    if ch == 'ス'
                        && line[..run.start + glyph.cluster as usize]
                            .ends_with(|c| matches!(c, '一'..='鿿'))
                    {
                        top += size * 0.04;
                    }
                    if ch == 'ッ' {
                        top +=
                            size * seal_small_tsu_inset(line, run.start + glyph.cluster as usize);
                    }
                    if matches!(ch, 'ラ' | 'デ' | 'ゴ' | 'ガ' | 'キ') {
                        let previous = line
                            .get(..run.start + glyph.cluster as usize)
                            .and_then(|s| s.chars().next_back());
                        if ch == 'ラ' {
                            top += size * seal_ra_inset(previous);
                        } else if ch == 'キ' {
                            if previous.is_some() {
                                top -= size * 0.045;
                            }
                        } else if matches!(previous, Some('一'..='鿿')) {
                            // Leave room below a full-height kanji for the
                            // voiced marks without moving the next cell.
                            top += size * 0.1;
                        }
                    }
                    seal_display_kana(builder, ch, top, size, run.width_factor)
                }))
            || (vertical_seal
                && !seal_heading
                && !run.seal_katakana
                // Whole-column overrides change the em, not the stroke style.
                && seal_char.is_some_and(|ch| {
                    let previous = line.get(..run.start + glyph.cluster as usize).and_then(|s| s.chars().next_back());
                    let inset = if ch == 'を' {
                        let next = line.get(run.start + glyph.cluster as usize + ch.len_utf8()..)
                            .and_then(|s| s.chars().next());
                        seal_particle_inset(previous, next)
                    } else if ch == '誠' {
                        seal_speech_inset(&line[..run.start + glyph.cluster as usize])
                    } else {
                        seal_paragraph_inset(ch, previous)
                    };
                    let top = *pen + size * inset;
                    seal_paragraph_letter(builder, ch, top, size, run.width_factor)
                }))
            || (seal_heading
                && seal_char.is_some_and(|ch| {
                    seal_brush_kana(builder, ch, *pen, size, run.width_factor)
                        || seal_round_letter(builder, ch, *pen, size, run.width_factor)
                }));
        let ellipsis = !brush && seal_char == Some('…');
        let (x, y, ink_scale) = if ellipsis {
            if mincho_row || mincho_column {
                mincho_ellipsis(builder, *pen, size, mincho_column);
            } else if vertical_seal {
                let inset = if run.seal_katakana {
                    seal_display_dot_inset(line, run.start + glyph.cluster as usize)
                } else {
                    0.
                };
                vertical_ellipsis(builder, *pen + size * inset, size, size / 15.);
            } else if run.round_bold_dots {
                // The bold vertical form has round dots even when the
                // regular substitute supplies a row of square outlines.
                vertical_ellipsis(builder, *pen, size, size * 0.08);
            } else {
                seal_ellipsis(builder, x * run.width_factor, y, size);
            }
            (x, y, glyph_scale)
        } else if let Some((inset, _)) = enlarged_kana {
            (x, y - size * inset, glyph_scale)
        } else if dy != 0. {
            (x * vowel_width + size * dx, y + size * dy, glyph_scale)
        } else if vertical_seal && seal_char.is_some_and(seal_small_vowel) {
            let factor = 0.8;
            (x * factor, *pen + (y - *pen) * factor, glyph_scale * factor)
        } else if horizontal_seal {
            let shrink = 0.05;
            (
                x + shrink * size * 0.5,
                y - shrink * size * 0.38,
                scale * (1. - shrink),
            )
        } else {
            (x, y, glyph_scale)
        };
        let enlarged_marks = run.seal
            && size > layout.font_size
            && orientation == Orientation::DigitPair
            && matches!(text, "!!!" | "!!!!");
        let (y, ink_scale, horizontal_scale) = if enlarged_marks {
            // The taller fallback stems need less descent in a folded cell.
            (
                start + (y - start) * 0.9 + size * 0.01,
                ink_scale * 0.9,
                horizontal_scale / 0.9,
            )
        } else if vertical_seal
            && run.seal_katakana
            && let Some(ch) = seal_char
        {
            let (factor, shift) = match ch {
                '一'..='鿿' => (0.9, 0.08),
                'ァ'..='ヺ' => (0.91, -0.025),
                _ => (1., 0.),
            };
            (
                *pen + (y - *pen) * factor + size * shift,
                ink_scale * factor,
                horizontal_scale / factor,
            )
        } else if vertical_seal
            && !seal_heading
            && layout.size_runs.is_empty()
            && let Some(ch) = seal_char
        {
            let previous = line
                .get(..run.start + glyph.cluster as usize)
                .and_then(|s| s.chars().next_back());
            let (factor, shift) = seal_paragraph_ink(ch, previous);
            (
                *pen + (y - *pen) * factor + size * shift,
                ink_scale * factor,
                horizontal_scale / factor,
            )
        } else if vertical_seal
            && !layout.size_runs.is_empty()
            && let Some(ch) = seal_char
            && enlarged_kana.is_none()
        {
            let initial_kana = run.start == 0 && text.starts_with(|c| matches!(c, 'ァ'..='ヺ'));
            let (factor, shift) = seal_column_ink(ch, initial_kana, size > layout.font_size);
            (
                *pen + (y - *pen) * factor + size * shift,
                ink_scale * factor,
                horizontal_scale / factor,
            )
        } else if run.seal
            && layout.vertical
            && let Some((factor, shift)) =
                seal_heading_ink(layout.text, run.start + glyph.cluster as usize)
        {
            let origin = if vertical_seal { *pen } else { start };
            (
                origin + (y - origin) * factor + size * shift,
                ink_scale * factor,
                horizontal_scale / factor,
            )
        } else {
            (y, ink_scale, horizontal_scale)
        };
        let (x, y, ink_scale, horizontal_scale) = if run.display_mincho
            && orientation == Orientation::Upright
            && let Some((width, height, dx, dy)) = seal_char.and_then(display_mincho_ink)
        {
            let center = *pen + size * 0.5;
            (
                x * width + dx * size,
                center + (y - center) * height + dy * size,
                ink_scale * height,
                horizontal_scale * width / height,
            )
        } else if run.antique_mincho
            && orientation == Orientation::Upright
            && text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
                .is_some_and(|ch| matches!(ch, 'ぁ'..='ん' | 'ァ'..='ヺ'))
        {
            let (x, y) = antique_kana_origin(x, y, *pen, size);
            (
                x,
                y,
                ink_scale * ANTIQUE_KANA_HEIGHT,
                horizontal_scale * ANTIQUE_KANA_WIDTH / ANTIQUE_KANA_HEIGHT,
            )
        } else {
            (x, y, ink_scale, horizontal_scale)
        };
        let mut outline = Outline {
            builder,
            x,
            y,
            scale: ink_scale,
            horizontal_scale: horizontal_scale * run.width_factor * vowel_width,
            sideways: orientation == Orientation::Sideways,
            italic: run.flags & 2 != 0 && !face.is_italic(),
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
            // Stretch around the column center, including the glyph's
            // horizontal bearing, without changing the vertical pen.
            outline.x = (x + delta as f32) * run.width_factor;
            if !ellipsis && !brush && !mystery && !square_kana {
                face.outline_glyph(GlyphId(glyph.glyph_id as u16), &mut outline);
            }
        }
        let ascii_space = orientation == Orientation::Upright
            && text.as_bytes().get(glyph.cluster as usize) == Some(&b' ');
        *pen += if let Some(cell) = caption_cell {
            cell
        } else if let Some((_, pitch)) = cap_metrics {
            pitch
        } else if let Some(b) = ink {
            (f32::from(b.y_max) - f32::from(b.y_min)) * scale + (size / 8.).round() + 0.5
        } else if orientation == Orientation::Upright
            && let Some(pitch) = layout.ruby_pitch
        {
            if advance == 0. { 0. } else { pitch }
        } else if ascii_space
            && let Some(space) = converted_space_advance(layout, run.imported_antique, size)
        {
            space
        } else if orientation == Orientation::Upright && run.cell_pitch > 0. && advance > 0. {
            run.cell_pitch
        } else if run.latin_display
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with('　'))
        {
            // A wide space in this display face advances two thirds of
            // an em, even if the glyph comes from a Japanese fallback.
            (size * 2. / 3.).floor()
        } else if run.proportional_rows {
            (advance * scale).round()
        } else if ascii_space {
            size * 0.25
        } else {
            advance * scale
        } + run.tracking;
        if (run.antique_circle || run.wide_percent) && advance > 0. {
            *pen += (size * 0.12).round();
        }
        *pen -= advance_reduction;
        if run.seal
            && orientation == Orientation::Upright
            && advance != 0.
            && let Some(ch) = text
                .get(glyph.cluster as usize..)
                .and_then(|s| s.chars().next())
        {
            let trim = if !seal_heading && (layout.size_runs.is_empty() || run.seal_katakana) {
                let next = line
                    .get(run.start + glyph.cluster as usize + ch.len_utf8()..)
                    .and_then(|s| s.chars().next());
                if run.seal_katakana {
                    let previous = line
                        .get(..run.start + glyph.cluster as usize)
                        .and_then(|s| s.chars().next_back());
                    1. - seal_column_pitch(previous, ch, next)
                } else {
                    seal_paragraph_trim(ch, next)
                }
            } else {
                enlarged_kana.map_or_else(|| seal_advance_reduction(ch), |(_, trim)| trim)
            };
            *pen -= size * trim;
        }
        if compact
            && advance_reduction == 0.
            && text
                .get(glyph.cluster as usize..)
                .is_some_and(|s| s.starts_with(['、', '。', '（', '）']))
        {
            *pen -= size * 0.5;
        }
    }
    if orientation == Orientation::DigitPair {
        *pen = start + size;
    } else if orientation == Orientation::LatinCell {
        *pen = start + run.cell_pitch;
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
