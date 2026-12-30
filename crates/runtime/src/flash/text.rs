//! flash.text: TextField, TextFormat, Font and static text.
//!
//! Layout uses the advance widths of the game's embedded fonts, so text
//! metrics (textWidth, autoSize) come out close to Flash's. Glyphs are
//! drawn by the rasterizer from the same font outlines.

use rustc_hash::FxHashMap;

use super::display::{dsp, DKind};
use super::geom::Rect;
use super::*;
use crate::gc::Marker;
use crate::swfdata::{lib, Char};

// ------------------------------------------------------------------ formats

#[derive(Clone, Debug, PartialEq)]
pub struct Fmt {
    pub font: String,
    pub size: f64,
    pub color: u32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// 0 left, 1 right, 2 center, 3 justify
    pub align: u8,
    pub left_margin: f64,
    pub right_margin: f64,
    pub indent: f64,
    pub leading: f64,
    pub letter_spacing: f64,
    pub kerning: bool,
}

impl Default for Fmt {
    fn default() -> Self {
        Fmt {
            font: "Times New Roman".into(),
            size: 12.0,
            color: 0,
            bold: false,
            italic: false,
            underline: false,
            align: 0,
            left_margin: 0.0,
            right_margin: 0.0,
            indent: 0.0,
            leading: 0.0,
            letter_spacing: 0.0,
            kerning: false,
        }
    }
}

// TextFormat slot order (constructor order first)
const TF_FIELDS: &[&str] = &[
    "font",
    "size",
    "color",
    "bold",
    "italic",
    "underline",
    "url",
    "target",
    "align",
    "leftMargin",
    "rightMargin",
    "indent",
    "leading",
    "letterSpacing",
    "kerning",
    "blockIndent",
    "bullet",
    "tabStops",
    "display",
];

fn align_name(a: u8) -> &'static str {
    match a {
        1 => "right",
        2 => "center",
        3 => "justify",
        _ => "left",
    }
}

fn align_code(s: &str) -> u8 {
    match s {
        "right" => 1,
        "center" => 2,
        "justify" => 3,
        _ => 0,
    }
}

/// TextFormat object -> overrides of `base` (null fields leave it unchanged).
fn apply_format_obj(base: &mut Fmt, v: Val) -> RF<()> {
    let Some(o) = v.as_obj() else { return Ok(()) };
    let s = |i: usize| o.slots[i];
    if !s(0).is_nullish() {
        base.font = conv::to_rust_string(s(0))?;
    }
    if !s(1).is_nullish() {
        base.size = conv::to_number(s(1))?;
    }
    if !s(2).is_nullish() {
        base.color = conv::to_uint32(s(2))? & 0xFF_FFFF;
    }
    if !s(3).is_nullish() {
        base.bold = conv::to_bool(s(3));
    }
    if !s(4).is_nullish() {
        base.italic = conv::to_bool(s(4));
    }
    if !s(5).is_nullish() {
        base.underline = conv::to_bool(s(5));
    }
    if !s(8).is_nullish() {
        base.align = align_code(&conv::to_rust_string(s(8))?);
    }
    if !s(9).is_nullish() {
        base.left_margin = conv::to_number(s(9))?;
    }
    if !s(10).is_nullish() {
        base.right_margin = conv::to_number(s(10))?;
    }
    if !s(11).is_nullish() {
        base.indent = conv::to_number(s(11))?;
    }
    if !s(12).is_nullish() {
        base.leading = conv::to_number(s(12))?;
    }
    if !s(13).is_nullish() {
        base.letter_spacing = conv::to_number(s(13))?;
    }
    if !s(14).is_nullish() {
        base.kerning = conv::to_bool(s(14));
    }
    Ok(())
}

fn format_obj(f: &Fmt) -> Val {
    let o = new_obj(cls().text_format);
    o.slots[0] = str_val(&f.font);
    o.slots[1] = Val::num(f.size);
    o.slots[2] = Val::uint(f.color);
    o.slots[3] = Val::bool(f.bold);
    o.slots[4] = Val::bool(f.italic);
    o.slots[5] = Val::bool(f.underline);
    o.slots[6] = str_val("");
    o.slots[7] = str_val("");
    o.slots[8] = str_val(align_name(f.align));
    o.slots[9] = Val::num(f.left_margin);
    o.slots[10] = Val::num(f.right_margin);
    o.slots[11] = Val::num(f.indent);
    o.slots[12] = Val::num(f.leading);
    o.slots[13] = Val::num(f.letter_spacing);
    o.slots[14] = Val::bool(f.kerning);
    o.slots[15] = Val::num(0.0);
    o.slots[16] = Val::FALSE;
    Val::obj(o)
}

// ------------------------------------------------------------------ fonts

pub struct FontMetrics {
    pub id: u16,
    pub em: f64,
    pub ascent: f64,
    pub descent: f64,
    pub glyph_of: FxHashMap<u16, usize>,
    pub advances: Vec<f64>,
    /// height of the small letters, in ems (0: the font has none)
    pub x_height: f64,
}

static mut FONTS: Option<FxHashMap<u16, FontMetrics>> = None;

/// Load every embedded font's metrics (before rendering on several threads).
pub fn preload_fonts() {
    let ids: Vec<u16> = lib().chars.iter().filter(|(_, c)| matches!(c, Char::Font(_))).map(|(id, _)| *id).collect();
    for id in ids {
        font_metrics(id);
    }
}

pub fn font_metrics(id: u16) -> Option<&'static FontMetrics> {
    let map = unsafe { (*std::ptr::addr_of_mut!(FONTS)).get_or_insert_with(FxHashMap::default) };
    if !map.contains_key(&id) {
        let Some(Char::Font(f)) = lib().get(id) else { return None };
        let em = if f.version >= 3 { 20480.0 } else { 1024.0 };
        let (ascent, descent) = match &f.layout {
            Some(l) => (l.ascent as f64, l.descent as f64),
            None => (em * 0.9, em * 0.2),
        };
        let glyph_of = f.glyphs.iter().enumerate().map(|(i, g)| (g.code, i)).collect();
        let advances = f.glyphs.iter().map(|g| g.advance as f64).collect();
        // ('m' stands flat on the line and has a flat top; geometry is in
        // twentieths of font units)
        let m = f.glyphs.iter().position(|g| g.code == 'm' as u16).and_then(|i| crate::render::shape::glyph_of(id, i as u32));
        let x_height = m.map_or(0.0, |g| (-g.bounds.y0 * 20.0 / em).max(0.0));
        map.insert(id, FontMetrics { id, em, ascent, descent, glyph_of, advances, x_height });
    }
    map.get(&id)
}

/// The embedded font for a format, or the closest one.
pub fn find_font(f: &Fmt) -> Option<&'static FontMetrics> {
    let fonts = &lib().fonts;
    let exact = fonts.iter().find(|(n, b, i, _)| *n == f.font && *b == f.bold && *i == f.italic);
    let by_name = fonts.iter().find(|(n, ..)| *n == f.font);
    let any = fonts.first();
    exact.or(by_name).or(any).and_then(|(.., id)| font_metrics(*id))
}

// ------------------------------------------------------------------ text field data

/// One glyph of a laid-out text field.
pub struct GlyphPos {
    pub font: u16,
    pub index: u32,
    /// baseline origin, field-local
    pub x: f64,
    pub y: f64,
    /// glyph geometry units (font units / 20) to pixels
    pub scale: f64,
    pub color: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Line {
    pub start: usize,
    pub end: usize,
    pub width: f64,
    pub ascent: f64,
    pub descent: f64,
    pub leading: f64,
}

pub struct TextData {
    pub text: Vec<u16>,
    /// formats as (end index, format) runs covering the text
    pub runs: Vec<(usize, Fmt)>,
    pub default_fmt: Fmt,
    pub x0: f64,
    pub y0: f64,
    pub w: f64,
    pub h: f64,
    /// 0 none, 1 left, 2 center, 3 right
    pub auto_size: u8,
    pub word_wrap: bool,
    pub multiline: bool,
    pub selectable: bool,
    pub embed_fonts: bool,
    pub html: bool,
    pub input: bool,
    pub password: bool,
    pub border: bool,
    pub border_color: u32,
    pub background: bool,
    pub background_color: u32,
    pub max_chars: i32,
    pub condense_white: bool,
    pub anti_alias: Val,
    pub sharpness: f64,
    pub thickness: f64,
    pub restrict: Val,
    pub scroll_v: i32,
    pub mouse_wheel: bool,
    pub lines: Vec<Line>,
    pub layout_dirty: bool,
    pub version: u64,
}

impl TextData {
    pub fn new() -> TextData {
        TextData {
            text: Vec::new(),
            runs: Vec::new(),
            default_fmt: Fmt::default(),
            x0: 0.0,
            y0: 0.0,
            w: 100.0,
            h: 100.0,
            auto_size: 0,
            word_wrap: false,
            multiline: false,
            selectable: true,
            embed_fonts: false,
            html: false,
            input: false,
            password: false,
            border: false,
            border_color: 0,
            background: false,
            background_color: 0xFFFFFF,
            max_chars: 0,
            condense_white: false,
            anti_alias: Val::NULL,
            sharpness: 0.0,
            thickness: 0.0,
            restrict: Val::NULL,
            scroll_v: 1,
            mouse_wheel: true,
            lines: Vec::new(),
            layout_dirty: true,
            version: crate::render::next_version(),
        }
    }

    pub fn trace(&self, m: &mut Marker) {
        m.val(self.anti_alias);
        m.val(self.restrict);
    }

    pub fn bounds(&self) -> Rect {
        Rect::xywh(self.x0, self.y0, self.w, self.h)
    }

    pub fn fmt_at(&self, i: usize) -> &Fmt {
        self.runs.iter().find(|(end, _)| i < *end).map(|(_, f)| f).unwrap_or(&self.default_fmt)
    }

    fn changed(&mut self) {
        self.layout_dirty = true;
        self.version = crate::render::next_version();
    }

    pub fn set_text(&mut self, s: &[u16]) {
        // Flash keeps line breaks as \r
        let mut t: Vec<u16> = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            let c = s[i];
            if c == '\r' as u16 && s.get(i + 1) == Some(&('\n' as u16)) {
                i += 1;
            }
            t.push(if c == '\n' as u16 { '\r' as u16 } else { c });
            i += 1;
        }
        self.text = t;
        self.runs = vec![(self.text.len(), self.default_fmt.clone())];
        self.changed();
        self.auto_size_now();
    }

    pub fn set_format(&mut self, f: &Fmt, begin: usize, end: usize) {
        let n = self.text.len();
        let (b, e) = (begin.min(n), end.min(n));
        if b >= e {
            return;
        }
        // split runs into per-character formats over [b, e), then merge
        let mut per: Vec<Fmt> = (0..n).map(|i| self.fmt_at(i).clone()).collect();
        for x in per[b..e].iter_mut() {
            *x = f.clone();
        }
        let mut runs: Vec<(usize, Fmt)> = Vec::new();
        for (i, x) in per.into_iter().enumerate() {
            match runs.last_mut() {
                Some((end, last)) if *last == x => *end = i + 1,
                _ => runs.push((i + 1, x)),
            }
        }
        self.runs = runs;
        self.changed();
        self.auto_size_now();
    }

    fn char_width(&self, i: usize) -> f64 {
        let f = self.fmt_at(i);
        let c = self.text[i];
        let adv = match find_font(f) {
            Some(m) => match m.glyph_of.get(&c) {
                Some(&g) => m.advances[g] * f.size / m.em,
                None => f.size * 0.5,
            },
            None => f.size * 0.5,
        };
        adv + f.letter_spacing
    }

    fn line_metrics(&self, i: usize) -> (f64, f64, f64) {
        let f = self.fmt_at(i.min(self.text.len().saturating_sub(1)));
        match find_font(f) {
            Some(m) => (m.ascent * f.size / m.em, m.descent * f.size / m.em, f.leading),
            None => (f.size * 0.9, f.size * 0.2, f.leading),
        }
    }

    pub fn layout(&mut self) {
        if !self.layout_dirty {
            return;
        }
        self.layout_dirty = false;
        let mut lines = Vec::new();
        let n = self.text.len();
        let wrap_w = (self.w - 4.0).max(0.0);
        let mut start = 0;
        while start <= n {
            // find the hard end of this paragraph
            let mut end = start;
            while end < n && self.text[end] != '\r' as u16 {
                end += 1;
            }
            // soft-wrap inside it
            let mut ls = start;
            loop {
                let mut w = 0.0;
                let mut last_space = None;
                let mut i = ls;
                let mut brk = end;
                while i < end {
                    let cw = self.char_width(i);
                    if self.word_wrap && w + cw > wrap_w && i > ls {
                        brk = match last_space {
                            Some(s) if s > ls => s + 1,
                            _ => i,
                        };
                        break;
                    }
                    if self.text[i] == ' ' as u16 {
                        last_space = Some(i);
                    }
                    w += cw;
                    i += 1;
                }
                let line_end = brk;
                // trailing spaces do not count toward the width
                let mut wend = line_end;
                while wend > ls && self.text[wend - 1] == ' ' as u16 {
                    wend -= 1;
                }
                let width: f64 = (ls..wend).map(|k| self.char_width(k)).sum();
                let (a, d, l) = self.line_metrics(ls);
                lines.push(Line { start: ls, end: line_end, width, ascent: a, descent: d, leading: l });
                if line_end >= end {
                    break;
                }
                ls = line_end;
            }
            start = end + 1;
        }
        self.lines = lines;
    }

    /// Glyphs to draw, positioned in the field's local space (baseline y).
    /// The layout must be current (see `layout`).
    pub fn glyphs(&self) -> Vec<GlyphPos> {
        let mut out = Vec::new();
        let mut y = 2.0;
        let first = (self.scroll_v.max(1) - 1) as usize;
        for (li, l) in self.lines.iter().enumerate() {
            if li < first {
                continue;
            }
            if y > self.h {
                break;
            }
            let f0 = self.fmt_at(l.start.min(self.text.len().saturating_sub(1)));
            let avail = self.w - 4.0 - f0.left_margin - f0.right_margin;
            let mut x = 2.0
                + f0.left_margin
                + match f0.align {
                    1 => (avail - l.width).max(0.0),
                    2 => ((avail - l.width) / 2.0).max(0.0),
                    _ => 0.0,
                };
            let base = y + l.ascent;
            for i in l.start..l.end.min(self.text.len()) {
                let c = self.text[i];
                if c == '\r' as u16 {
                    continue;
                }
                let f = self.fmt_at(i);
                let shown = if self.password { '*' as u16 } else { c };
                if let Some(m) = find_font(f) {
                    if let Some(&g) = m.glyph_of.get(&shown) {
                        out.push(GlyphPos {
                            font: m.id,
                            index: g as u32,
                            x: self.x0 + x,
                            y: self.y0 + base,
                            scale: f.size * 20.0 / m.em,
                            color: 0xFF00_0000 | (f.color & 0xFF_FFFF),
                        });
                    }
                }
                x += self.char_width(i);
            }
            y += l.ascent + l.descent + l.leading;
        }
        out
    }

    pub fn text_width(&mut self) -> f64 {
        self.layout();
        self.lines.iter().map(|l| l.width).fold(0.0, f64::max)
    }

    pub fn text_height(&mut self) -> f64 {
        self.layout();
        // an empty line after a last line break is not counted, unless the
        // field is typed into
        let end = self.text.len();
        let trailing = !self.input && self.text.last() == Some(&('\r' as u16)) && self.lines.last().is_some_and(|l| l.start == end && l.end == end);
        let n = self.lines.len() - trailing as usize;
        self.lines[..n]
            .iter()
            .enumerate()
            .map(|(i, l)| l.ascent + l.descent + if i + 1 < n { l.leading } else { 0.0 })
            .sum()
    }

    pub fn auto_size_now(&mut self) {
        if self.auto_size == 0 {
            return;
        }
        let tw = self.text_width() + 4.0;
        let th = self.text_height() + 4.0;
        if !self.word_wrap {
            let old = self.w;
            self.w = tw;
            match self.auto_size {
                2 => self.x0 += (old - tw) / 2.0,
                3 => self.x0 += old - tw,
                _ => {}
            }
        }
        self.h = th;
        self.layout_dirty = true;
    }
}

/// Plain text from a small subset of HTML (tags removed, entities decoded).
fn html_to_text(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '<' => {
                let mut tag = String::new();
                for t in chars.by_ref() {
                    if t == '>' {
                        break;
                    }
                    tag.push(t);
                }
                let t = tag.trim().to_ascii_lowercase();
                if t == "br" || t == "br/" || t == "br /" || t == "/p" || t == "/li" {
                    out.push('\r');
                }
            }
            '&' => {
                let mut ent = String::new();
                while let Some(&t) = chars.peek() {
                    chars.next();
                    if t == ';' {
                        break;
                    }
                    ent.push(t);
                }
                out.push_str(match ent.as_str() {
                    "lt" => "<",
                    "gt" => ">",
                    "amp" => "&",
                    "quot" => "\"",
                    "apos" => "'",
                    "nbsp" => "\u{a0}",
                    _ => "",
                });
            }
            _ => out.push(c),
        }
    }
    if out.ends_with('\r') {
        out.pop();
    }
    out
}

/// A key typed while `target` has the focus: edits an input text field.
pub fn key_typed(target: *mut Obj, key_code: u32, char_code: u32) {
    let v = Val::obj(target);
    let Ok(d) = td(v) else { return };
    if !d.input {
        return;
    }
    let mut text = d.text.clone();
    match key_code {
        8 => {
            text.pop();
        }
        _ if char_code >= 32 && char_code != 127 => {
            if d.max_chars > 0 && text.len() >= d.max_chars as usize {
                return;
            }
            text.extend(char::from_u32(char_code).unwrap_or('?').encode_utf16(&mut [0; 2]).iter());
        }
        13 if d.multiline => text.push('\r' as u16),
        _ => return,
    }
    d.set_text(&text);
    let (e, _) = super::events::new_event(cls().event, "change", true);
    super::display::report(super::events::dispatch(v, e).map(|_| ()), "change");
}

pub fn td(this: Val) -> RF<&'static mut TextData> {
    match &mut dsp(this)?.kind {
        DKind::Text(t) => Ok(unsafe { &mut *(&mut **t as *mut TextData) }),
        _ => Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a TextField.")),
    }
}

/// Set up a TextField from a DefineEditText tag.
pub fn init_from_tag(o: &mut Obj, e: &swf::EditText) {
    let d = super::display::disp(o);
    let DKind::Text(t) = &mut d.kind else { return };
    let b = Rect::from_swf(e.bounds());
    t.x0 = b.x0;
    t.y0 = b.y0;
    t.w = b.w();
    t.h = b.h();
    let mut f = Fmt::default();
    if let Some(id) = e.font_id() {
        if let Some((name, bold, italic, _)) = lib().fonts.iter().find(|x| x.3 == id) {
            f.font = name.clone();
            f.bold = *bold;
            f.italic = *italic;
        }
    }
    if let Some(h) = e.height() {
        f.size = h.to_pixels();
    }
    if let Some(c) = e.color() {
        f.color = ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
    }
    if let Some(l) = e.layout() {
        f.align = match l.align {
            swf::TextAlign::Left => 0,
            swf::TextAlign::Right => 1,
            swf::TextAlign::Center => 2,
            swf::TextAlign::Justify => 3,
        };
        f.left_margin = l.left_margin.to_pixels();
        f.right_margin = l.right_margin.to_pixels();
        f.indent = l.indent.to_pixels();
        f.leading = l.leading.to_pixels();
    }
    t.default_fmt = f;
    t.max_chars = e.max_length().unwrap_or(0) as i32;
    t.multiline = e.is_multiline();
    t.word_wrap = e.is_word_wrap();
    t.password = e.is_password();
    t.input = !e.is_read_only();
    t.html = e.is_html();
    t.border = e.has_border();
    t.background = e.has_border();
    t.selectable = e.is_selectable();
    t.embed_fonts = e.use_outlines();
    t.auto_size = if e.is_auto_size() { 1 } else { 0 };
    let v = lib().version;
    let init = e.initial_text().map(|s| s.to_string_lossy(swf::SwfStr::encoding_for_version(v))).unwrap_or_default();
    let init = if t.html { html_to_text(&init) } else { init };
    let u: Vec<u16> = init.encode_utf16().collect();
    t.set_text(&u);
}

/// The characters of a static text (DefineText), for StaticText.text.
pub fn static_text_string(id: u16) -> String {
    let Some(Char::Text(t)) = lib().get(id) else { return String::new() };
    let mut s = String::new();
    let mut font = None;
    for r in &t.records {
        if let Some(f) = r.font_id {
            font = Some(f);
        }
        let Some(Char::Font(f)) = font.and_then(|f| lib().get(f)) else { continue };
        for g in &r.glyphs {
            if let Some(gl) = f.glyphs.get(g.index as usize) {
                s.extend(char::from_u32(gl.code as u32));
            }
        }
    }
    s
}

// ------------------------------------------------------------------ classes

pub fn install_format(c: &mut Classes) {
    let f = define_class("flash.text", "TextFormat", vm().core.object);
    c.text_format = f;
    for n in TF_FIELDS {
        field(f, n, Val::NULL, abi::K_ANY);
    }
    unsafe {
        (*f).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            for i in 0..13 {
                o.slots[i] = match a.get(i) {
                    Some(v) if !v.is_undef() => *v,
                    _ => Val::NULL,
                };
            }
            Ok(Val::UNDEF)
        })
    };
}

fn bool_prop(c: *mut ClassRt, name: &'static str, get: NativeFn, set: NativeFn) {
    accessor(c, name, get, set);
}

pub fn install(c: &mut Classes) {
    let k = define_class("flash.text", "TextField", c.interactive_object);
    c.text_field = k;
    unsafe {
        (*k).alloc = Some(|_| {
            let mut f = super::events::FlashData::new();
            f.disp = Some(Box::new(super::display::Disp::new(DKind::Text(Box::new(TextData::new())))));
            ObjKind::Native(Box::new(f))
        });
        (*k).native_ctor = Some(|t, a| (cls().display_object_ctor())(t, a));
    }
    accessor(
        k,
        "text",
        |t, _| Ok(Val::str(vm().new_str16(td(t)?.text.clone()))),
        |t, a| {
            let s = arg_str(a, 0)?;
            td(t)?.set_text(&s.chars);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        k,
        "htmlText",
        |t, _| Ok(Val::str(vm().new_str16(td(t)?.text.clone()))),
        |t, a| {
            let s = arg_string(a, 0)?;
            let plain: Vec<u16> = html_to_text(&s).encode_utf16().collect();
            let d = td(t)?;
            d.html = true;
            d.set_text(&plain);
            Ok(Val::UNDEF)
        },
    );
    method(k, "appendText", |t, a| {
        let s = arg_str(a, 0)?;
        let d = td(t)?;
        let mut all = d.text.clone();
        all.extend_from_slice(&s.chars);
        let runs = d.runs.clone();
        d.set_text(&all);
        if runs.len() > 1 {
            d.runs = runs;
            let n = d.text.len();
            if let Some(last) = d.runs.last_mut() {
                last.0 = n;
            }
        }
        Ok(Val::UNDEF)
    });
    method(k, "replaceText", |t, a| {
        let (b, e) = (arg_int(a, 0, 0)?.max(0) as usize, arg_int(a, 1, 0)?.max(0) as usize);
        let s = arg_str(a, 2)?;
        let d = td(t)?;
        let n = d.text.len();
        let (b, e) = (b.min(n), e.min(n).max(b.min(n)));
        let mut all = d.text[..b].to_vec();
        all.extend_from_slice(&s.chars);
        all.extend_from_slice(&d.text[e..]);
        d.set_text(&all);
        Ok(Val::UNDEF)
    });
    getter(k, "length", |t, _| Ok(Val::int(td(t)?.text.len() as i32)));
    getter(k, "textWidth", |t, _| Ok(Val::num(td(t)?.text_width())));
    getter(k, "textHeight", |t, _| Ok(Val::num(td(t)?.text_height())));
    getter(k, "numLines", |t, _| {
        let d = td(t)?;
        d.layout();
        Ok(Val::int(d.lines.len() as i32))
    });
    accessor(
        k,
        "defaultTextFormat",
        |t, _| Ok(format_obj(&td(t)?.default_fmt)),
        |t, a| {
            let d = td(t)?;
            let mut f = d.default_fmt.clone();
            apply_format_obj(&mut f, arg(a, 0))?;
            d.default_fmt = f;
            Ok(Val::UNDEF)
        },
    );
    method(k, "setTextFormat", |t, a| {
        let d = td(t)?;
        let n = d.text.len();
        let b = arg_int(a, 1, -1)?;
        let e = arg_int(a, 2, -1)?;
        let (b, e) = match (b, e) {
            (-1, -1) => (0, n),
            (b, -1) => (b.max(0) as usize, b.max(0) as usize + 1),
            (b, e) => (b.max(0) as usize, e.max(0) as usize),
        };
        // the new format overrides only the fields it sets
        let mut f = d.fmt_at(b.min(n.saturating_sub(1))).clone();
        apply_format_obj(&mut f, arg(a, 0))?;
        if n == 0 {
            return Ok(Val::UNDEF);
        }
        if b == 0 && e >= n {
            // whole text: apply field by field to every run
            let mut runs = d.runs.clone();
            for (_, rf) in runs.iter_mut() {
                apply_format_obj(rf, arg(a, 0))?;
            }
            d.runs = runs;
            d.changed();
            d.auto_size_now();
        } else {
            d.set_format(&f, b, e);
        }
        Ok(Val::UNDEF)
    });
    method(k, "getTextFormat", |t, a| {
        let d = td(t)?;
        let b = arg_int(a, 0, -1)?.max(0) as usize;
        Ok(format_obj(d.fmt_at(b)))
    });
    method(k, "getLineText", |t, a| {
        let d = td(t)?;
        d.layout();
        let i = arg_int(a, 0, 0)?;
        match d.lines.get(i.max(0) as usize) {
            Some(l) if i >= 0 => Ok(Val::str(vm().new_str16(d.text[l.start..l.end].to_vec()))),
            _ => Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds.")),
        }
    });
    accessor(
        k,
        "autoSize",
        |t, _| ok_str(["none", "left", "center", "right"][td(t)?.auto_size as usize]),
        |t, a| {
            let s = arg_string(a, 0)?;
            let d = td(t)?;
            d.auto_size = match s.as_str() {
                "left" => 1,
                "center" => 2,
                "right" => 3,
                "none" => 0,
                _ => return Err(throw_error(ErrKind::Argument, "Error #2008: Parameter autoSize must be one of the accepted values.")),
            };
            d.auto_size_now();
            Ok(Val::UNDEF)
        },
    );
    accessor(
        k,
        "textColor",
        |t, _| Ok(Val::uint(td(t)?.fmt_at(0).color)),
        |t, a| {
            let col = conv::to_uint32(arg(a, 0))? & 0xFF_FFFF;
            let d = td(t)?;
            d.default_fmt.color = col;
            for (_, f) in d.runs.iter_mut() {
                f.color = col;
            }
            d.changed();
            Ok(Val::UNDEF)
        },
    );
    accessor(
        k,
        "type",
        |t, _| ok_str(if td(t)?.input { "input" } else { "dynamic" }),
        |t, a| {
            td(t)?.input = arg_string(a, 0)? == "input";
            Ok(Val::UNDEF)
        },
    );
    accessor(
        k,
        "antiAliasType",
        |t, _| {
            let v = td(t)?.anti_alias;
            Ok(if v.is_null() { str_val("normal") } else { v })
        },
        |t, a| {
            td(t)?.anti_alias = conv::coerce_str(arg(a, 0))?;
            Ok(Val::UNDEF)
        },
    );
    accessor(k, "restrict", |t, _| Ok(td(t)?.restrict), |t, a| {
        td(t)?.restrict = arg(a, 0);
        Ok(Val::UNDEF)
    });
    macro_rules! flag {
        ($name:literal, $f:ident, $relayout:expr) => {
            bool_prop(
                k,
                $name,
                |t, _| Ok(Val::bool(td(t)?.$f)),
                |t, a| {
                    let d = td(t)?;
                    d.$f = arg_bool(a, 0, false);
                    if $relayout {
                        d.changed();
                        d.auto_size_now();
                    }
                    Ok(Val::UNDEF)
                },
            );
        };
    }
    flag!("wordWrap", word_wrap, true);
    flag!("multiline", multiline, true);
    flag!("selectable", selectable, false);
    flag!("embedFonts", embed_fonts, true);
    flag!("border", border, false);
    flag!("background", background, false);
    flag!("displayAsPassword", password, false);
    flag!("condenseWhite", condense_white, false);
    flag!("mouseWheelEnabled", mouse_wheel, false);
    accessor(k, "borderColor", |t, _| Ok(Val::uint(td(t)?.border_color)), |t, a| {
        td(t)?.border_color = conv::to_uint32(arg(a, 0))? & 0xFF_FFFF;
        Ok(Val::UNDEF)
    });
    accessor(k, "backgroundColor", |t, _| Ok(Val::uint(td(t)?.background_color)), |t, a| {
        td(t)?.background_color = conv::to_uint32(arg(a, 0))? & 0xFF_FFFF;
        Ok(Val::UNDEF)
    });
    accessor(k, "maxChars", |t, _| Ok(Val::int(td(t)?.max_chars)), |t, a| {
        td(t)?.max_chars = arg_int(a, 0, 0)?;
        Ok(Val::UNDEF)
    });
    accessor(k, "sharpness", |t, _| Ok(Val::num(td(t)?.sharpness)), |t, a| {
        td(t)?.sharpness = arg_num(a, 0, 0.0)?;
        Ok(Val::UNDEF)
    });
    accessor(k, "thickness", |t, _| Ok(Val::num(td(t)?.thickness)), |t, a| {
        td(t)?.thickness = arg_num(a, 0, 0.0)?;
        Ok(Val::UNDEF)
    });
    accessor(k, "gridFitType", |_, _| ok_str("pixel"), |_, _| Ok(Val::UNDEF));
    accessor(k, "scrollV", |t, _| Ok(Val::int(td(t)?.scroll_v)), |t, a| {
        td(t)?.scroll_v = arg_int(a, 0, 1)?.max(1);
        Ok(Val::UNDEF)
    });
    getter(k, "maxScrollV", |t, _| {
        let d = td(t)?;
        d.layout();
        Ok(Val::int(d.lines.len().max(1) as i32))
    });
    getter(k, "bottomScrollV", |t, _| {
        let d = td(t)?;
        d.layout();
        Ok(Val::int(d.lines.len().max(1) as i32))
    });
    accessor(k, "scrollH", |_, _| Ok(Val::int(0)), |_, _| Ok(Val::UNDEF));
    getter(k, "maxScrollH", |_, _| Ok(Val::int(0)));
    getter(k, "selectionBeginIndex", |_, _| Ok(Val::int(0)));
    getter(k, "selectionEndIndex", |_, _| Ok(Val::int(0)));
    getter(k, "caretIndex", |_, _| Ok(Val::int(0)));
    method(k, "setSelection", |_, _| Ok(Val::UNDEF));
    accessor(k, "styleSheet", |_, _| Ok(Val::NULL), |_, _| Ok(Val::UNDEF));
    accessor(k, "useRichTextClipboard", |_, _| Ok(Val::FALSE), |_, _| Ok(Val::UNDEF));
    accessor(k, "alwaysShowSelection", |_, _| Ok(Val::FALSE), |_, _| Ok(Val::UNDEF));

    // Font
    let f = define_class("flash.text", "Font", vm().core.object);
    smethod(f, "registerFont", |_, _| Ok(Val::UNDEF));
    smethod(f, "enumerateFonts", |_, _| {
        let names: Vec<Val> = lib()
            .fonts
            .iter()
            .map(|(n, b, i, _)| {
                let o = new_obj(class_named("flash.text::Font"));
                o.set_dyn(vm().intern("fontName"), str_val(n));
                let style = match (b, i) {
                    (true, true) => "boldItalic",
                    (true, false) => "bold",
                    (false, true) => "italic",
                    _ => "regular",
                };
                o.set_dyn(vm().intern("fontStyle"), str_val(style));
                o.set_dyn(vm().intern("fontType"), str_val("embedded"));
                Val::obj(o)
            })
            .collect();
        Ok(Val::obj(vm().new_array(names)))
    });
    unsafe { (*f).sealed = false };

    enum_class(
        "flash.text",
        "TextFieldAutoSize",
        &[("NONE", "none"), ("LEFT", "left"), ("CENTER", "center"), ("RIGHT", "right")],
    );
    enum_class(
        "flash.text",
        "TextFormatAlign",
        &[("LEFT", "left"), ("CENTER", "center"), ("RIGHT", "right"), ("JUSTIFY", "justify"), ("START", "start"), ("END", "end")],
    );
    enum_class("flash.text", "AntiAliasType", &[("NORMAL", "normal"), ("ADVANCED", "advanced")]);
    enum_class("flash.text", "TextFieldType", &[("DYNAMIC", "dynamic"), ("INPUT", "input")]);
    enum_class("flash.text", "GridFitType", &[("NONE", "none"), ("PIXEL", "pixel"), ("SUBPIXEL", "subpixel")]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_subset() {
        assert_eq!(html_to_text("<b>A</b>&amp;B<br>C"), "A&B\rC");
        assert_eq!(html_to_text("<p>x</p>"), "x");
    }
}
