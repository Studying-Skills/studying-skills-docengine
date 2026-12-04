//! Paragraph layout: inline content → lines of positioned fragments.
//!
//! Text is cut at line-break opportunities (UAX #14) and at changes of formatting or font; every piece is shaped on
//! its own. Painters place each piece separately, so widths agree with the browser to a fraction of a pixel (a line
//! shaped as one string does not: browsers kern around spaces differently). Lines are filled greedily, as Word does.

use std::borrow::Cow;
use std::collections::VecDeque;

use sfdoc_fonts::{FontId, FontSet, Glyph, Shaper};
use sfdoc_model::{Align, AtomKind, Color, Inline, ParaBorders, Paragraph, TabAlign, TabLeader, utf16_len};

use crate::display::PlacedGlyph;
use crate::hyphen::Exceptions;
use crate::style::{ParaStyle, RunStyle, SCRIPT_SCALE, SMALL_CAPS_SCALE, SUP_RISE, TAB, run_style};

/// One shaper per loaded font, made once per layout pass.
pub struct Shapers<'a> {
    fonts: &'a FontSet,
    shapers: Vec<Option<Shaper<'a>>>,
}

impl<'a> Shapers<'a> {
    #[expect(clippy::cast_possible_truncation, reason = "the font count stays far below u32::MAX")]
    pub fn new(fonts: &'a FontSet) -> Self {
        let shapers = (0..fonts.len() as u32).map(|i| fonts.get(FontId(i)).and_then(|f| f.shaper().ok())).collect();
        Self { fonts, shapers }
    }
    pub fn fonts(&self) -> &'a FontSet {
        self.fonts
    }
    fn get(&self, id: FontId) -> Option<&Shaper<'a>> {
        self.shapers.get(id.0 as usize).and_then(Option::as_ref)
    }
}

/// A drawn piece of a line. Offsets `from..to` are UTF-16 units from the start of the paragraph's content.
#[derive(Clone, Debug, PartialEq)]
pub struct Frag {
    /// Left edge, from the left edge of the paragraph's box.
    pub x: f32,
    /// Distance to the next fragment's left edge, trailing spaces included.
    pub advance: f32,
    pub from: u32,
    pub to: u32,
    /// Caret offset from `x` for every position `from..=to`.
    pub carets: Vec<f32>,
    /// Extent above and below the line's baseline.
    pub ascent: f32,
    pub descent: f32,
    pub kind: FragKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FragKind {
    Text(TextFrag),
    /// An object sized outside the engine: its box sits on the baseline, `depth` below it.
    Atom {
        kind: AtomKind,
        width: f32,
        height: f32,
        depth: f32,
        data: Option<String>,
    },
    /// Takes positions and width but draws nothing: a tab or the end of a line.
    Space,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextFrag {
    pub font: FontId,
    pub size: f32,
    pub rise: f32,
    pub color: Color,
    pub background: Option<Color>,
    pub underline: bool,
    pub double_underline: bool,
    pub strike: bool,
    /// Points added after every character; the glyphs are already placed with it.
    pub letter_spacing: f32,
    pub link: Option<String>,
    pub glyphs: Vec<PlacedGlyph>,
    pub text: String,
    /// Width of the visible part (trailing spaces excluded).
    pub ink_width: f32,
}

/// The part of a paragraph's border box this line paints: its horizontal extent and the sides that pass by it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    /// Left edge from the left edge of the paragraph's box, and the width.
    pub x: f32,
    pub width: f32,
    /// `top` is set on the first line only, `bottom` on the last.
    pub sides: ParaBorders,
    pub shading: Option<Color>,
}

/// The distance of the left and right border lines from the text.
const FRAME_PAD: f32 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Top of the line box from the top of the paragraph.
    pub top: f32,
    pub height: f32,
    /// Baseline from the top of the line box.
    pub baseline: f32,
    /// Extent of the content below the baseline (the caret spans `baseline + descent`).
    pub descent: f32,
    pub frags: Vec<Frag>,
    pub from: u32,
    pub to: u32,
    /// Left edge of the text and its width (trailing spaces excluded), from the paragraph box's left edge.
    pub x: f32,
    pub width: f32,
    /// The line ends its paragraph or ends with a forced break (such lines are never justified).
    pub hard: bool,
    /// The line ends its paragraph.
    pub para_end: bool,
    /// Borders and shading of the paragraph, if it has any.
    pub frame: Option<Frame>,
    /// Hash of what the line looks like (not of where it is or which positions it holds): page fingerprints are
    /// made of these, so an unchanged line is hashed once, not on every keystroke.
    pub look: u64,
}

/// See [`Line::look`].
fn look_of(height: f32, baseline: f32, descent: f32, frags: &[Frag], frame: Option<&Frame>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for v in [height, baseline, descent] {
        v.to_bits().hash(&mut h);
    }
    frags.len().hash(&mut h);
    if let Some(f) = frame {
        f.x.to_bits().hash(&mut h);
        f.width.to_bits().hash(&mut h);
        f.sides.hash(&mut h);
        f.shading.hash(&mut h);
    }
    for f in frags {
        f.x.to_bits().hash(&mut h);
        f.advance.to_bits().hash(&mut h);
        match &f.kind {
            FragKind::Text(t) => {
                0u8.hash(&mut h);
                t.text.hash(&mut h);
                t.font.0.hash(&mut h);
                t.size.to_bits().hash(&mut h);
                t.rise.to_bits().hash(&mut h);
                t.color.hash(&mut h);
                t.background.hash(&mut h);
                (t.underline, t.double_underline, t.strike).hash(&mut h);
                t.letter_spacing.to_bits().hash(&mut h);
                t.link.hash(&mut h);
            }
            FragKind::Atom { kind, width, height, depth, data } => {
                1u8.hash(&mut h);
                (*kind as u8).hash(&mut h);
                for v in [width, height, depth] {
                    v.to_bits().hash(&mut h);
                }
                data.hash(&mut h);
            }
            FragKind::Space => 2u8.hash(&mut h),
        }
    }
    h.finish()
}

pub struct ParaInput<'a> {
    pub para: &'a Paragraph,
    pub style: &'a ParaStyle,
    /// Width of the paragraph's box.
    pub width: f32,
    /// List marker hanging to the left of the first line, and its left edge.
    pub marker: Option<(&'a str, f32)>,
    /// Number of footnotes before this paragraph: its first footnote mark is `footnote_base + 1`.
    pub footnote_base: u32,
    /// A picture stands beside the paragraph's first lines.
    pub narrow: Option<Narrow>,
    /// Break words at the ends of lines, with the document's own break points for the words it lists.
    pub hyphenate: Option<&'a Exceptions>,
}

/// Lines beside a picture. Those whose top is above `until` and which reach below `from` (both from the paragraph's
/// top) either are shorter by `inset`, on the right or on the left, or leave a `hole` free in their middle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Narrow {
    pub right: bool,
    pub inset: f32,
    pub from: f32,
    pub until: f32,
    /// Left and right edge, from the paragraph's left edge, of what the text goes around on both sides.
    pub hole: Option<(f32, f32)>,
}

/// A part of a line text may fill: its left edge and width.
#[derive(Clone, Copy)]
struct Slot {
    left: f32,
    room: f32,
}

/// Text is not set into a gap narrower than this beside a picture.
const MIN_SLOT: f32 = 36.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Brk {
    No,
    Allowed,
    Mandatory,
}

enum UnitKind {
    Text {
        style: usize,
        font: FontId,
        glyphs: Vec<PlacedGlyph>,
        text: String,
    },
    /// A tab in text of the given style; `leader` is what the stop it reaches fills it with.
    Tab {
        style: usize,
        leader: TabLeader,
    },
    Newline,
    Atom(usize),
}

/// The least space between a list marker and the left edge of the item's text.
const MARKER_GAP: f32 = 2.0;

/// How much of their width the spaces of a justified line may give up so that one more word fits.
const SHRINK: f32 = 0.25;

/// What the trailing spaces of a unit may give up. Counted per space in whole twentieths of a point, rounded
/// down - that is how LibreOffice does it when it follows Word's rule, and with it 99 % of 975 justified lines
/// of the comparison corpus break where LibreOffice breaks them.
fn squeeze_of(u: &Unit) -> f32 {
    if u.trail_spaces == 0 {
        return 0.0;
    }
    let one = u.trail / u.trail_spaces as f32;
    (one * 20.0 * SHRINK).floor() / 20.0 * u.trail_spaces as f32
}

/// An unbreakable piece of the paragraph before it is put on a line.
struct Unit {
    kind: UnitKind,
    from: u32,
    len: u32,
    width: f32,
    /// Width and count of trailing spaces (they hang past the right edge and stretch when justifying).
    trail: f32,
    trail_spaces: u32,
    carets: Vec<f32>,
    ascent: f32,
    descent: f32,
    line_h: f32,
    brk: Brk,
}

/// The capital of a letter, when it is one character that takes as many positions: `ß` stays as it is, so that
/// positions in the paragraph keep matching the drawn text.
fn capital(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) if u.len_utf16() == c.len_utf16() => u,
        _ => c,
    }
}

fn is_joiner(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36F}' | '\u{FE00}'..='\u{FE0F}' | '\u{200D}' | '\u{200C}')
}

/// Caret x for every UTF-16 boundary of `text`, from the glyphs' clusters. Characters sharing a cluster (a ligature,
/// a letter with a combining mark) divide its width evenly.
/// `spacing` is added after every cluster (letter spacing).
fn carets(text: &str, glyphs: &[Glyph], k: f32, spacing: f32) -> (Vec<f32>, Vec<PlacedGlyph>, f32) {
    let mut placed = Vec::with_capacity(glyphs.len());
    let mut clusters: Vec<(usize, f32)> = Vec::new();
    let mut pen = 0.0f32;
    for g in glyphs {
        if clusters.last().is_none_or(|c| c.0 != g.cluster as usize) {
            if !clusters.is_empty() {
                pen += spacing;
            }
            clusters.push((g.cluster as usize, pen));
        }
        placed.push(PlacedGlyph { id: g.id, cluster: g.cluster, x: pen + g.x_offset * k, y: -g.y_offset * k });
        pen += g.x_advance * k;
    }
    if !clusters.is_empty() {
        pen += spacing;
    }
    clusters.sort_by_key(|c| c.0);
    clusters.push((text.len(), pen));
    let mut out = Vec::with_capacity(text.len() + 1);
    let mut ci = 0;
    for (b, c) in text.char_indices() {
        while clusters.get(ci + 1).is_some_and(|n| n.0 <= b) {
            ci += 1;
        }
        let (b0, x0) = clusters.get(ci).copied().unwrap_or((0, 0.0));
        let (b1, x1) = clusters.get(ci + 1).copied().unwrap_or((text.len(), pen));
        let inside = text.get(b0..b1).unwrap_or("");
        let n = inside.chars().count().max(1) as f32;
        let j = text.get(b0..b).map_or(0, |s| s.chars().count()) as f32;
        let x = x0 + (x1 - x0) * j / n;
        for _ in 0..c.len_utf16() {
            out.push(x);
        }
    }
    out.push(pen);
    (out, placed, pen)
}

struct Builder<'a, 'f> {
    sh: &'a Shapers<'f>,
    styles: Vec<RunStyle>,
    atoms: Vec<&'a sfdoc_model::Atom>,
}

impl Builder<'_, '_> {
    fn text_unit(&self, text: &str, style: usize, font: FontId, from: u32, brk: Brk) -> Option<Unit> {
        let st = self.styles.get(style)?;
        let f = self.sh.fonts.get(font)?;
        let m = f.metrics();
        let k = st.size / m.units_per_em;
        let shown: Cow<'_, str> =
            if st.caps { Cow::Owned(text.chars().map(capital).collect()) } else { Cow::Borrowed(text) };
        let text = shown.as_ref();
        let glyphs = self.sh.get(font)?.shape_with(text, st.letter_spacing == 0.0);
        let (carets, placed, width) = carets(text, &glyphs, k, st.letter_spacing);
        let tall = st.line_size / m.units_per_em;
        let trimmed = text.trim_end_matches(' ');
        #[expect(clippy::cast_possible_truncation, reason = "the spaces trailing one text unit are far below u32::MAX")]
        let trail_spaces = (text.len() - trimmed.len()) as u32;
        let trail = width - carets.get(utf16_len(trimmed) as usize).copied().unwrap_or(width);
        Some(Unit {
            kind: UnitKind::Text { style, font, glyphs: placed, text: text.to_owned() },
            from,
            len: utf16_len(text),
            width,
            trail,
            trail_spaces,
            carets,
            ascent: m.ascent * tall + st.rise,
            descent: m.descent * tall - st.rise,
            line_h: m.line_height(st.line_size),
            brk,
        })
    }

    /// Cut a text slice wherever the font that has the next character changes, and shape the parts.
    fn text_units(&self, text: &str, style: usize, mut from: u32, brk: Brk, out: &mut VecDeque<Unit>) -> Option<()> {
        let st = self.styles.get(style)?;
        let fonts = self.sh.fonts;
        let primary = fonts.get(st.font)?;
        // The style of the reduced capitals, which stands right after the style of the run.
        let reduced = st.small_caps.then_some(style + 1);
        let pick = |c: char| {
            let small = reduced.filter(|_| c.is_lowercase() && capital(c) != c);
            let drawn = if st.caps || small.is_some() { capital(c) } else { c };
            let font = if drawn.is_whitespace() || drawn.is_control() || primary.covers(drawn) {
                st.font
            } else {
                fonts.fallback_for(drawn, st.bold, st.italic).unwrap_or(st.font)
            };
            (small.unwrap_or(style), font)
        };
        let mut start = 0;
        let mut current: Option<(usize, FontId)> = None;
        for (b, c) in text.char_indices() {
            let next = if is_joiner(c) { current.unwrap_or((style, st.font)) } else { pick(c) };
            if let Some((s, f)) = current
                && (s, f) != next
            {
                let part = text.get(start..b)?;
                out.push_back(self.text_unit(part, s, f, from, Brk::No)?);
                from += utf16_len(part);
                start = b;
            }
            current = Some(next);
        }
        let part = text.get(start..)?;
        if !part.is_empty() {
            let (s, f) = current.unwrap_or((style, st.font));
            out.push_back(self.text_unit(part, s, f, from, brk)?);
        }
        Some(())
    }

    /// The unit cut at the last syllable boundary whose first part, with a hyphen, is not wider than `room`.
    /// The hyphen is drawn but holds no position: the caret at the end of the line stands before it.
    fn hyphenated(&self, u: &Unit, room: f32, exceptions: &Exceptions) -> Option<(Unit, Unit)> {
        let UnitKind::Text { style, font, text, .. } = &u.kind else { return None };
        // The word inside the unit: quotes and brackets may stand before it, punctuation and spaces after.
        let word_of = |is_part: fn(char) -> bool| -> Option<(usize, &str)> {
            let start = text.char_indices().find(|c| is_part(c.1))?.0;
            let word = text.get(start..)?;
            let len = word.char_indices().find(|c| !is_part(c.1)).map_or(word.len(), |c| c.0);
            Some((start, word.get(..len)?))
        };
        // A word the document lists is broken where the list says; any other by the syllable rules.
        let listed = if exceptions.is_empty() {
            None
        } else {
            word_of(crate::hyphen::is_exception_char).and_then(|(start, word)| Some((start, exceptions.points(word)?)))
        };
        let (start, points) = match listed {
            Some(found) => found,
            None => {
                let (start, word) = word_of(crate::hyphen::is_word_char)?;
                (start, crate::hyphen::points(word))
            }
        };
        for cut in points.into_iter().rev() {
            let (head, tail) = (text.get(..start + cut)?, text.get(start + cut..)?);
            let mut first = self.text_unit(&format!("{head}-"), *style, *font, u.from, Brk::Allowed)?;
            if first.width > room {
                continue;
            }
            first.len = utf16_len(head);
            first.carets.truncate(first.len as usize + 1);
            let second = self.text_unit(tail, *style, *font, u.from + first.len, u.brk)?;
            return Some((first, second));
        }
        None
    }

    /// The characters a tab of `width` is filled with, in the style of the tab; `None` when it has no leader or is
    /// too narrow for one.
    fn leader(&self, st: &RunStyle, leader: TabLeader, width: f32) -> Option<TextFrag> {
        let c = match leader {
            TabLeader::None => return None,
            TabLeader::Dot => ".",
            TabLeader::Hyphen => "-",
            TabLeader::Underscore => "_",
        };
        let shaper = self.sh.get(st.font)?;
        let k = st.size / self.sh.fonts.get(st.font)?.metrics().units_per_em;
        let one = shaper.shape(c).iter().map(|g| g.x_advance).sum::<f32>() * k;
        if one <= 0.0 {
            return None;
        }
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=MAX_LEADER")]
        let n = (width / one).floor().clamp(0.0, MAX_LEADER) as usize;
        if n == 0 {
            return None;
        }
        let text = c.repeat(n);
        let (_, glyphs, ink_width) = carets(&text, &shaper.shape(&text), k, 0.0);
        Some(TextFrag {
            font: st.font,
            size: st.size,
            rise: st.rise,
            color: st.color,
            background: st.background,
            underline: false,
            double_underline: false,
            strike: false,
            link: None,
            glyphs,
            text,
            ink_width,
            letter_spacing: 0.0,
        })
    }

    fn fixed_unit(kind: UnitKind, from: u32, width: f32, ascent: f32, descent: f32, brk: Brk) -> Unit {
        Unit {
            kind,
            from,
            len: 1,
            width,
            trail: 0.0,
            trail_spaces: 0,
            carets: vec![0.0, width],
            ascent,
            descent,
            line_h: 0.0,
            brk,
        }
    }
}

/// Most characters in one tab leader, as in the contents: far longer than any page is wide.
const MAX_LEADER: f32 = 2000.0;

/// The width of what follows a tab up to the next tab or line end; for a decimal stop, up to its first point or comma.
fn tabbed_width<'u>(after: impl Iterator<Item = &'u Unit>, decimal: bool) -> f32 {
    let (mut width, mut trail) = (0.0f32, 0.0f32);
    for u in after {
        if matches!(u.kind, UnitKind::Tab { .. } | UnitKind::Newline) {
            break;
        }
        if decimal
            && let UnitKind::Text { text, .. } = &u.kind
            && let Some(at) = text.find(['.', ','])
        {
            let before = text.get(..at).map_or(0, utf16_len);
            return width + u.carets.get(before as usize).copied().unwrap_or(u.width);
        }
        width += u.width;
        trail = u.trail;
        if u.brk == Brk::Mandatory {
            break;
        }
    }
    width - trail
}

/// Metrics of the paragraph's own font: an empty line is as tall as a line of text.
fn base_metrics(style: &ParaStyle, fonts: &FontSet) -> Option<(f32, f32, f32)> {
    let id = fonts.resolve(Some(&style.text.family), style.text.bold, style.text.italic)?.id;
    let m = fonts.get(id)?.metrics();
    let k = style.text.size / m.units_per_em;
    Some((m.ascent * k, m.descent * k, m.line_height(style.text.size)))
}

/// Lay a paragraph out into lines. `None` only when no fonts are loaded.
/// An object wider than the paragraph is scaled down to its width: it would otherwise stick out of the page or of
/// its table cell. Returns the factor.
fn atom_scale(a: &sfdoc_model::Atom, inp: &ParaInput<'_>) -> f32 {
    let room = (inp.width - inp.style.left - inp.style.right - inp.style.first.max(0.0)).max(1.0);
    if a.width > room { room / a.width } else { 1.0 }
}

pub fn layout_paragraph(inp: &ParaInput<'_>, sh: &Shapers<'_>) -> Option<Vec<Line>> {
    layout_impl(inp, sh, None)
}

/// Widths the paragraph's text asks for, indents included: all on one line, and with every allowed break taken
/// (the widest piece that cannot be broken). Table columns are sized from these.
pub fn paragraph_widths(para: &Paragraph, style: &ParaStyle, sh: &Shapers<'_>) -> Option<(f32, f32)> {
    let inp = ParaInput { para, style, width: 1.0e6, marker: None, footnote_base: 0, narrow: None, hyphenate: None };
    let mut min = 0.0f32;
    let lines = layout_impl(&inp, sh, Some(&mut min))?;
    let indent = style.left + style.right + style.first.max(0.0);
    // Forced breaks make several lines even in unlimited width: the widest one counts.
    Some((indent + lines.iter().map(|l| l.width).fold(0.0, f32::max), indent + min))
}

fn layout_impl(inp: &ParaInput<'_>, sh: &Shapers<'_>, min_content: Option<&mut f32>) -> Option<Vec<Line>> {
    let fonts = sh.fonts;
    let style = inp.style;
    let base = base_metrics(style, fonts)?;
    let mut b = Builder { sh, styles: Vec::new(), atoms: Vec::new() };

    // 1. The analysis string: the paragraph's text with one stand-in character per atom, so that its UTF-16 offsets
    //    are the paragraph's content offsets.
    enum Span {
        Text { style: usize },
        Atom { index: usize },
    }
    let mut s = String::new();
    let mut spans: Vec<(usize, usize, Span)> = Vec::new();
    let mut footnotes = inp.footnote_base;
    let mut footnote_numbers = Vec::new();
    for inline in &inp.para.inlines {
        let start = s.len();
        match inline {
            Inline::Text(t) => {
                if t.text.is_empty() {
                    continue;
                }
                let run = run_style(&t.marks, &style.text, fonts)?;
                let index = b.styles.len();
                let reduced = run.small_caps.then(|| RunStyle {
                    size: run.size * SMALL_CAPS_SCALE,
                    caps: true,
                    small_caps: false,
                    ..run.clone()
                });
                b.styles.push(run);
                b.styles.extend(reduced);
                s.push_str(&t.text);
                spans.push((start, s.len(), Span::Text { style: index }));
            }
            Inline::Atom(a) => {
                // A forced break is a newline for the break algorithm; any other atom behaves like a letter, so it
                // is not torn from the word or the punctuation it touches.
                s.push(if a.kind == AtomKind::Break { '\n' } else { 'A' });
                if a.kind == AtomKind::Footnote {
                    footnotes += 1;
                    footnote_numbers.push((b.atoms.len(), footnotes));
                }
                b.atoms.push(a);
                spans.push((start, s.len(), Span::Atom { index: b.atoms.len() - 1 }));
            }
        }
    }

    // 2. Break opportunities by byte offset.
    let mut opps: Vec<(usize, bool)> = unicode_linebreak::linebreaks(&s)
        .map(|(i, o)| (i, o == unicode_linebreak::BreakOpportunity::Mandatory))
        .collect();
    opps.sort_unstable();
    let brk_at = |i: usize| match opps.binary_search_by_key(&i, |o| o.0) {
        Ok(k) => match opps.get(k) {
            Some((_, true)) => Brk::Mandatory,
            _ => Brk::Allowed,
        },
        Err(_) => Brk::No,
    };

    // 3. Units.
    let mut units: VecDeque<Unit> = VecDeque::new();
    let mut pos16 = 0u32;
    // Superscript style for footnote marks, made on first use.
    let mut footnote_style: Option<usize> = None;
    for (start, end, span) in &spans {
        match span {
            Span::Atom { index } => {
                let Some(a) = b.atoms.get(*index).copied() else { continue };
                let brk = brk_at(*end);
                let unit = match a.kind {
                    AtomKind::Break => Builder::fixed_unit(UnitKind::Newline, pos16, 0.0, 0.0, 0.0, Brk::Mandatory),
                    AtomKind::Footnote => {
                        let st = match footnote_style {
                            Some(i) => i,
                            None => {
                                let mut st = run_style(&sfdoc_model::Marks::default(), &style.text, fonts)?;
                                st.rise = st.size * SUP_RISE;
                                st.size *= SCRIPT_SCALE;
                                st.line_size = st.size;
                                b.styles.push(st);
                                footnote_style = Some(b.styles.len() - 1);
                                b.styles.len() - 1
                            }
                        };
                        let n = footnote_numbers.iter().find(|f| f.0 == *index).map_or(0, |f| f.1);
                        let font = b.styles.get(st)?.font;
                        let mut u = b.text_unit(&n.to_string(), st, font, pos16, brk)?;
                        // The mark is one position however many digits it shows.
                        u.len = 1;
                        u.carets = vec![0.0, u.width];
                        u
                    }
                    _ => {
                        let k = atom_scale(a, inp);
                        Builder::fixed_unit(
                            UnitKind::Atom(*index),
                            pos16,
                            a.width * k,
                            (a.height - a.depth).max(0.0) * k,
                            a.depth.max(0.0) * k,
                            brk,
                        )
                    }
                };
                units.push_back(unit);
                pos16 += 1;
            }
            Span::Text { style: st } => {
                let text = s.get(*start..*end)?;
                let mut piece = 0usize;
                let flush = |from_b: usize, to_b: usize, pos16: &mut u32, units: &mut VecDeque<Unit>| -> Option<()> {
                    if to_b > from_b {
                        let part = text.get(from_b..to_b)?;
                        b.text_units(part, *st, *pos16, brk_at(start + to_b), units)?;
                        *pos16 += utf16_len(part);
                    }
                    Some(())
                };
                for (i, c) in text.char_indices() {
                    let abs = start + i;
                    if c == '\t' || c == '\n' {
                        flush(piece, i, &mut pos16, &mut units)?;
                        let kind = if c == '\t' {
                            UnitKind::Tab { style: *st, leader: TabLeader::None }
                        } else {
                            UnitKind::Newline
                        };
                        let brk = if c == '\n' { Brk::Mandatory } else { brk_at(abs + 1) };
                        units.push_back(Builder::fixed_unit(kind, pos16, 0.0, 0.0, 0.0, brk));
                        pos16 += 1;
                        piece = i + 1;
                    } else if i > piece && brk_at(abs) != Brk::No {
                        flush(piece, i, &mut pos16, &mut units)?;
                        piece = i;
                    }
                }
                flush(piece, text.len(), &mut pos16, &mut units)?;
            }
        }
    }

    if let Some(min) = min_content {
        // Units glued to the next one (no break allowed between them) count together.
        let mut run = 0.0f32;
        for u in &units {
            run += u.width;
            if u.brk != Brk::No {
                *min = min.max(run - u.trail);
                run = 0.0;
            }
        }
        *min = min.max(run);
    }

    // 4. Fill lines greedily.
    let mut lines: Vec<Line> = Vec::new();
    let mut y = 0.0f32;
    // A picture beside the line takes its share of the width, on its side, or splits the line in two.
    let line_h = base.2 * style.line_mult;
    let beside = |y: f32| inp.narrow.filter(|n| y < n.until - 0.01 && y + line_h > n.from + 0.01);
    let slots = |first: bool, y: f32| -> (Slot, Option<Slot>) {
        let near = beside(y);
        let inset = |right: bool| match near {
            Some(n) if n.hole.is_none() && n.right == right => n.inset,
            _ => 0.0,
        };
        let left = style.left + if first { style.first } else { 0.0 } + inset(false);
        let end = inp.width - style.right - inset(true);
        let whole = Slot { left, room: (end - left).max(1.0) };
        let Some((from, to)) = near.and_then(|n| n.hole) else { return (whole, None) };
        let before = Slot { left, room: from.min(end) - left };
        let after = Slot { left: to.max(left), room: end - to.max(left) };
        match (before.room >= MIN_SLOT, after.room >= MIN_SLOT) {
            (true, true) => (before, Some(after)),
            (true, false) => (before, None),
            (false, true) => (after, None),
            // No side is wide enough: the wider one takes what it can.
            (false, false) => {
                let wider = if before.room > after.room { before } else { after };
                (Slot { room: wider.room.max(1.0), ..wider }, None)
            }
        }
    };
    let mut current: Vec<Unit> = Vec::new();
    // Where in `current` the part of the line after the picture begins.
    let mut split: Option<usize> = None;
    let mut x = 0.0f32;
    let mut content_end = 0u32;

    let finish = |current: &mut Vec<Unit>,
                  split: &mut Option<usize>,
                  hard: bool,
                  lines: &mut Vec<Line>,
                  y: &mut f32,
                  line_from: u32| {
        let first = lines.is_empty();
        let (one, two) = slots(first, *y);
        // The units of each part of the line, and how each part is set: where it starts, how its spaces stretch and
        // from which of its units on.
        let cut = split.take().filter(|_| two.is_some()).unwrap_or(current.len());
        let set = |units: &[Unit], slot: Slot, hard: bool| {
            let last_trail = units.last().map_or(0.0, |u| u.trail);
            let natural: f32 = units.iter().map(|u| u.width).sum::<f32>() - last_trail;
            // Spaces that may stretch: trailing spaces of every unit but the last one of the part.
            // With tab stops of its own, only what follows the last tab stretches: the tabbed text stays at its stops.
            let settled = match units.iter().rposition(|u| matches!(u.kind, UnitKind::Tab { .. })) {
                Some(i) if !style.tabs.is_empty() => i + 1,
                _ => 0,
            };
            let gaps: u32 = units.iter().skip(settled).rev().skip(1).map(|u| u.trail_spaces).sum();
            let free = (slot.room - natural).max(0.0);
            let (offset, extra) = match style.align {
                Align::Left => (0.0, 0.0),
                Align::Center => (free / 2.0, 0.0),
                Align::Right => (free, 0.0),
                // A line that took one word more than fits (see `SHRINK`): its spaces narrow, the last line's too.
                Align::Justify if gaps > 0 && natural > slot.room => (0.0, (slot.room - natural) / gaps as f32),
                Align::Justify if !hard && gaps > 0 => (0.0, free / gaps as f32),
                Align::Justify => (0.0, 0.0),
            };
            (slot.left + offset, extra, natural, settled)
        };
        let (head, tail) = current.split_at(cut.min(current.len()));
        // A part before the picture is filled like any line that goes on.
        let near = set(head, one, hard && tail.is_empty());
        let far = two.filter(|_| !tail.is_empty()).map(|slot| set(tail, slot, hard));
        let line_x = if head.is_empty() { far.map_or(near.0, |f| f.0) } else { near.0 };
        let line_width = far.map_or(near.2, |f| f.0 + f.2 - line_x);
        let (mut ascent, mut descent, mut natural_h) =
            if current.iter().any(|u| matches!(u.kind, UnitKind::Text { .. })) {
                (0.0f32, 0.0f32, 0.0f32)
            } else {
                base
            };
        let mut frags = Vec::with_capacity(current.len() + 1);
        if first && let Some((text, mx)) = inp.marker {
            // The marker takes the paragraph's base font and no positions.
            if let Some(st) = run_style(&sfdoc_model::Marks::default(), &style.text, fonts)
                && let Some(f) = fonts.get(st.font)
                && let Some(shaper) = sh.get(st.font)
            {
                let m = f.metrics();
                let k = st.size / m.units_per_em;
                let (_, placed, width) = carets(text, &shaper.shape(text), k, 0.0);
                ascent = ascent.max(m.ascent * k);
                descent = descent.max(m.descent * k);
                natural_h = natural_h.max(m.line_height(st.size));
                frags.push(Frag {
                    // A long marker ("1.1.1") moves further left rather than run into the text.
                    x: mx.min(-(width + MARKER_GAP)),
                    advance: width,
                    from: line_from,
                    to: line_from,
                    carets: vec![0.0],
                    ascent: m.ascent * k,
                    descent: m.descent * k,
                    kind: FragKind::Text(TextFrag {
                        font: st.font,
                        size: st.size,
                        rise: 0.0,
                        color: st.color,
                        background: None,
                        underline: false,
                        double_underline: false,
                        strike: false,
                        letter_spacing: 0.0,
                        link: None,
                        glyphs: placed,
                        text: text.to_owned(),
                        ink_width: width,
                    }),
                });
            }
        }
        let (mut pen, mut extra, mut settled) = (near.0, near.1, near.3);
        let count = current.len();
        let mut to = line_from;
        for (i, u) in current.drain(..).enumerate() {
            if i == cut
                && let Some(f) = far
            {
                (pen, extra, settled) = (f.0, f.1, cut + f.3);
            }
            // The last unit of a part does not stretch: its spaces hang past the end.
            let stretch = if i >= settled && i + 1 < count && i + 1 != cut { extra } else { 0.0 };
            let mut carets = u.carets;
            if stretch != 0.0 && u.trail_spaces > 0 {
                // Each trailing space grows (or narrows) by `stretch`: carets after the k-th space move k times.
                let n = carets.len();
                for (k, c) in carets.iter_mut().skip(n.saturating_sub(u.trail_spaces as usize)).enumerate() {
                    *c += stretch * (k + 1) as f32;
                }
            }
            let advance = u.width + stretch * u.trail_spaces as f32;
            ascent = ascent.max(u.ascent);
            descent = descent.max(u.descent);
            natural_h = natural_h.max(u.line_h);
            to = u.from + u.len;
            let kind = match u.kind {
                UnitKind::Text { style: st, font, glyphs, text } => match b.styles.get(st) {
                    Some(s) => FragKind::Text(TextFrag {
                        font,
                        size: s.size,
                        rise: s.rise,
                        color: s.color,
                        background: s.background,
                        underline: s.underline,
                        double_underline: s.double_underline,
                        strike: s.strike,
                        letter_spacing: s.letter_spacing,
                        link: s.link.clone(),
                        glyphs,
                        text,
                        ink_width: u.width - u.trail,
                    }),
                    None => FragKind::Space,
                },
                UnitKind::Atom(index) => match b.atoms.get(index) {
                    Some(a) => {
                        let k = atom_scale(a, inp);
                        FragKind::Atom {
                            kind: a.kind,
                            width: a.width * k,
                            height: a.height * k,
                            depth: a.depth * k,
                            data: a.data.clone(),
                        }
                    }
                    None => FragKind::Space,
                },
                UnitKind::Tab { style: st, leader } => {
                    b.styles.get(st).and_then(|s| b.leader(s, leader, u.width)).map_or(FragKind::Space, FragKind::Text)
                }
                UnitKind::Newline => FragKind::Space,
            };
            frags.push(Frag { x: pen, advance, from: u.from, to, carets, ascent: u.ascent, descent: u.descent, kind });
            pen += advance;
        }
        // Word's "multiple" spacing: a multiple of the tallest font's single line height; the extra goes below.
        let height = (natural_h * style.line_mult).max(ascent + descent);
        // The font's own line gap stays above the text, where Word and LibreOffice keep it.
        let ascent = ascent + (natural_h - ascent - descent).max(0.0);
        let frame = (style.borders != ParaBorders::default() || style.shading.is_some()).then(|| {
            // A hanging first line stands inside the box too.
            let x = style.left + style.first.min(0.0) - FRAME_PAD;
            Frame {
                x,
                width: (inp.width - style.right + FRAME_PAD - x).max(0.0),
                sides: ParaBorders { top: style.borders.top && first, bottom: false, ..style.borders },
                shading: style.shading,
            }
        });
        lines.push(Line {
            top: *y,
            height,
            baseline: ascent,
            descent,
            look: look_of(height, ascent, descent, &frags, frame.as_ref()),
            frame,
            frags,
            from: line_from,
            to,
            x: line_x,
            width: line_width,
            hard,
            para_end: false,
        });
        *y += height;
    };

    let mut line_from = 0u32;
    while let Some(first_unit) = units.pop_front() {
        // A segment: units up to and including the next break opportunity.
        let mut seg = vec![first_unit];
        while seg.last().is_some_and(|u| u.brk == Brk::No) {
            match units.pop_front() {
                Some(u) => seg.push(u),
                None => break,
            }
        }
        let first = lines.is_empty();
        let (one, two) = slots(first, y);
        let slot = match (split, two) {
            (Some(_), Some(after)) => after,
            _ => one,
        };
        let room = slot.room;
        // How much of the part being filled is taken already.
        let begun = split.unwrap_or(0).min(current.len());
        let part_empty = current.len() == begun;
        // The part after the picture is still to be filled.
        let more = split.is_none() && two.is_some();
        // Tabs get their width from where they land on the line.
        let mut seg_x = x;
        for i in 0..seg.len() {
            if matches!(seg.get(i).map(|u| &u.kind), Some(UnitKind::Tab { .. })) {
                let abs = slot.left + seg_x;
                let stop = style.tabs.iter().find(|t| t.pos > abs + 0.1);
                let width = match stop {
                    Some(t) => {
                        let at = t.pos.min(inp.width);
                        // What stands at the stop: the text up to the next tab or line end.
                        let after = || seg.iter().skip(i + 1).chain(units.iter());
                        let room = at - abs;
                        (match t.align {
                            TabAlign::Left => room,
                            TabAlign::Right => room - tabbed_width(after(), false),
                            TabAlign::Center => room - tabbed_width(after(), false) / 2.0,
                            TabAlign::Decimal => room - tabbed_width(after(), true),
                        })
                        .max(0.0)
                    }
                    None => ((abs / TAB).floor() + 1.0) * TAB - abs,
                };
                if let Some(u) = seg.get_mut(i) {
                    if let UnitKind::Tab { leader, .. } = &mut u.kind {
                        *leader = stop.map_or(TabLeader::None, |t| t.leader);
                    }
                    u.width = width;
                    u.carets = vec![0.0, width];
                }
            }
            seg_x += seg.get(i).map_or(0.0, |u| u.width);
        }
        let seg_trim = seg_x - seg.last().map_or(0.0, |u| u.trail);
        const EPS: f32 = 0.01;
        // Justified lines may narrow their spaces to take one more word, as Word (2013 and later) does.
        let squeeze = if style.align == Align::Justify && !part_empty {
            current.iter().skip(begun).chain(seg.iter().rev().skip(1)).map(squeeze_of).sum::<f32>()
        } else {
            0.0
        };
        if seg_trim > room + EPS + squeeze && part_empty && (more || !current.is_empty()) {
            // Does not fit into an empty part: on to the part after the picture, or else to a fresh line.
            for u in seg.into_iter().rev() {
                units.push_front(u);
            }
            if more {
                split = Some(current.len());
            } else {
                finish(&mut current, &mut split, false, &mut lines, &mut y, line_from);
                line_from = content_end;
            }
            x = 0.0;
            continue;
        }
        if seg_trim > room + EPS + squeeze && !part_empty {
            // Does not fit after what is already on the line. With hyphenation on, the beginning of the word may:
            // the line then ends with it and a hyphen.
            if let Some(exceptions) = inp.hyphenate
                && let Some((head, tail)) = seg.first().and_then(|u| b.hyphenated(u, room + EPS - x, exceptions))
            {
                let mut rest = seg.into_iter();
                rest.next();
                for u in rest.rev() {
                    units.push_front(u);
                }
                units.push_front(tail);
                content_end = head.from + head.len;
                current.push(head);
                if more {
                    split = Some(current.len());
                } else {
                    finish(&mut current, &mut split, false, &mut lines, &mut y, line_from);
                    line_from = content_end;
                }
                x = 0.0;
                continue;
            }
            // Wrap and try again on a fresh line.
            for u in seg.into_iter().rev() {
                units.push_front(u);
            }
            if more {
                split = Some(current.len());
            } else {
                finish(&mut current, &mut split, false, &mut lines, &mut y, line_from);
                line_from = content_end;
            }
            x = 0.0;
            continue;
        }
        if seg_trim > room + EPS && part_empty {
            // Wider than a whole line: put what fits, break inside a word if it comes to that.
            let mut rest: VecDeque<Unit> = seg.into();
            let mut placed_any = false;
            while let Some(u) = rest.pop_front() {
                if x + u.width - u.trail <= room + EPS {
                    x += u.width;
                    content_end = u.from + u.len;
                    current.push(u);
                    placed_any = true;
                    continue;
                }
                let split = match &u.kind {
                    UnitKind::Text { style: st, font, text, .. } => {
                        // The last character boundary whose caret still fits; at least one character on an empty line.
                        let mut cut = None;
                        let mut u16 = 0usize;
                        for (bi, c) in text.char_indices() {
                            let next16 = u16 + c.len_utf16();
                            let next_b = bi + c.len_utf8();
                            let joins = text.get(next_b..).and_then(|r| r.chars().next()).is_some_and(is_joiner);
                            if !joins && next_b < text.len() {
                                let cx = u.carets.get(next16).copied().unwrap_or(f32::MAX);
                                if x + cx <= room + EPS || (cut.is_none() && !placed_any) {
                                    cut = Some(next_b);
                                }
                                if x + cx > room + EPS {
                                    break;
                                }
                            }
                            u16 = next16;
                        }
                        cut.and_then(|cb| {
                            let (head, tail) = (text.get(..cb)?, text.get(cb..)?);
                            Some((
                                b.text_unit(head, *st, *font, u.from, Brk::Allowed)?,
                                b.text_unit(tail, *st, *font, u.from + utf16_len(head), u.brk)?,
                            ))
                        })
                    }
                    _ => None,
                };
                match split {
                    Some((head, tail)) => {
                        content_end = head.from + head.len;
                        current.push(head);
                        rest.push_front(tail);
                    }
                    // A single character or object wider than the line: it overflows rather than loop forever.
                    None if !placed_any => {
                        content_end = u.from + u.len;
                        current.push(u);
                    }
                    None => rest.push_front(u),
                }
                break;
            }
            let hard = rest.is_empty() && current.last().is_some_and(|u| u.brk == Brk::Mandatory);
            for u in rest.into_iter().rev() {
                units.push_front(u);
            }
            finish(&mut current, &mut split, hard, &mut lines, &mut y, line_from);
            line_from = content_end;
            x = 0.0;
            continue;
        }
        let mandatory = seg.last().is_some_and(|u| u.brk == Brk::Mandatory);
        x = seg_x;
        if let Some(last) = seg.last() {
            content_end = last.from + last.len;
        }
        current.extend(seg);
        if mandatory {
            let ended_by_newline = current.last().is_some_and(|u| matches!(u.kind, UnitKind::Newline));
            finish(&mut current, &mut split, true, &mut lines, &mut y, line_from);
            line_from = content_end;
            x = 0.0;
            // A forced break at the very end leaves an empty last line for the caret to stand on.
            if ended_by_newline && units.is_empty() {
                finish(&mut current, &mut split, true, &mut lines, &mut y, line_from);
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        finish(&mut current, &mut split, true, &mut lines, &mut y, line_from);
    }
    if let Some(last) = lines.last_mut() {
        last.para_end = true;
        if style.borders.bottom
            && let Some(frame) = &mut last.frame
        {
            frame.sides.bottom = true;
            last.look = look_of(last.height, last.baseline, last.descent, &last.frags, last.frame.as_ref());
        }
    }
    Some(lines)
}
