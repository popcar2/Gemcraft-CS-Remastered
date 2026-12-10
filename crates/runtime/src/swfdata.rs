//! The game file's asset library: characters by id, timelines and the
//! symbol-class links.
//!
//! Tags are kept as parsed by the `swf` crate (the decompressed file lives for
//! the whole run); bitmaps and sounds are decoded later, when first used.
//! Each timeline is precomputed as one snapshot of its display list per
//! frame, so going to any frame is a direct comparison of two snapshots.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;
use swf::{CharacterId, Tag};

use crate::flash::geom::{CxForm, Mat, Rect};

pub enum Char {
    Shape(&'static swf::Shape),
    Morph(&'static swf::DefineMorphShape),
    Sprite(Timeline),
    Bitmap(BitmapSrc),
    EditText(&'static swf::EditText<'static>),
    Text(&'static swf::Text),
    Font(&'static swf::Font<'static>),
    Sound(&'static swf::Sound<'static>),
    Binary(&'static [u8]),
}

pub enum BitmapSrc {
    /// JPEG (DefineBits/JPEG2/JPEG3), maybe with a zlib alpha plane; the data
    /// may also be PNG or GIF, which DefineBitsJPEG2/3 allow
    Jpeg { data: &'static [u8], alpha: Option<&'static [u8]>, width: u32, height: u32, uses_tables: bool },
    Lossless(&'static swf::DefineBitsLossless<&'static [u8]>),
}

impl BitmapSrc {
    pub fn size(&self) -> (u32, u32) {
        match self {
            BitmapSrc::Jpeg { width, height, .. } => (*width, *height),
            BitmapSrc::Lossless(l) => (l.width as u32, l.height as u32),
        }
    }
}

/// One display-list entry of a timeline frame.
#[derive(Clone)]
pub struct Placed {
    pub depth: u16,
    pub id: CharacterId,
    /// frame index (0-based) where this instance was created; together with
    /// `id` it identifies the instance across frames
    pub born: u16,
    pub matrix: Mat,
    pub cxform: CxForm,
    pub name: Option<Box<str>>,
    pub clip_depth: u16,
    pub ratio: u16,
    pub blend: u8,
    pub filters: Option<&'static [swf::Filter]>,
    pub visible: bool,
    pub cache_as_bitmap: bool,
}

#[derive(Default)]
pub struct Frame {
    /// sorted by depth
    pub items: Vec<Placed>,
}

#[derive(Default)]
pub struct Timeline {
    pub frames: Vec<Frame>,
    /// (label, 1-based frame number), in file order
    pub labels: Vec<(String, u16)>,
    /// (scene name, 1-based first frame)
    pub scenes: Vec<(String, u16)>,
}

impl Timeline {
    pub fn total(&self) -> u16 {
        self.frames.len().max(1) as u16
    }
    pub fn label_frame(&self, l: &str) -> Option<u16> {
        self.labels.iter().find(|(n, _)| n == l).map(|(_, f)| *f)
    }
    pub fn frame(&self, f: u16) -> Option<&Frame> {
        self.frames.get(f.saturating_sub(1) as usize)
    }
}

pub struct Library {
    pub version: u8,
    pub stage_w: f64,
    pub stage_h: f64,
    pub frame_rate: f64,
    pub background: u32,
    pub chars: FxHashMap<CharacterId, Char>,
    pub main: Timeline,
    /// "pkg::Name" -> character id
    pub class_symbol: FxHashMap<String, CharacterId>,
    pub symbol_class: FxHashMap<CharacterId, String>,
    pub jpeg_tables: Option<&'static [u8]>,
    /// font name (and bold, italic) -> DefineFont id
    pub fonts: Vec<(String, bool, bool, CharacterId)>,
}

static mut LIB: Option<Library> = None;

pub fn lib() -> &'static Library {
    unsafe { (*std::ptr::addr_of!(LIB)).as_ref().expect("asset library not loaded") }
}

pub fn has_lib() -> bool {
    unsafe { (*std::ptr::addr_of!(LIB)).is_some() }
}

impl Library {
    pub fn get(&self, id: CharacterId) -> Option<&Char> {
        self.chars.get(&id)
    }
    pub fn timeline(&self, id: CharacterId) -> Option<&Timeline> {
        if id == 0 {
            return Some(&self.main);
        }
        match self.chars.get(&id) {
            Some(Char::Sprite(t)) => Some(t),
            _ => None,
        }
    }
    /// Local bounds of a character, in pixels.
    pub fn bounds(&self, id: CharacterId, ratio: u16) -> Rect {
        match self.chars.get(&id) {
            Some(Char::Shape(s)) => Rect::from_swf(&s.shape_bounds),
            Some(Char::Morph(m)) => {
                let a = Rect::from_swf(&m.start.shape_bounds);
                let b = Rect::from_swf(&m.end.shape_bounds);
                let t = ratio as f64 / 65535.0;
                Rect { x0: a.x0 + (b.x0 - a.x0) * t, y0: a.y0 + (b.y0 - a.y0) * t, x1: a.x1 + (b.x1 - a.x1) * t, y1: a.y1 + (b.y1 - a.y1) * t }
            }
            // a static text's bounds are in its own space already (its
            // matrix places the glyphs, which fall inside them)
            Some(Char::Text(t)) => Rect::from_swf(&t.bounds),
            Some(Char::EditText(e)) => Rect::from_swf(e.bounds()),
            Some(Char::Bitmap(b)) => {
                let (w, h) = b.size();
                Rect::xywh(0.0, 0.0, w as f64, h as f64)
            }
            _ => Rect::EMPTY,
        }
    }
}

fn swf_string(s: &swf::SwfStr, version: u8) -> String {
    s.to_string_lossy(swf::SwfStr::encoding_for_version(version))
}

/// Pixel size of JPEG, PNG or GIF data, without decoding it.
fn image_size(d: &[u8]) -> (u32, u32) {
    if d.starts_with(b"\x89PNG") && d.len() >= 24 {
        let w = u32::from_be_bytes([d[16], d[17], d[18], d[19]]);
        let h = u32::from_be_bytes([d[20], d[21], d[22], d[23]]);
        return (w, h);
    }
    if d.starts_with(b"GIF8") && d.len() >= 10 {
        return (u16::from_le_bytes([d[6], d[7]]) as u32, u16::from_le_bytes([d[8], d[9]]) as u32);
    }
    // JPEG: find a start-of-frame marker. Old SWFs may start with an extra
    // FFD9 FFD8 pair, which the scan simply walks over.
    let mut i = 0;
    while i + 9 < d.len() {
        if d[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = d[i + 1];
        if m == 0xD8 || m == 0xD9 || m == 0x01 || (0xD0..=0xD7).contains(&m) || m == 0xFF {
            i += if m == 0xFF { 1 } else { 2 };
            continue;
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let h = u16::from_be_bytes([d[i + 5], d[i + 6]]) as u32;
            let w = u16::from_be_bytes([d[i + 7], d[i + 8]]) as u32;
            return (w, h);
        }
        i += 2 + len;
    }
    (0, 0)
}

const BLEND_NORMAL: u8 = 0;

fn blend_code(b: swf::BlendMode) -> u8 {
    use swf::BlendMode::*;
    match b {
        Normal => BLEND_NORMAL,
        Layer => 1,
        Multiply => 2,
        Screen => 3,
        Lighten => 4,
        Darken => 5,
        Difference => 6,
        Add => 7,
        Subtract => 8,
        Invert => 9,
        Alpha => 10,
        Erase => 11,
        Overlay => 12,
        HardLight => 13,
    }
}

/// Build per-frame snapshots from a list of control tags.
fn build_timeline(tags: &'static [Tag<'static>], num_frames: u16, version: u8) -> Timeline {
    let mut tl = Timeline::default();
    let mut list: BTreeMap<u16, Placed> = BTreeMap::new();
    let mut frame: u16 = 0;
    for t in tags {
        match t {
            Tag::PlaceObject(p) => {
                let depth = p.depth;
                match p.action {
                    swf::PlaceObjectAction::Place(id) | swf::PlaceObjectAction::Replace(id) => {
                        let replace = matches!(p.action, swf::PlaceObjectAction::Replace(_));
                        let base = if replace { list.get(&depth).cloned() } else { None };
                        let mut e = base.unwrap_or(Placed {
                            depth,
                            id,
                            born: frame,
                            matrix: Mat::IDENTITY,
                            cxform: CxForm::IDENTITY,
                            name: None,
                            clip_depth: 0,
                            ratio: 0,
                            blend: BLEND_NORMAL,
                            filters: None,
                            visible: true,
                            cache_as_bitmap: false,
                        });
                        e.id = id;
                        e.born = frame;
                        apply_place(&mut e, p, version);
                        list.insert(depth, e);
                    }
                    swf::PlaceObjectAction::Modify => {
                        if let Some(e) = list.get_mut(&depth) {
                            apply_place(e, p, version);
                        }
                    }
                    swf::PlaceObjectAction::None => {}
                }
            }
            Tag::RemoveObject(r) => {
                list.remove(&r.depth);
            }
            Tag::FrameLabel(l) => tl.labels.push((swf_string(l.label, version), frame + 1)),
            Tag::ShowFrame => {
                tl.frames.push(Frame { items: list.values().cloned().collect() });
                frame += 1;
            }
            _ => {}
        }
    }
    // a timeline always has at least its declared frame count
    while tl.frames.len() < num_frames as usize {
        tl.frames.push(Frame { items: list.values().cloned().collect() });
    }
    tl
}

fn apply_place(e: &mut Placed, p: &'static swf::PlaceObject<'static>, version: u8) {
    if let Some(m) = &p.matrix {
        e.matrix = Mat::from_swf(m);
    }
    if let Some(c) = &p.color_transform {
        e.cxform = CxForm::from_swf(c);
    }
    if let Some(r) = p.ratio {
        e.ratio = r;
    }
    if let Some(n) = p.name {
        e.name = Some(swf_string(n, version).into_boxed_str());
    }
    if let Some(c) = p.clip_depth {
        e.clip_depth = c;
    }
    if let Some(b) = p.blend_mode {
        e.blend = blend_code(b);
    }
    if let Some(f) = &p.filters {
        e.filters = Some(&f[..]);
    }
    if let Some(v) = p.is_visible {
        e.visible = v;
    }
    if let Some(c) = p.is_bitmap_cached {
        e.cache_as_bitmap = c;
    }
}

/// Index the game file's assets. Must run before the game's code.
pub fn load(swf: &'static swf::Swf<'static>) {
    let h = &swf.header;
    let version = h.version();
    let sz = h.stage_size();
    let mut l = Library {
        version,
        stage_w: (sz.x_max - sz.x_min).to_pixels(),
        stage_h: (sz.y_max - sz.y_min).to_pixels(),
        frame_rate: h.frame_rate().to_f64(),
        background: 0xFFFFFF,
        chars: FxHashMap::default(),
        main: build_timeline(&swf.tags, h.num_frames(), version),
        class_symbol: FxHashMap::default(),
        symbol_class: FxHashMap::default(),
        jpeg_tables: None,
        fonts: Vec::new(),
    };
    for t in &swf.tags {
        match t {
            Tag::DefineShape(s) => {
                l.chars.insert(s.id, Char::Shape(s));
            }
            Tag::DefineMorphShape(m) => {
                l.chars.insert(m.id, Char::Morph(m));
            }
            Tag::DefineSprite(s) => {
                l.chars.insert(s.id, Char::Sprite(build_timeline(&s.tags, s.num_frames, version)));
            }
            Tag::DefineBits { id, jpeg_data } | Tag::DefineBitsJpeg2 { id, jpeg_data } => {
                let (width, height) = image_size(jpeg_data);
                let uses_tables = matches!(t, Tag::DefineBits { .. });
                l.chars.insert(
                    *id,
                    Char::Bitmap(BitmapSrc::Jpeg { data: jpeg_data, alpha: None, width, height, uses_tables }),
                );
            }
            Tag::DefineBitsJpeg3(j) => {
                let (width, height) = image_size(j.data);
                let alpha = if j.alpha_data.is_empty() { None } else { Some(j.alpha_data) };
                l.chars.insert(
                    j.id,
                    Char::Bitmap(BitmapSrc::Jpeg { data: j.data, alpha, width, height, uses_tables: false }),
                );
            }
            Tag::DefineBitsLossless(b) => {
                l.chars.insert(b.id, Char::Bitmap(BitmapSrc::Lossless(b)));
            }
            Tag::JpegTables(j) => l.jpeg_tables = Some(j),
            Tag::DefineEditText(e) => {
                l.chars.insert(e.id(), Char::EditText(e));
            }
            Tag::DefineText(t) | Tag::DefineText2(t) => {
                l.chars.insert(t.id, Char::Text(t));
            }
            Tag::DefineFont2(f) => {
                let name = swf_string(f.name, version);
                let bold = f.flags.contains(swf::FontFlag::IS_BOLD);
                let italic = f.flags.contains(swf::FontFlag::IS_ITALIC);
                l.fonts.push((name, bold, italic, f.id));
                l.chars.insert(f.id, Char::Font(f));
            }
            Tag::DefineSound(s) => {
                l.chars.insert(s.id, Char::Sound(s));
            }
            Tag::DefineBinaryData(b) => {
                l.chars.insert(b.id, Char::Binary(b.data));
            }
            Tag::SetBackgroundColor(c) => {
                l.background = ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
            }
            Tag::SymbolClass(links) => {
                for k in links {
                    let n = swf_string(k.class_name, version);
                    let full = match n.rsplit_once('.') {
                        Some((pkg, name)) => format!("{pkg}::{name}"),
                        None => n,
                    };
                    l.class_symbol.insert(full.clone(), k.id);
                    l.symbol_class.insert(k.id, full);
                }
            }
            Tag::DefineSceneAndFrameLabelData(d) => {
                for s in &d.scenes {
                    l.main.scenes.push((swf_string(s.label, version), s.frame_num as u16 + 1));
                }
                if l.main.labels.is_empty() {
                    for f in &d.frame_labels {
                        l.main.labels.push((swf_string(f.label, version), f.frame_num as u16 + 1));
                    }
                }
            }
            _ => {}
        }
    }
    unsafe { *std::ptr::addr_of_mut!(LIB) = Some(l) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_and_gif_sizes() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 32]);
        assert_eq!(image_size(&png), (256, 32));
        assert_eq!(image_size(b"GIF89a\x10\x00\x08\x00"), (16, 8));
    }

    #[test]
    fn jpeg_sof_size() {
        // SOI, APP0 (len 4), SOF0 with height 7, width 9
        let d = [0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 11, 8, 0, 7, 0, 9, 1, 0, 0, 0, 0];
        assert_eq!(image_size(&d), (9, 7));
    }
}
