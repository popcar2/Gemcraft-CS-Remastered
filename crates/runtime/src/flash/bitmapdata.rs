//! flash.display.BitmapData: pixel storage and the pixel-level API.
//!
//! Pixels are kept premultiplied (0xAARRGGBB), as Flash keeps them, so the
//! values the game reads back go through the same rounding. Library bitmaps
//! are decoded on first use.
//!
//! High resolution: when the output is larger than the stage, a bitmap the
//! game draws vectors or text into also gets a copy at S times its size
//! (`Hi`), used only for display. The logical pixels stay exactly what
//! Flash computes, and every read goes to them. Operations keep the copy in
//! step: drawing, fills, copies and filters work on it at full resolution;
//! anything else rewrites the changed area from the logical pixels, or
//! drops the copy.

use std::io::Read;

use super::geom::{self, CxForm};
use super::*;
use crate::native_any;
use crate::render::filters::Filter;
use crate::render::raster::IRect;
use crate::render::work::{self, Band, Input, Mark, Plane, Source};
use crate::swfdata::{lib, BitmapSrc, Char};

pub struct BmpData {
    pub w: u32,
    pub h: u32,
    pub transparent: bool,
    px: Plane,
    /// library bitmap not decoded yet
    pending: Option<u16>,
    pub disposed: bool,
    pub locked: bool,
    /// bumped on every change (render caches compare it)
    pub version: u64,
    /// the high-resolution copy, if any
    pub hi: Option<Box<Hi>>,
    /// the part holding non-transparent pixels, (x0, y0, x1, y1), as the
    /// renderer last found it (see `render::prepare`); None: all of it
    pub content: Option<[i32; 4]>,
    /// the version `content` was found for (0: never)
    pub content_ver: u64,
    /// clear tiles of the logical pixels (as Hi::clear)
    clear_lo: Option<Vec<bool>>,
    /// how the pixels were made since the bitmap was last cleared, when
    /// that was only copyPixels and fillRect (the GPU renderer redraws
    /// them, moving each sprite between game frames)
    pub log: Option<Box<SpriteLog>>,
    /// the pixels and the copy are out of date: they are what replaying
    /// `log` gives. While the GPU renderer draws a bitmap from its log
    /// nothing reads them, so copyPixels and fillRect only log until a
    /// reader asks (materialize).
    lazy: bool,
    /// in LAZY (see there)
    in_lazy: bool,
    /// LAZY_GEN when an operation logged on an out-of-date copy read this
    /// bitmap: before it changes, those copies are brought up to date
    feeds_gen: u64,
    /// parts holding an object drawn turned (see Turn)
    pub turns: Turns,
    /// the version the GPU renderer last sent (0: send all of it), and the
    /// logical rectangles changed since (see `changed` and `take_changes`)
    sent_ver: u64,
    changes: Vec<[i32; 4]>,
    /// the version it was made with: until it changes, every pixel is the
    /// same
    born: u64,
    /// made at the output's own pixels: never gets a high-resolution copy
    /// (see `at_output_size`)
    exact: bool,
}

thread_local! {
    static AT_OUTPUT_SIZE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`: the bitmaps it makes are for the output's own pixels, one to
/// one (the game's info and floater panels, see
/// remaster::sync_projector_zoom). A finer copy of one would only be shrunk
/// again, which softens the text and costs time.
pub fn at_output_size<T>(f: impl FnOnce() -> T) -> T {
    let before = AT_OUTPUT_SIZE.replace(true);
    let r = f();
    AT_OUTPUT_SIZE.set(before);
    r
}

/// Most changed rectangles remembered between two sends to the GPU; more
/// are joined into one.
const CHANGES_MAX: usize = 24;

/// A part of a bitmap holding a drawing of an object turned by `angle`
/// (radians, Flash's sense) about `pivot` (this bitmap's pixels): what
/// draw() with a rotating matrix made, followed through copyPixels. Sprite
/// sheets of pre-turned frames are made this way; the GPU renderer uses
/// it to turn such sprites smoothly instead of stepping frame to frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    /// (x0, y0, x1, y1)
    pub rect: (i32, i32, i32, i32),
    /// the object drawn (its address)
    pub key: usize,
    pub angle: f64,
    pub pivot: (f64, f64),
}

/// A bitmap's turned parts. Any change to any bitmap's moves TURNS_GEN on,
/// so that what the renderer looked up in them holds until then.
#[derive(Default)]
pub struct Turns(Vec<Turn>);

static TURNS_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn turns_gen() -> u64 {
    TURNS_GEN.load(std::sync::atomic::Ordering::Relaxed)
}

impl std::ops::Deref for Turns {
    type Target = Vec<Turn>;
    fn deref(&self) -> &Vec<Turn> {
        &self.0
    }
}

impl std::ops::DerefMut for Turns {
    fn deref_mut(&mut self) -> &mut Vec<Turn> {
        TURNS_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        &mut self.0
    }
}

impl Clone for Turns {
    fn clone(&self) -> Turns {
        let mut t = Turns::default();
        if !self.is_empty() {
            t.extend_from_slice(&self.0);
        }
        t
    }
}

impl Drop for Turns {
    fn drop(&mut self) {
        // (another bitmap may get this one's address)
        if !self.0.is_empty() {
            TURNS_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Most turned parts a bitmap keeps track of.
const TURNS_MAX: usize = 512;

fn overlaps(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

impl BmpData {
    /// Pixels held: (logical, copy).
    pub fn memory(&self) -> (usize, usize) {
        (self.px.size(), self.hi.as_ref().map_or(0, |h| h.px.size()))
    }

    /// The part (x0, y0, x1, y1) was written over.
    fn forget_turns(&mut self, r: (i32, i32, i32, i32)) {
        if self.turns.iter().any(|t| overlaps(t.rect, r)) {
            self.turns.retain(|t| !overlaps(t.rect, r));
        }
    }

    /// The turned part holding all of (x, y, w, h), if any.
    pub fn turn_at(&self, x: i32, y: i32, w: i32, h: i32) -> Option<&Turn> {
        self.turns.iter().find(|t| t.rect.0 <= x && t.rect.1 <= y && t.rect.2 >= x + w && t.rect.3 >= y + h)
    }

    /// copyPixels of `src`'s (sx, sy, w, h) to (dx, dy) (clipped): the
    /// turned parts come along. Not kept for bitmaps with a sprite log
    /// (the renderer reads their sources instead).
    fn copy_turns(&mut self, src: &BmpData, (sx, sy, w, h): (i32, i32, i32, i32), (dx, dy): (i32, i32)) {
        let r = (dx, dy, dx + w, dy + h);
        self.forget_turns(r);
        if self.log.is_some() || src.turns.is_empty() {
            return;
        }
        let (ox, oy) = (dx - sx, dy - sy);
        for t in src.turns.iter() {
            let c = (t.rect.0.max(sx), t.rect.1.max(sy), t.rect.2.min(sx + w), t.rect.3.min(sy + h));
            if c.0 >= c.2 || c.1 >= c.3 || self.turns.len() >= TURNS_MAX {
                continue;
            }
            self.turns.push(Turn { rect: (c.0 + ox, c.1 + oy, c.2 + ox, c.3 + oy), pivot: (t.pivot.0 + ox as f64, t.pivot.1 + oy as f64), ..*t });
        }
    }
}

thread_local! {
    /// bitmaps whose copies may be out of date (lazy)
    static LAZY: std::cell::RefCell<Vec<*mut BmpData>> = const { std::cell::RefCell::new(Vec::new()) };
    static LAZY_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

impl Drop for BmpData {
    fn drop(&mut self) {
        if self.in_lazy {
            let me = self as *mut BmpData;
            let _ = LAZY.try_with(|l| l.borrow_mut().retain(|&p| p != me));
        }
    }
}

/// Bring every out-of-date copy up to date (a bitmap their logs read is
/// about to change).
#[inline(never)]
fn materialize_all() {
    LAZY_GEN.with(|g| g.set(g.get() + 1));
    let v = LAZY.with(|l| std::mem::take(&mut *l.borrow_mut()));
    for p in v {
        let b = unsafe { &mut *p };
        b.in_lazy = false;
        b.materialize();
    }
}

/// What a bitmap holds as a list of operations since it was last cleared.
pub struct SpriteLog {
    /// unique per clear
    pub epoch: u64,
    /// the color it was cleared to (premultiplied)
    pub fill: u32,
    pub ops: Vec<LogOp>,
    /// the game frame it was cleared in
    born: u64,
}

thread_local! {
    /// counts game frames (next_frame)
    pub static FRAME: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// draw and applyFilter calls of this game frame
    static MADE: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// A game frame begins.
pub fn next_frame() {
    FRAME.with(|f| f.set(f.get() + 1));
    MADE.with(|m| m.set((0, 0)));
}

/// Did the game spend this frame making pictures, as it does while it
/// loads? (A step of its loading makes 32 drawings or more and filters
/// some; a frame of play at most half as many, rarely with a filter.)
pub fn made_pictures() -> bool {
    let (draws, filters) = MADE.with(|m| m.get());
    draws >= 32 && filters >= 1
}

/// Game frames a log may grow for. Logs are for bitmaps the game clears and
/// draws again every frame; one still drawn on long after it was cleared
/// is a picture being added to (a panel redrawn in place, marks on the
/// ground), and its log would grow for as long as the battle lasts, all of
/// it read again every frame. Such a bitmap goes back to plain pixels.
const LOG_FRAMES: u64 = 8;

/// One operation of a sprite log, clipped to both bitmaps.
#[derive(Clone, Copy)]
pub enum LogOp {
    /// copyPixels of the source's (sx, sy, w, h) to (dx, dy); the sources
    /// are BitmapData objects (kept alive by the log)
    /// (`vers`: the versions of the source and alpha bitmaps then)
    Copy { src: Val, sx: i32, sy: i32, w: i32, h: i32, dx: i32, dy: i32, blend: bool, alpha: Option<(Val, i32, i32)>, vers: (u64, u64) },
    /// fillRect (x0, y0, x1, y1) with a premultiplied color
    Fill { x0: i32, y0: i32, x1: i32, y1: i32, c: u32 },
}

/// Most operations a log keeps; beyond that the bitmap is sent as pixels.
const LOG_MAX: usize = 1 << 16;

/// fillRect's work on the pixels and the copy (none while they wait: lazy).
fn fill_px(b: &mut BmpData, x0: i32, y0: i32, x1: i32, y1: i32, c: u32) {
    if b.waits() || x0 >= x1 || y0 >= y1 {
        return;
    }
    if fill_async(b, x0, y0, x1, y1, c, false) {
        return;
    }
    if b.hi.is_some() {
        hi_queue(b, false, None, HiOp::Fill { i0: x0, j0: y0, i1: x1, j1: y1, c });
    } else {
        let bw = b.w;
        let px = b.pixels();
        for py in y0..y1 {
            let row = (py as u32 * bw) as usize;
            px[row + x0 as usize..row + x1 as usize].fill(c);
        }
        b.dirty_lo(x0, y0, x1, y1);
    }
    // the copy's pixels over the rectangle all take the same color
    if let Some(hi) = b.hi.as_deref() {
        let (i0, j0, i1, j1) = hi.rect(x0, y0, x1, y1);
        if i0 < i1 && j0 < j1 {
            hi_queue(b, true, None, HiOp::Fill { i0, j0, i1, j1, c });
        }
    }
}

/// What `sample_run` found for a copy: where the pixels go and the source
/// columns and rows they come from.
struct CopyRows {
    ci: i32,
    rj: i32,
    cols: Vec<u32>,
    rows: Vec<u32>,
    /// the columns are side by side
    run: bool,
    blend: bool,
    transparent: bool,
}

impl CopyRows {
    /// HiOp::Copy's work as a row operation.
    fn draw(&self, to: &mut Band, from: &Source) {
        let w = self.cols.len() as i32;
        for j in self.rj.max(to.y0)..(self.rj + self.rows.len() as i32).min(to.y1) {
            let srow = from.row(self.rows[(j - self.rj) as usize] as i32);
            let d = to.row(j, self.ci, self.ci + w);
            if self.run {
                put_slice(d, &srow[self.cols[0] as usize..][..w as usize], self.blend, self.transparent);
            } else {
                put_row(d, self.cols.iter().map(|&c| srow[c as usize]), self.blend, self.transparent);
            }
        }
    }
}

/// The same pixels again (made by a task if tasks are at work on them).
fn copy_plane(src: &mut Plane, size: (u32, u32)) -> Plane {
    if !src.busy() {
        return src.to_vec().into();
    }
    let mut p = Plane::from(vec![0u32; src.size()]);
    let op = |to: &mut Band, from: &[Source]| (to.y0..to.y1).for_each(|y| to.row(y, 0, to.w).copy_from_slice(from[0].row(y)));
    work::rows(&mut p, size, &mut [(src, size)], (size.0 * size.1) as usize, false, Box::new(op));
    p
}

/// fill_px for a bitmap with tasks at work on it: the fill joins them, or
/// starts on new pixels when it covers everything. `always`: also when no
/// task is at work on it.
fn fill_async(b: &mut BmpData, x0: i32, y0: i32, x1: i32, y1: i32, c: u32, always: bool) -> bool {
    let busy_hi = b.hi.as_deref_mut().is_some_and(|h| h.px.busy());
    if !always && !busy_hi && !b.px.busy() {
        return false;
    }
    flush_hi();
    b.decode();
    let (w, h) = (b.w, b.h);
    let fill = |p: &mut Plane, (w, h): (u32, u32), (i0, j0, i1, j1): (i32, i32, i32, i32), urgent: bool| {
        if i0 >= i1 || j0 >= j1 {
            return;
        }
        if (i0, j0, i1, j1) == (0, 0, w as i32, h as i32) {
            return work::clear(p, (w, h), c, urgent);
        }
        let op = move |to: &mut Band, _: &[Source]| (j0.max(to.y0)..j1.min(to.y1)).for_each(|j| to.row(j, i0, i1).fill(c));
        let mark = Mark { id: [c, i0 as u32, j0 as u32, i1 as u32, j1 as u32].iter().fold(4, |h, &v| work::mix(h, v as u64)), y0: j0, y1: j1 };
        work::rows_marked(p, (w, h), &mut [], (i1 - i0) as usize * (j1 - j0) as usize, urgent, Some(mark), Box::new(op));
    };
    b.clear_lo = None;
    if always || b.px.busy() {
        fill(&mut b.px, (w, h), (x0, y0, x1, y1), true);
    } else {
        let px = &mut b.px[..];
        for py in y0..y1 {
            let row = (py as u32 * w) as usize;
            px[row + x0 as usize..row + x1 as usize].fill(c);
        }
    }
    if let Some(hi) = b.hi.as_deref_mut() {
        hi.clear = None;
        let r = hi.rect(x0, y0, x1, y1);
        fill(&mut hi.px, (hi.w, hi.h), r, false);
    }
    true
}

/// GCCS_LAZY_VERIFY: bitmaps whose pixels could wait are kept up to date
/// too, and each replay is compared with them.
fn lazy_verify() -> bool {
    crate::log::env_flag!("GCCS_LAZY_VERIFY")
}

/// GCCS_NO_LAZY: keep every bitmap's pixels up to date (see BmpData::lazy).
fn lazy_off() -> bool {
    crate::log::env_flag!("GCCS_NO_LAZY")
}

fn next_epoch() -> u64 {
    static E: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    E.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A copy of a bitmap's pixels at a higher resolution, for display.
pub struct Hi {
    pub w: u32,
    pub h: u32,
    /// copy pixels per logical pixel, across and down
    pub sx: f64,
    pub sy: f64,
    pub px: Plane,
    /// tiles (CLEAR_TILE pixels square) known to hold only 0, so clearing
    /// them again can be skipped; None: nothing known. Only fillRect and
    /// copyPixels keep it; every other change forgets it (touch*).
    pub clear: Option<Vec<bool>>,
}

const CLEAR_TILE: i32 = 32;

/// Clear tiles of a w x h plane.
fn tiles(w: u32, h: u32) -> usize {
    (w as usize).div_ceil(CLEAR_TILE as usize) * (h as usize).div_ceil(CLEAR_TILE as usize)
}

/// A copy's pixels and clear tiles, shared by threads that each work on
/// their own rows (bands a whole number of tiles high).
#[derive(Clone, Copy)]
struct HiRaw {
    px: *mut u32,
    w: i32,
    h: i32,
    /// clear tiles, or null
    clear: *mut bool,
    ta: usize,
}
unsafe impl Send for HiRaw {}
unsafe impl Sync for HiRaw {}

impl HiRaw {
    fn of(px: &mut [u32], w: u32, h: u32, clear: &mut Option<Vec<bool>>, want_clear: bool) -> HiRaw {
        if want_clear && clear.is_none() {
            *clear = Some(vec![false; tiles(w, h)]);
        }
        let ta = (w as usize).div_ceil(CLEAR_TILE as usize);
        HiRaw { px: px.as_mut_ptr(), w: w as i32, h: h as i32, clear: clear.as_mut().map_or(std::ptr::null_mut(), |c| c.as_mut_ptr()), ta }
    }

    /// Row j, columns i0..i1.
    #[allow(clippy::mut_from_ref)]
    unsafe fn row(&self, j: i32, i0: i32, i1: i32) -> &mut [u32] {
        std::slice::from_raw_parts_mut(self.px.add(j as usize * self.w as usize + i0 as usize), (i1 - i0) as usize)
    }

    unsafe fn dirty(&self, i0: i32, j0: i32, i1: i32, j1: i32) {
        if self.clear.is_null() || i0 >= i1 || j0 >= j1 {
            return;
        }
        for ty in j0 / CLEAR_TILE..=(j1 - 1) / CLEAR_TILE {
            for tx in i0 / CLEAR_TILE..=(i1 - 1) / CLEAR_TILE {
                *self.clear.add(ty as usize * self.ta + tx as usize) = false;
            }
        }
    }

    /// Fill pixels (i0, j0, i1, j1), clipped, with c, skipping tiles known
    /// to be clear when c is 0. Rows j0..j1 must not cut a tile in two
    /// unless the rectangle itself does.
    unsafe fn fill(&self, i0: i32, j0: i32, i1: i32, j1: i32, c: u32) {
        if i0 >= i1 || j0 >= j1 {
            return;
        }
        if c != 0 || self.clear.is_null() {
            self.dirty(i0, j0, i1, j1);
            for j in j0..j1 {
                self.row(j, i0, i1).fill(c);
            }
            return;
        }
        let clear = |tx: i32, ty: i32| self.clear.add(ty as usize * self.ta + tx as usize);
        for ty in j0 / CLEAR_TILE..=(j1 - 1) / CLEAR_TILE {
            let (ty0, ty1) = (ty * CLEAR_TILE, ((ty + 1) * CLEAR_TILE).min(self.h));
            let (r0, r1) = (ty0.max(j0), ty1.min(j1));
            let rows_whole = r0 == ty0 && r1 == ty1;
            let mut tx = i0 / CLEAR_TILE;
            let last = (i1 - 1) / CLEAR_TILE;
            while tx <= last {
                if *clear(tx, ty) {
                    tx += 1;
                    continue;
                }
                // a run of tiles not known clear
                let start = tx;
                while tx <= last && !*clear(tx, ty) {
                    let (tx0, tx1) = (tx * CLEAR_TILE, ((tx + 1) * CLEAR_TILE).min(self.w));
                    if rows_whole && tx0 >= i0 && tx1 <= i1 {
                        *clear(tx, ty) = true;
                    }
                    tx += 1;
                }
                let (c0, c1) = ((start * CLEAR_TILE).max(i0), (tx * CLEAR_TILE).min(self.w).min(i1));
                for j in r0..r1 {
                    self.row(j, c0, c1).fill(0);
                }
            }
        }
    }
}

// ------------------------------------------------------- deferred copy work
//
// copyPixels and fillRect on bitmaps with copies change the logical pixels
// at once but queue the copy's part, which runs on the render pool in bands
// of the destination, each band applying the operations in order (so the
// pixels are those of running them one by one). The queue belongs to the
// game thread and runs before anything else looks at a bitmap (bmp(),
// bmp_ptr()), at the end of each frame, and before an operation that would
// read a queued destination or write a queued source.

enum HiOp {
    Copy { src: *const u32, s_w: usize, ci: i32, rj: i32, cols: Vec<u32>, rows: Vec<u32>, run: bool, blend: bool, transparent: bool },
    Fill { i0: i32, j0: i32, i1: i32, j1: i32, c: u32 },
}

/// Copy operations hold pointers into bitmaps that stay put until the queue
/// has run (see hi_order and the flush points).
unsafe impl Sync for HiOp {}

#[derive(Default)]
struct HiQueue {
    ops: Vec<(usize, HiOp)>,
    /// destinations (bitmap, copy or logical pixels), as ops index them
    dsts: Vec<((*const BmpData, bool), HiRaw)>,
    srcs: Vec<*const BmpData>,
}

thread_local! {
    static HIQ: std::cell::RefCell<HiQueue> = Default::default();
    /// is there work in HIQ or SET?
    static HIQ_ANY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Pixels set one by one whose part of the copy is still to be made.
    static SET: std::cell::RefCell<SetPixels> = const { std::cell::RefCell::new(SetPixels { of: std::ptr::null_mut(), rects: Vec::new() }) };
}

/// The game makes some battlefields' ground pixel by pixel (getPixel32 and
/// setPixel32 over all of it): the copy is made from the pixels when the
/// loop is done with them, not again for each one.
struct SetPixels {
    of: *mut BmpData,
    /// what was set (x0, y0, x1, y1): pixels side by side, in the order they
    /// are set, are joined into lines and the lines into rectangles, so that
    /// nothing in between counts as set
    rects: Vec<(i32, i32, i32, i32)>,
}

/// `r` and `s` as one, if `s` continues `r`.
fn join(r: (i32, i32, i32, i32), s: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let right = (r.1, r.3) == (s.1, s.3) && r.2 == s.0;
    let below = (r.0, r.2) == (s.0, s.2) && r.3 == s.1;
    (right || below).then_some((r.0, r.1, s.2, s.3))
}

impl SetPixels {
    fn add(&mut self, x: i32, y: i32) {
        let p = (x, y, x + 1, y + 1);
        let n = self.rects.len();
        let Some(&last) = self.rects.last() else { return self.rects.push(p) };
        if (last.0..last.2).contains(&x) && (last.1..last.3).contains(&y) {
            return;
        }
        // a rectangle grows by whole lines only: the pixel starts the next
        if (last.2 - last.0 == 1 || last.3 - last.1 == 1) && join(last, p).is_some() {
            // (a line that has its full length joins the rectangle first)
            self.rects[n - 1] = join(last, p).unwrap();
            return;
        }
        self.settle();
        self.rects.push(p);
    }

    /// Join the last line to the rectangle before it.
    fn settle(&mut self) {
        if let [.., a, b] = self.rects[..] {
            if let Some(r) = join(a, b) {
                self.rects.pop();
                *self.rects.last_mut().unwrap() = r;
            }
        }
    }
}

/// The copy's part of the pixels set so far.
#[inline(never)]
fn flush_set() {
    let (of, mut rects) = SET.with(|s| {
        let mut s = s.borrow_mut();
        s.settle();
        (std::mem::replace(&mut s.of, std::ptr::null_mut()), std::mem::take(&mut s.rects))
    });
    if of.is_null() {
        return;
    }
    // (a bitmap runs flush_hi() before it goes away)
    let b = unsafe { &mut *of };
    for (x0, y0, x1, y1) in rects.drain(..) {
        b.resync(x0, y0, x1, y1);
    }
    SET.with(|s| s.borrow_mut().rects = rects);
}

/// Rows per band of deferred work.
const HI_BAND: i32 = CLEAR_TILE * 2;

/// Run the queued copy work (see above).
#[inline]
pub fn flush_hi() {
    if HIQ_ANY.with(|a| a.get()) {
        flush_hi_now();
    }
}

#[inline(never)]
fn flush_hi_now() {
    HIQ_ANY.with(|a| a.set(false));
    flush_queue();
    flush_set();
}

/// Run the queue, for a reader of the logical pixels alone.
fn flush_queue() {
    if HIQ.with(|q| q.borrow().ops.is_empty()) {
        return;
    }
    let q = HIQ.with(|q| std::mem::take(&mut *q.borrow_mut()));
    let mut items = Vec::new();
    for (k, (_, raw)) in q.dsts.iter().enumerate() {
        for b in 0..(raw.h + HI_BAND - 1) / HI_BAND {
            items.push((k, b * HI_BAND));
        }
    }
    if crate::log::env_flag!("GCCS_HIQ_STATS") {
        hiq_stats(&q);
    }
    let ops = &q.ops;
    let dsts: Vec<HiRaw> = q.dsts.iter().map(|d| d.1).collect();
    let run = |it: usize| {
        let (k, b0) = items[it];
        let raw = dsts[k];
        let b1 = (b0 + HI_BAND).min(raw.h);
        for (d, op) in ops {
            if *d == k {
                // bands are whole tiles: no two threads share one
                unsafe { run_op(&raw, op, b0, b1) };
            }
        }
    };
    if items.len() <= 1 || q.ops.len() < 4 {
        (0..items.len()).for_each(run);
    } else {
        crate::render::pool::par_for(items.len(), 1, &|r| r.for_each(run));
    }
}

/// GCCS_HIQ_STATS: pixels the queue wrote, by destination, every 30 frames.
fn hiq_stats(q: &HiQueue) {
    thread_local! {
        static S: std::cell::RefCell<(u32, std::collections::BTreeMap<(i32, i32, bool, bool), (u64, u64)>)> = Default::default();
    }
    S.with(|s| {
        let mut s = s.borrow_mut();
        for (k, op) in &q.ops {
            let (_, raw) = &q.dsts[*k];
            let hi = q.dsts[*k].0 .1;
            let (fill, n) = match op {
                HiOp::Fill { i0, j0, i1, j1, .. } => (true, ((i1 - i0) * (j1 - j0)) as u64),
                HiOp::Copy { cols, rows, .. } => (false, (cols.len() * rows.len()) as u64),
            };
            let e = s.1.entry((raw.w, raw.h, hi, fill)).or_default();
            e.0 += 1;
            e.1 += n;
        }
        s.0 += 1;
        if s.0 % 300 == 0 {
            for ((w, h, hi, fill), (n, px)) in std::mem::take(&mut s.1) {
                eprintln!("[hiq] {w}x{h} {} {}: {n} ops, {:.1} Mpx", if hi { "copy" } else { "logical" }, if fill { "fill" } else { "copyPixels" }, px as f64 / 1e6);
            }
        }
    });
}

/// One queued operation, on rows b0..b1 of its destination.
unsafe fn run_op(raw: &HiRaw, op: &HiOp, b0: i32, b1: i32) {
    match op {
        HiOp::Fill { i0, j0, i1, j1, c } => raw.fill(*i0, (*j0).max(b0), *i1, (*j1).min(b1), *c),
        HiOp::Copy { src, s_w, ci, rj, cols, rows, run, blend, transparent } => {
            let k0 = (b0 - rj).max(0) as usize;
            let k1 = ((b1 - rj).max(0) as usize).min(rows.len());
            if k0 >= k1 {
                return;
            }
            let w = cols.len() as i32;
            raw.dirty(*ci, rj + k0 as i32, ci + w, rj + k1 as i32);
            for k in k0..k1 {
                let srow = std::slice::from_raw_parts(src.add(rows[k] as usize * s_w), *s_w);
                let d = raw.row(rj + k as i32, *ci, ci + w);
                if *run {
                    put_slice(d, &srow[cols[0] as usize..][..w as usize], *blend, *transparent);
                } else {
                    put_row(d, cols.iter().map(|&c| srow[c as usize]), *blend, *transparent);
                }
            }
        }
    }
}

/// Drop the queued work on `b` (its pixels are all to be made again).
fn hiq_forget(b: *const BmpData) {
    if !HIQ_ANY.with(|a| a.get()) {
        return;
    }
    HIQ.with(|q| {
        let mut q = q.borrow_mut();
        let q = &mut *q;
        let dsts = &q.dsts;
        q.ops.retain(|(k, _)| dsts[*k].0 .0 != b);
    });
}

/// Before an operation writing `dst` (and reading `src`): run the queue if
/// it reads `dst` or writes `src`.
fn hi_order(dst: *const BmpData, src: Option<*const BmpData>) {
    if !HIQ_ANY.with(|a| a.get()) {
        return;
    }
    let clash = HIQ.with(|q| {
        let q = q.borrow();
        !SET.with(|s| s.borrow().of).is_null() || q.srcs.contains(&dst) || src.is_some_and(|s| q.dsts.iter().any(|d| d.0 .0 == s))
    });
    if clash {
        flush_hi_now();
    }
}

/// Queue `op` on the copy of `dst` (hi) or on its logical pixels.
fn hi_queue(dst: &mut BmpData, hi: bool, src: Option<*const BmpData>, op: HiOp) {
    let key = (dst as *const BmpData, hi);
    let want_clear = matches!(op, HiOp::Fill { c: 0, .. });
    let raw = if hi {
        let h = dst.hi.as_deref_mut().unwrap();
        HiRaw::of(&mut h.px, h.w, h.h, &mut h.clear, want_clear)
    } else {
        dst.pixels();
        HiRaw::of(&mut dst.px, dst.w, dst.h, &mut dst.clear_lo, want_clear)
    };
    HIQ.with(|q| {
        let mut q = q.borrow_mut();
        let k = match q.dsts.iter().position(|d| d.0 == key) {
            Some(k) => {
                q.dsts[k].1 = raw;
                k
            }
            None => {
                q.dsts.push((key, raw));
                q.dsts.len() - 1
            }
        };
        if let Some(s) = src {
            if !q.srcs.contains(&s) {
                q.srcs.push(s);
            }
        }
        q.ops.push((k, op));
    });
    HIQ_ANY.with(|a| a.set(true));
}

/// Memory held by all copies.
static HI_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Pixel memory given to new bitmaps and copies since the last
/// collection: bitmaps the game has let go are freed only by a
/// collection, which counts objects, not pixels. The game makes its info
/// panel as a new bitmap every frame while it is shown: their dead copies
/// filled the budget, and the next panel got none (drawn at 1x, blurred).
static PX_SINCE_GC: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// GCCS_TRACE_HI: copies made since the last collection, by logical size.
static HI_MADE: std::sync::Mutex<Vec<((u32, u32), usize)>> = std::sync::Mutex::new(Vec::new());

fn hi_made(w: u32, h: u32) {
    if crate::log::env_flag!("GCCS_TRACE_HI") {
        let mut m = HI_MADE.lock().unwrap();
        match m.iter_mut().find(|e| e.0 == (w, h)) {
            Some(e) => e.1 += 1,
            None => m.push(((w, h), 1)),
        }
    }
}

fn hi_added(bytes: usize) {
    HI_BYTES.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    HI_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    PX_SINCE_GC.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// Whether a collection is due for the pixels' sake: a quarter of the
/// copies' smallest budget made since the last one (a larger one is for
/// copies in use, not for more dead ones), or the budget nearly full.
pub fn hi_pressure() -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    let (since, used, budget) = (PX_SINCE_GC.load(Relaxed), HI_BYTES.load(Relaxed), hi_budget());
    since >= budget.min(HI_BUDGET << 20) / 4 || (since >= 16 << 20 && used + budget / 8 > budget)
}

/// A collection ran.
pub fn hi_collected() {
    if crate::log::env_flag!("GCCS_TRACE_HI") {
        use std::sync::atomic::Ordering::Relaxed;
        let mut m = std::mem::take(&mut *HI_MADE.lock().unwrap());
        m.sort_by(|a, b| b.1.cmp(&a.1));
        m.truncate(8);
        eprintln!("[hi] collection: {} MiB of pixels made since the last, {} MiB held; most made: {m:?}", PX_SINCE_GC.load(Relaxed) >> 20, HI_BYTES.load(Relaxed) >> 20);
    }
    PX_SINCE_GC.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Memory all copies may hold, in MiB, for a screen up to 2560x1440.
const HI_BUDGET: usize = 1536;

/// Memory all copies may hold: GCCS_HI_BUDGET_MB, else HI_BUDGET, and more
/// for a larger screen (see budget_for).
fn hi_budget() -> usize {
    static B: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    static RAM: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let forced = *B.get_or_init(|| std::env::var("GCCS_HI_BUDGET_MB").ok().and_then(|v| v.parse::<usize>().ok()));
    forced.unwrap_or_else(|| budget_for(crate::render::backing_scale(), *RAM.get_or_init(crate::screen::memory_mb))) << 20
}

/// The budget in MiB for copies at `scale` on a computer with `ram` MiB of
/// memory: it grows as the copies do (a battle that fits in 800 MiB at
/// 2560x1440 takes 1750 at 3840x2160; without room for its last copies the
/// battlefield and the texts drawn into bitmaps were coarse there), up to a
/// quarter of the memory.
fn budget_for(scale: f64, ram: Option<usize>) -> usize {
    let grown = HI_BUDGET as f64 * (scale / (2560.0 / 1088.0)).powi(2);
    (grown as usize).min(ram.unwrap_or(0) / 4).max(HI_BUDGET)
}
/// largest copy, in pixels
const HI_MAX_PX: u64 = 1 << 24;

/// (copies alive, bytes they hold), for GCCS_RENDER_STATS.
pub fn hi_usage() -> (usize, usize) {
    (HI_COUNT.load(std::sync::atomic::Ordering::Relaxed), HI_BYTES.load(std::sync::atomic::Ordering::Relaxed))
}
static HI_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Drop for Hi {
    fn drop(&mut self) {
        HI_BYTES.fetch_sub(self.px.size() * 4, std::sync::atomic::Ordering::Relaxed);
        HI_COUNT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Hi {
    fn new(w: u32, h: u32, sx: f64, sy: f64, px: Vec<u32>) -> Hi {
        Hi { w, h, sx, sy, px: px.into(), clear: None }
    }

    fn tiles_across(&self) -> usize {
        (self.w as usize).div_ceil(CLEAR_TILE as usize)
    }

    /// Copy pixels (i0, j0, i1, j1), clipped, are about to change.
    fn dirty(&mut self, i0: i32, j0: i32, i1: i32, j1: i32) {
        let ta = self.tiles_across();
        let Some(clear) = self.clear.as_mut() else { return };
        if i0 >= i1 || j0 >= j1 {
            return;
        }
        for ty in j0 / CLEAR_TILE..=(j1 - 1) / CLEAR_TILE {
            for tx in i0 / CLEAR_TILE..=(i1 - 1) / CLEAR_TILE {
                clear[ty as usize * ta + tx as usize] = false;
            }
        }
    }

    /// Copy columns (or rows) covering logical columns x0..x1 at scale s,
    /// within 0..n: copy pixel i lies in logical pixel floor((i + 0.5) / s).
    pub fn span(x0: i32, x1: i32, s: f64, n: u32) -> (i32, i32) {
        let f = |x: i32| ((x as f64 * s - 0.5).ceil()).clamp(0.0, n as f64) as i32;
        (f(x0), f(x1))
    }

    /// The logical pixel holding copy pixel i.
    #[inline]
    pub fn logical(i: i32, s: f64) -> i32 {
        ((i as f64 + 0.5) / s).floor() as i32
    }

    /// The copy's pixels covering a logical rectangle: (x0, y0, x1, y1).
    pub fn rect(&self, x0: i32, y0: i32, x1: i32, y1: i32) -> (i32, i32, i32, i32) {
        let (a, c) = Hi::span(x0, x1, self.sx, self.w);
        let (b, d) = Hi::span(y0, y1, self.sy, self.h);
        (a, b, c, d)
    }
}

/// Reads a bitmap at logical positions, from its copy if it has one.
pub struct Sampler<'a> {
    px: &'a [u32],
    w: u32,
    h: u32,
    sx: f64,
    sy: f64,
    /// logical size
    lw: i32,
    lh: i32,
}

impl Sampler<'_> {
    /// Column of the pixel at logical x, if inside.
    #[inline]
    pub fn col(&self, x: f64) -> Option<u32> {
        (x >= 0.0 && x < self.lw as f64).then(|| ((x * self.sx) as u32).min(self.w - 1))
    }

    #[inline]
    pub fn row(&self, y: f64) -> Option<u32> {
        (y >= 0.0 && y < self.lh as f64).then(|| ((y * self.sy) as u32).min(self.h - 1))
    }

    #[inline]
    pub fn get(&self, col: u32, row: u32) -> u32 {
        self.px[(row * self.w + col) as usize]
    }

}

impl NativeData for BmpData {
    native_any!();

    fn trace(&self, m: &mut crate::gc::Marker) {
        if let Some(l) = &self.log {
            for op in &l.ops {
                if let LogOp::Copy { src, alpha, .. } = op {
                    m.val(*src);
                    if let Some((a, _, _)) = alpha {
                        m.val(*a);
                    }
                }
            }
        }
    }
}

impl BmpData {
    pub fn new(w: u32, h: u32, transparent: bool, fill: u32) -> BmpData {
        let c = premul(if transparent { fill } else { fill | 0xFF00_0000 });
        let version = crate::render::next_version();
        // the pixels too are freed only by a collection
        PX_SINCE_GC.fetch_add(w as usize * h as usize * 4, std::sync::atomic::Ordering::Relaxed);
        let n = (w * h) as usize;
        let px = if c != 0 && n > 1 << 21 && work::enabled() {
            // (fresh pages are 0 for free; the color costs milliseconds.
            // Not for pictures the size of the screen: those made in play
            // are shown at once, and the frame would wait for the tasks)
            let mut px = Plane::from(vec![0; n]);
            work::rows(&mut px, (w, h), &mut [], n, true, Box::new(move |to: &mut Band, _: &[Source]| to.px.fill(c)));
            px
        } else {
            vec![c; n].into()
        };
        BmpData { w, h, transparent, px, pending: None, disposed: false, locked: false, version, born: version, hi: None, content: None, content_ver: 0, clear_lo: None, log: None, lazy: false, in_lazy: false, feeds_gen: 0, turns: Turns::default(), sent_ver: 0, changes: Vec::new(), exact: AT_OUTPUT_SIZE.get() }
    }

    /// Before an operation that would go in the log: when the log is at
    /// its end (see LOG_FRAMES, LOG_MAX) the pixels are made from it and
    /// the bitmap goes on without one.
    fn end_old_log(&mut self) {
        let Some(l) = self.log.as_deref() else { return };
        if l.ops.len() >= LOG_MAX || FRAME.with(|f| f.get()) > l.born + LOG_FRAMES {
            self.materialize();
            self.log = None;
            self.sent_ver = 0;
        }
    }

    /// Add an operation to the sprite log, if the bitmap keeps one.
    fn log_op(&mut self, op: LogOp) {
        if let Some(l) = self.log.as_deref_mut() {
            l.ops.push(op);
        }
    }

    /// The logical rectangle (x0, y0, x1, y1) is about to differ from what
    /// the GPU has.
    fn changed(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        if self.sent_ver == 0 || x0 >= x1 || y0 >= y1 {
            return;
        }
        let r = [x0, y0, x1, y1];
        let join = |a: &[i32; 4], b: &[i32; 4]| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
        let area = |a: &[i32; 4]| (a[2] - a[0]) as i64 * (a[3] - a[1]) as i64;
        // joined with one it (nearly) covers or lies in
        if let Some(o) = self.changes.iter_mut().find(|o| area(&join(o, &r)) <= area(o) + area(&r)) {
            *o = join(o, &r);
            return;
        }
        if self.changes.len() >= CHANGES_MAX {
            let all = self.changes.iter().fold(r, |a, b| join(&a, b));
            self.changes.clear();
            self.changes.push(all);
            return;
        }
        self.changes.push(r);
    }

    /// For the GPU renderer, which has version `have`: the logical
    /// rectangles to send for it to be up to date (None: all of it). From
    /// here on it is taken to have the bitmap as it is now.
    pub fn take_changes(&mut self, have: Option<u64>) -> Option<Vec<[i32; 4]>> {
        let c = std::mem::take(&mut self.changes);
        let known = self.sent_ver != 0 && have == Some(self.sent_ver);
        self.sent_ver = self.version;
        known.then_some(c)
    }

    /// (debugging) operations in the log, waiting, has a copy
    pub fn dbg_state(&self) -> (Option<usize>, bool, bool) {
        (self.log.as_ref().map(|l| l.ops.len()), self.lazy, self.hi.is_some())
    }

    /// The pixels, decoding a library bitmap on first access.
    pub fn pixels(&mut self) -> &mut Vec<u32> {
        self.decode();
        &mut self.px
    }

    /// Decode a library bitmap not decoded yet.
    pub fn decode(&mut self) {
        if let Some(id) = self.pending.take() {
            self.px = symbol_pixels(id, self.w, self.h).into();
        }
    }

    /// The pixels as a slice (decoded first if needed).
    pub fn data(&mut self) -> &mut [u32] {
        self.pixels().as_mut_slice()
    }

    /// The pixels without decoding: empty while a library bitmap is pending
    /// (the renderer decodes everything it needs before drawing).
    pub fn px_ref(&self) -> &[u32] {
        &self.px
    }

    /// The fingerprints of the logical pixels' strips (work::STRIP), if known.
    pub fn strips(&self) -> Option<&[u64]> {
        self.px.strips()
    }

    /// After a change the high-resolution copy does not know about: the
    /// copy is dropped.
    pub fn touch(&mut self) {
        self.log = None;
        self.lazy = false;
        self.version = crate::render::next_version();
        self.sent_ver = 0;
        self.hi = None;
        self.clear_lo = None;
    }

    /// Logical pixels (x0, y0, x1, y1), clipped, changed.
    fn dirty_lo(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let ta = (self.w as usize).div_ceil(CLEAR_TILE as usize);
        let Some(clear) = self.clear_lo.as_mut() else { return };
        let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.min(self.w as i32), y1.min(self.h as i32));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for ty in y0 / CLEAR_TILE..=(y1 - 1) / CLEAR_TILE {
            for tx in x0 / CLEAR_TILE..=(x1 - 1) / CLEAR_TILE {
                clear[ty as usize * ta + tx as usize] = false;
            }
        }
    }

    /// After fillRect or copyPixels of (x0, y0, x1, y1), which keep the
    /// copy's clear tiles.
    fn touch_kept(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.version = crate::render::next_version();
        self.changed(x0, y0, x1, y1);
    }

    /// After a change to a logical rectangle (x0, y0, x1, y1): the copy's
    /// pixels there are taken from the logical ones.
    pub fn touch_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.materialize();
        self.log = None;
        self.version = crate::render::next_version();
        self.dirty_lo(x0, y0, x1, y1);
        self.resync(x0, y0, x1, y1);
        let (w, h) = (self.w as i32, self.h as i32);
        self.changed(x0.max(0), y0.max(0), x1.min(w), y1.min(h));
    }

    /// After a change already made to the copy as well.
    pub fn touch_hi(&mut self) {
        debug_assert!(!self.lazy);
        self.log = None;
        self.version = crate::render::next_version();
        self.sent_ver = 0;
        self.clear_lo = None;
        if let Some(hi) = self.hi.as_deref_mut() {
            hi.clear = None;
        }
    }

    /// Work on the pixels is skipped (see lazy).
    #[inline]
    fn waits(&self) -> bool {
        self.lazy && !lazy_verify()
    }

    /// Before this bitmap changes: copies whose logs read it are made first.
    #[inline]
    fn will_change(&mut self) {
        if self.feeds_gen != 0 && self.feeds_gen == LAZY_GEN.with(|g| g.get()) {
            materialize_all();
        }
    }

    /// From now on the copy is out of date (see lazy).
    fn set_lazy(&mut self) {
        self.lazy = true;
        if !lazy_verify() {
            hiq_forget(self);
        }
        if !self.in_lazy {
            self.in_lazy = true;
            let me = self as *mut BmpData;
            LAZY.with(|l| l.borrow_mut().push(me));
        }
    }

    /// Bring waiting pixels and copy (lazy) up to date by replaying the log.
    pub fn materialize(&mut self) {
        if !self.lazy {
            return;
        }
        self.lazy = false;
        flush_hi();
        // the log stays as it is: the replay does not add to it
        let Some(log) = self.log.take() else { return };
        if crate::log::env_flag!("GCCS_TRACE_HI") {
            let same = |v: Val, ver: u64| bmp_ptr_lazy(v).is_some_and(|p| unsafe { (*p).version } == ver);
            let ok = log.ops.iter().all(|op| match *op {
                LogOp::Copy { src, alpha, vers, .. } => same(src, vers.0) && alpha.is_none_or(|(a, _, _)| same(a, vers.1)),
                LogOp::Fill { .. } => true,
            });
            eprintln!("[hi] {}x{}: pixels made from {} ops{} (in {})", self.w, self.h, log.ops.len(), if ok { "" } else { " (a source has a new version)" }, crate::errors::cur_native());
        }
        let kept = lazy_verify().then(|| (self.px.clone(), self.hi.as_ref().map(|h| h.px.clone())));
        let me = self as *mut BmpData;
        let me = || unsafe { &mut *me };
        let (w, h) = (self.w as i32, self.h as i32);
        // a large bitmap that was only cleared so far is about to be drawn
        // into: the drawings are tasks too (see draw)
        let later = log.ops.is_empty() && work::enabled() && w as i64 * h as i64 >= ASYNC_MIN && !lazy_verify();
        if !(later && fill_async(me(), 0, 0, w, h, log.fill, true)) {
            fill_px(me(), 0, 0, w, h, log.fill);
        }
        for op in &log.ops {
            match *op {
                LogOp::Fill { x0, y0, x1, y1, c } => fill_px(me(), x0, y0, x1, y1, c),
                LogOp::Copy { src, sx, sy, w, h, dx, dy, blend, alpha, .. } => {
                    let (av, ax, ay) = alpha.unwrap_or((Val::NULL, 0, 0));
                    // sources are kept alive by the log and made before they change
                    let _ = copy_px(me(), false, src, (sx, sy, w, h), (dx, dy), av, (ax, ay), blend);
                }
            }
        }
        flush_hi();
        if let Some((px, hi)) = kept {
            let n = |a: &[u32], b: &[u32]| a.iter().zip(b).filter(|(x, y)| x != y).count() + a.len().abs_diff(b.len());
            let lo = n(&px, &self.px);
            let hd = match (&hi, self.hi.as_deref()) {
                (Some(a), Some(b)) => n(a, &b.px),
                (None, None) => 0,
                _ => usize::MAX,
            };
            if lo != 0 || hd != 0 {
                let copies = log.ops.iter().filter(|o| matches!(o, LogOp::Copy { .. })).count();
                let blends = log.ops.iter().filter(|o| matches!(o, LogOp::Copy { blend: true, .. })).count();
                let alphas = log.ops.iter().filter(|o| matches!(o, LogOp::Copy { alpha: Some(_), .. })).count();
                for op in &log.ops {
                    if let LogOp::Copy { src, vers, sx, sy, w, h, dx, dy, .. } = *op {
                        let sb = bmp_ptr_lazy(src).map(|p| unsafe { &*p });
                        eprintln!("[lazy]   copy from {:?} hi {:?} same version {:?} ({sx},{sy},{w},{h}) to ({dx},{dy}) in {}", sb.map(|b| (b.w, b.h)), sb.map(|b| b.hi.is_some()), sb.map(|b| b.version == vers.0), crate::errors::cur_native());
                    }
                }
                eprintln!("[lazy] {}x{} replay differs: {lo} pixels, {hd} copy pixels ({} ops: {copies} copies, {blends} blending, {alphas} with alpha; hi {})", self.w, self.h, log.ops.len(), if hi.is_some() { "kept" } else { "none" });
            }
        }
        self.log = Some(log);
    }

    fn resync(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let lw = self.w as usize;
        let Some(hi) = self.hi.as_deref_mut() else { return };
        let (i0, j0, i1, j1) = hi.rect(x0.max(0), y0.max(0), x1.min(self.w as i32), y1.min(self.h as i32));
        hi.dirty(i0, j0, i1, j1);
        if i0 >= i1 || j0 >= j1 {
            return;
        }
        if crate::render::lanczos::enabled() && (hi.sx >= crate::render::lanczos::MIN_SCALE || hi.sy >= crate::render::lanczos::MIN_SCALE) {
            use crate::render::lanczos::Plan;
            let plan = Plan::new((self.w, self.h), (hi.sx, hi.sy), (i0, i1), (j0, j1));
            let (l0, l1) = plan.rows();
            let (l0, l1) = (l0 as i32, l1 as i32 + 1);
            // much of a large bitmap (an info panel's copy, as it is first
            // drawn into) is not waited for either: what follows are tasks
            let large = lw as i64 * self.h as i64 >= ASYNC_MIN && (i1 - i0) as i64 * (j1 - j0) as i64 >= ASYNC_MIN;
            if work::enabled() && (large || hi.px.busy() || self.px.busy()) {
                if (i0, j0, i1, j1) == (0, 0, hi.w as i32, hi.h as i32) {
                    hi.px.renew();
                }
                // as below: a few rows nobody writes are copied now
                let copy = !self.px.busy_writing() && (l1 - l0) as usize * lw <= 1 << 16;
                let kept: Vec<u32> = if copy { self.px[l0 as usize * lw..l1 as usize * lw].to_vec() } else { Vec::new() };
                let op = move |to: &mut Band, from: &[Source]| {
                    let mut tmp = Vec::new();
                    for j in j0.max(to.y0)..j1.min(to.y1) {
                        let src = |y: u32| if copy { &kept[(y as i32 - l0) as usize * lw..][..lw] } else { from[0].row(y as i32) };
                        plan.out_row(j, src, &mut tmp, to.row(j, i0, i1));
                    }
                };
                // the filter costs about as much as a few copies
                let cost = ((i1 - i0) * (j1 - j0)) as usize * 8;
                let reads: &mut [Input] = if copy { &mut [] } else { &mut [(&mut self.px, (self.w, self.h))] };
                work::rows(&mut hi.px, (hi.w, hi.h), reads, cost, false, Box::new(op));
                return;
            }
            // rows on the render threads (a new panel's copy, made as it
            // first shows, held up the game frame)
            let (px, hw) = (&self.px[..], hi.w as usize);
            let rows = &mut hi.px[j0 as usize * hw..j1 as usize * hw];
            let piece = (16384 / ((i1 - i0) as usize).max(1)).max(1);
            crate::render::pool::par_chunks(rows, hw * piece, &|at, part| {
                let mut tmp = Vec::new();
                for (k, dst) in part.chunks_mut(hw).enumerate() {
                    let j = j0 + (at / hw + k) as i32;
                    plan.out_row(j, |y| &px[y as usize * lw..][..lw], &mut tmp, &mut dst[i0 as usize..i1 as usize]);
                }
            });
            return;
        }
        if work::enabled() && (hi.px.busy() || self.px.busy()) {
            if (i0, j0, i1, j1) == (0, 0, hi.w as i32, hi.h as i32) {
                hi.px.renew();
            }
            let xs: Vec<u32> = (i0..i1).map(|i| Hi::logical(i, hi.sx).clamp(0, self.w as i32 - 1) as u32).collect();
            let (sy, lh) = (hi.sy, self.h as i32);
            // a few pixels nobody writes are copied now, so that the game
            // need not wait for this before it changes them again
            let (l0, l1) = (Hi::logical(j0, hi.sy).clamp(0, lh - 1), Hi::logical(j1 - 1, hi.sy).clamp(0, lh - 1) + 1);
            let copy = !self.px.busy_writing() && (l1 - l0) as usize * lw <= 1 << 16;
            let kept: Vec<u32> = if copy { self.px[l0 as usize * lw..l1 as usize * lw].to_vec() } else { Vec::new() };
            let op = move |to: &mut Band, from: &[Source]| {
                for j in j0.max(to.y0)..j1.min(to.y1) {
                    let ly = Hi::logical(j, sy).clamp(0, lh - 1);
                    let s = if copy { &kept[(ly - l0) as usize * lw..][..lw] } else { from[0].row(ly) };
                    for (d, &x) in to.row(j, i0, i1).iter_mut().zip(&xs) {
                        *d = s[x as usize];
                    }
                }
            };
            let cost = ((i1 - i0) * (j1 - j0)) as usize;
            let reads: &mut [Input] = if copy { &mut [] } else { &mut [(&mut self.px, (self.w, self.h))] };
            work::rows(&mut hi.px, (hi.w, hi.h), reads, cost, false, Box::new(op));
            return;
        }
        let xs: Vec<usize> = (i0..i1).map(|i| (Hi::logical(i, hi.sx).clamp(0, self.w as i32 - 1)) as usize).collect();
        for j in j0..j1 {
            let ly = Hi::logical(j, hi.sy).clamp(0, self.h as i32 - 1) as usize;
            let src = &self.px[ly * lw..][..lw];
            let dst = &mut hi.px[(j as u32 * hi.w) as usize..][..hi.w as usize];
            for (d, &x) in dst[i0 as usize..i1 as usize].iter_mut().zip(&xs) {
                *d = src[x];
            }
        }
    }

    /// Make sure the bitmap has a high-resolution copy, if the output scale
    /// asks for one and memory allows. True if it has one.
    pub fn want_hi(&mut self) -> bool {
        if self.hi.is_some() {
            return true;
        }
        let s = crate::render::backing_scale();
        if s <= 1.0 || self.exact || self.w == 0 || self.h == 0 {
            return false;
        }
        // a bitmap larger than the stage both ways already has more pixels
        // than it shows (maps drawn scaled down); long strips such as the
        // 7000x96 sheet monster sprites are built in are shown at 1:1
        let l = lib();
        if self.w as f64 > l.stage_w && self.h as f64 > l.stage_h {
            return false;
        }
        let (w, h) = ((self.w as f64 * s).round().max(1.0) as u32, (self.h as f64 * s).round().max(1.0) as u32);
        let n = w as u64 * h as u64;
        let bytes = n as usize * 4;
        if n > HI_MAX_PX || HI_BYTES.load(std::sync::atomic::Ordering::Relaxed) + bytes > hi_budget() {
            if crate::log::env_flag!("GCCS_TRACE_HI") {
                eprintln!("[hi] no copy for {}x{}: over the budget ({} MiB in use)", self.w, self.h, HI_BYTES.load(std::sync::atomic::Ordering::Relaxed) >> 20);
            }
            return false;
        }
        hi_added(bytes);
        hi_made(self.w, self.h);
        self.decode();
        // a bitmap as it was made, all one color, needs no reading
        let blank = (self.version == self.born && !self.lazy && !self.px.busy_writing()).then(|| self.px[0]);
        self.hi = Some(Box::new(Hi::new(w, h, w as f64 / self.w as f64, h as f64 / self.h as f64, vec![blank.unwrap_or(0); n as usize])));
        if blank.is_some() {
            return true;
        }
        self.resync(0, 0, self.w as i32, self.h as i32);
        true
    }

    /// `sampler` for finding columns and rows only (it holds no pixels, so
    /// nothing is waited for).
    fn columns(&self) -> Sampler<'static> {
        let (lw, lh) = (self.w as i32, self.h as i32);
        match self.hi.as_deref() {
            Some(hi) => Sampler { px: &[], w: hi.w, h: hi.h, sx: hi.sx, sy: hi.sy, lw, lh },
            None => Sampler { px: &[], w: self.w, h: self.h, sx: 1.0, sy: 1.0, lw, lh },
        }
    }

    /// Reads this bitmap at logical positions (from its copy if any).
    pub fn sampler(&mut self) -> Sampler<'_> {
        let (lw, lh) = (self.w as i32, self.h as i32);
        self.decode();
        match self.hi.as_deref() {
            Some(hi) => Sampler { px: &hi.px, w: hi.w, h: hi.h, sx: hi.sx, sy: hi.sy, lw, lh },
            None => Sampler { px: &self.px, w: self.w, h: self.h, sx: 1.0, sy: 1.0, lw, lh },
        }
    }

    #[inline]
    pub fn get(&mut self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return None;
        }
        let w = self.w;
        self.decode();
        Some(self.px[(y as u32 * w + x as u32) as usize])
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, c: u32) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return;
        }
        let w = self.w;
        self.pixels()[(y as u32 * w + x as u32) as usize] = c;
    }

    /// Integer rectangle clipped to the bitmap: (x0, y0, x1, y1).
    fn clip(&self, x: f64, y: f64, w: f64, h: f64) -> (i32, i32, i32, i32) {
        let x0 = (x as i32).max(0);
        let y0 = (y as i32).max(0);
        let x1 = ((x + w) as i32).min(self.w as i32);
        let y1 = ((y + h) as i32).min(self.h as i32);
        (x0, y0, x1.max(x0), y1.max(y0))
    }
}

// ------------------------------------------------------------------ color math

include!("premul_table.rs");

#[inline]
pub fn premul(c: u32) -> u32 {
    let a = c >> 24;
    if a == 255 {
        return c;
    }
    let f = |v: u32| (v * a + 127) / 255;
    (a << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF)
}

#[inline]
pub fn unmul(c: u32) -> u32 {
    let a = c >> 24;
    if a == 255 {
        return c;
    }
    let k = UNMUL[a as usize];
    let f = |v: u32| ((v * k + 0x8000) >> 16).min(255);
    (a << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF)
}

/// Premultiplied source over premultiplied destination, with Flash's rounding.
#[inline]
pub fn blend_over(dst: u32, src: u32) -> u32 {
    let inv = 256 - (src >> 24);
    let ch = |s: u32| {
        let sv = (src >> s) & 0xFF;
        let dv = (dst >> s) & 0xFF;
        ((sv + ((dv * inv) >> 8)).min(255)) << s
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

// ------------------------------------------------------------------ decoding

fn inflate(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = flate2::read::ZlibDecoder::new(data).read_to_end(&mut out);
    out
}

/// Repair the JPEG quirks SWF files allow and join the shared tables.
fn jpeg_stream(data: &[u8], tables: bool) -> Vec<u8> {
    // some encoders put an extra EOI+SOI pair at the start
    let mut d = data;
    if d.starts_with(&[0xFF, 0xD9, 0xFF, 0xD8]) {
        d = &d[4..];
    }
    let mut out = Vec::with_capacity(d.len() + 1024);
    if tables {
        if let Some(t) = lib().jpeg_tables {
            let mut t = t;
            if t.starts_with(&[0xFF, 0xD9, 0xFF, 0xD8]) {
                t = &t[4..];
            }
            if t.len() > 4 {
                out.extend_from_slice(&t[..t.len() - 2]); // without EOI
                out.extend_from_slice(d.get(2..).unwrap_or(&[])); // without SOI
                return out;
            }
        }
    }
    // a stray EOI+SOI pair in the middle splits tables from the image
    let mut i = 0;
    while i < d.len() {
        if i + 4 <= d.len() && i > 0 && d[i..i + 4] == [0xFF, 0xD9, 0xFF, 0xD8] {
            i += 4;
            continue;
        }
        out.push(d[i]);
        i += 1;
    }
    out
}

fn decode_jpeg(data: &[u8], tables: bool, w: u32, h: u32) -> Option<Vec<u32>> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    if data.starts_with(b"\x89PNG") || data.starts_with(b"GIF8") {
        not_implemented("PNG/GIF images inside the game file");
        return None;
    }
    let stream = jpeg_stream(data, tables);
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&stream[..]), opts);
    let rgb = dec.decode().ok()?;
    let info = dec.info()?;
    let (iw, ih) = (info.width as u32, info.height as u32);
    let mut px = vec![0xFF00_0000u32; (w * h) as usize];
    for y in 0..ih.min(h) {
        for x in 0..iw.min(w) {
            let i = ((y * iw + x) * 3) as usize;
            px[(y * w + x) as usize] =
                0xFF00_0000 | ((rgb[i] as u32) << 16) | ((rgb[i + 1] as u32) << 8) | rgb[i + 2] as u32;
        }
    }
    Some(px)
}

fn decode_symbol(id: u16, w: u32, h: u32) -> Vec<u32> {
    let blank = || vec![0u32; (w * h) as usize];
    let Some(Char::Bitmap(src)) = lib().get(id) else { return blank() };
    match src {
        BitmapSrc::Jpeg { data, alpha, uses_tables, .. } => {
            let mut px = decode_jpeg(data, *uses_tables, w, h).unwrap_or_else(blank);
            if let Some(a) = alpha {
                let a = inflate(a);
                for (i, p) in px.iter_mut().enumerate() {
                    let al = a.get(i).copied().unwrap_or(255) as u32;
                    // the colors are stored premultiplied against the alpha
                    // plane already; JPEG's losses may leave one above alpha
                    let c = *p;
                    let f = |shift: u32| ((c >> shift) & 0xFF).min(al) << shift;
                    *p = (al << 24) | f(16) | f(8) | f(0);
                }
            }
            px
        }
        BitmapSrc::Lossless(l) => decode_lossless(l).unwrap_or_else(blank),
    }
}

fn decode_lossless(l: &swf::DefineBitsLossless<&[u8]>) -> Option<Vec<u32>> {
    let (w, h) = (l.width as usize, l.height as usize);
    let d = inflate(l.data);
    let alpha = l.version >= 2;
    let mut px = vec![0u32; w * h];
    match l.format {
        swf::BitmapFormat::ColorMap8 { num_colors } => {
            let n = num_colors as usize + 1;
            let es = if alpha { 4 } else { 3 };
            let pal: Vec<u32> = (0..n)
                .map(|i| {
                    let p = d.get(i * es..i * es + es).unwrap_or(&[0, 0, 0, 0]);
                    let a = if alpha { p[3] as u32 } else { 255 };
                    // v2 palettes are already premultiplied
                    (a << 24) | ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32
                })
                .collect();
            let stride = (w + 3) & !3;
            let base = n * es;
            for y in 0..h {
                for x in 0..w {
                    let idx = *d.get(base + y * stride + x)? as usize;
                    px[y * w + x] = pal.get(idx).copied().unwrap_or(0);
                }
            }
        }
        swf::BitmapFormat::Rgb15 => {
            let stride = (w * 2 + 3) & !3;
            for y in 0..h {
                for x in 0..w {
                    let i = y * stride + x * 2;
                    let v = u16::from_be_bytes([*d.get(i)?, *d.get(i + 1)?]) as u32;
                    let ex = |c: u32| (c << 3) | (c >> 2);
                    px[y * w + x] = 0xFF00_0000 | (ex((v >> 10) & 31) << 16) | (ex((v >> 5) & 31) << 8) | ex(v & 31);
                }
            }
        }
        swf::BitmapFormat::Rgb32 => {
            for i in 0..w * h {
                let p = d.get(i * 4..i * 4 + 4)?;
                let a = if alpha { p[0] as u32 } else { 255 };
                px[i] = (a << 24) | ((p[1] as u32) << 16) | ((p[2] as u32) << 8) | p[3] as u32;
            }
        }
    }
    Some(px)
}

// ------------------------------------------------------------------ access

pub fn bmp(v: Val) -> RF<&'static mut BmpData> {
    let b = bmp_r(v)?;
    b.will_change();
    Ok(b)
}

/// bmp() for reading only.
fn bmp_r(v: Val) -> RF<&'static mut BmpData> {
    // (a good moment: the game goes on with something else)
    work::flush_some();
    flush_hi();
    let b = bmp_q(v)?;
    b.materialize();
    Ok(b)
}

/// bmp_r() for the logical pixels alone: the copy may not have the pixels
/// set last (SET).
fn bmp_lo(v: Val) -> RF<&'static mut BmpData> {
    work::flush_some();
    if HIQ_ANY.with(|a| a.get()) {
        flush_queue();
    }
    let b = bmp_q(v)?;
    b.materialize();
    Ok(b)
}

/// Set one pixel (premultiplied).
fn set_pixel(b: &mut BmpData, x: i32, y: i32, c: u32) {
    if x < 0 || y < 0 || x >= b.w as i32 || y >= b.h as i32 {
        return;
    }
    b.put(x, y, c);
    if b.hi.is_none() {
        flush_hi();
        b.touch_rect(x, y, x + 1, y + 1);
        return;
    }
    let me = b as *mut BmpData;
    if SET.with(|s| !s.borrow().of.is_null() && s.borrow().of != me) {
        flush_set();
    }
    SET.with(|s| {
        let mut s = s.borrow_mut();
        s.of = me;
        s.add(x, y);
    });
    HIQ_ANY.with(|a| a.set(true));
    // as touch_rect()
    b.log = None;
    b.version = crate::render::next_version();
    b.dirty_lo(x, y, x + 1, y + 1);
    b.changed(x, y, x + 1, y + 1);
}

/// bmp() without running the queued copy work.
pub(crate) fn bmp_q(v: Val) -> RF<&'static mut BmpData> {
    let o = this_obj(v)?;
    let b = o
        .native_mut::<BmpData>()
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a BitmapData."))?;
    let b = unsafe { &mut *(b as *mut BmpData) };
    if b.disposed {
        return Err(throw_error(ErrKind::Argument, "Error #2015: Invalid BitmapData."));
    }
    Ok(b)
}

/// The BitmapData behind a value, if it is a live one.
pub fn bmp_ptr(v: Val) -> Option<*mut BmpData> {
    let b = bmp_ptr_lazy(v)?;
    unsafe { (*b).materialize() };
    Some(b)
}

/// bmp_ptr() that leaves an out-of-date copy as it is (for readers of the
/// sprite log, and of the size and flags).
pub fn bmp_ptr_lazy(v: Val) -> Option<*mut BmpData> {
    flush_hi();
    let b = v.as_obj()?.native_mut::<BmpData>()?;
    if b.disposed {
        None
    } else {
        Some(b as *mut BmpData)
    }
}

/// Decoded pixels of a library bitmap, kept for the whole run.
type SymMap = rustc_hash::FxHashMap<u16, &'static (u32, u32, Vec<u32>)>;
static SYM_CACHE: std::sync::LazyLock<std::sync::Mutex<SymMap>> = std::sync::LazyLock::new(Default::default);

/// Bytes held by SYM_CACHE (GCCS_MEM_STATS).
pub fn sym_cache_bytes() -> (usize, usize) {
    let c = SYM_CACHE.lock().unwrap();
    let a = AHEAD.lock().unwrap();
    (c.len() + a.ready.len(), c.values().map(|v| v.2.len() * 4).sum::<usize>() + a.ready.values().map(|v| v.len() * 4).sum::<usize>())
}

/// Decode the library's large bitmaps on a thread of their own, largest
/// first, so that the first screen showing one does not wait for it (a
/// 2176x1224 JPEG takes over 20 ms). GCCS_NO_PREDECODE turns it off.
pub fn predecode_symbols() {
    if std::env::var_os("GCCS_NO_PREDECODE").is_some() {
        return;
    }
    let mut ids: Vec<(u64, u16)> = lib()
        .chars
        .iter()
        .filter_map(|(id, c)| match c {
            Char::Bitmap(b) => {
                let (w, h) = b.size();
                Some((w as u64 * h as u64, *id))
            }
            _ => None,
        })
        .filter(|&(n, _)| n >= 512 * 1024)
        .collect();
    ids.sort_by(|a, b| b.cmp(a));
    let _ = std::thread::Builder::new().name("predecode".into()).spawn(move || {
        for (_, id) in ids {
            if AHEAD.lock().unwrap().claimed.contains(&id) {
                continue;
            }
            let Some(Char::Bitmap(b)) = lib().get(id) else { continue };
            let (w, h) = b.size();
            let px = decode_symbol(id, w, h);
            let mut a = AHEAD.lock().unwrap();
            if !a.claimed.contains(&id) {
                a.ready.insert(id, px);
            }
        }
    });
}

pub fn symbol_bits(id: u16) -> Option<&'static (u32, u32, Vec<u32>)> {
    if let Some(b) = SYM_CACHE.lock().unwrap().get(&id).copied() {
        return Some(b);
    }
    let Some(Char::Bitmap(b)) = lib().get(id) else { return None };
    let (w, h) = b.size();
    let px = take_ahead(id, w, h).unwrap_or_else(|| decode_symbol(id, w, h));
    let v: &'static (u32, u32, Vec<u32>) = Box::leak(Box::new((w, h, px)));
    Some(*SYM_CACHE.lock().unwrap().entry(id).or_insert(v))
}

/// Library bitmaps decoded ahead of use (predecode_symbols), held until
/// their first user takes them; `claimed`: ids someone has asked for, not
/// worth decoding ahead any more.
#[derive(Default)]
struct Ahead {
    ready: rustc_hash::FxHashMap<u16, Vec<u32>>,
    claimed: rustc_hash::FxHashSet<u16>,
}

static AHEAD: std::sync::LazyLock<std::sync::Mutex<Ahead>> = std::sync::LazyLock::new(Default::default);

/// The pixels decoded ahead for `id`, handed over (each is kept once).
fn take_ahead(id: u16, w: u32, h: u32) -> Option<Vec<u32>> {
    let mut a = AHEAD.lock().unwrap();
    a.claimed.insert(id);
    a.ready.remove(&id).filter(|px| px.len() == w as usize * h as usize)
}

/// A library bitmap's pixels for a BitmapData of its own: copied from the
/// renderer's decoded copy if there is one, else taken from what was
/// decoded ahead, else decoded now.
fn symbol_pixels(id: u16, w: u32, h: u32) -> Vec<u32> {
    let kept = SYM_CACHE.lock().unwrap().get(&id).copied();
    if let Some(k) = kept.filter(|k| (k.0, k.1) == (w, h) && k.2.len() == w as usize * h as usize) {
        return k.2.clone();
    }
    take_ahead(id, w, h).unwrap_or_else(|| decode_symbol(id, w, h))
}

pub fn size_of(v: Val) -> Option<(u32, u32)> {
    let b = v.as_obj()?.native::<BmpData>()?;
    if b.disposed {
        None
    } else {
        Some((b.w, b.h))
    }
}

/// A BitmapData holding a library bitmap (decoded when first used).
pub fn from_symbol(id: u16) -> R {
    let (w, h) = match lib().get(id) {
        Some(Char::Bitmap(b)) => b.size(),
        _ => (0, 0),
    };
    let class = super::display::linked_class(id)?.unwrap_or(cls().bitmap_data);
    let class = if unsafe { (*class).is_subclass_of(cls().bitmap_data) } { class } else { cls().bitmap_data };
    let o = vm().alloc(class, ObjKind::Native(Box::new(symbol_data(id, w, h))));
    Ok(Val::obj(o))
}

fn symbol_data(id: u16, w: u32, h: u32) -> BmpData {
    let mut b = BmpData::new(0, 0, true, 0);
    b.w = w;
    b.h = h;
    b.pending = Some(id);
    b.born = 0;
    b
}

fn alloc_bmp(_: *mut ClassRt) -> ObjKind {
    ObjKind::Native(Box::new(BmpData::new(0, 0, true, 0)))
}

pub(super) fn color_arg(a: &[Val], i: usize) -> RF<u32> {
    conv::to_uint32(arg(a, i))
}

fn ctor(t: Val, a: &[Val]) -> R {
    let o = this_obj(t)?;
    // a game class linked to a library bitmap ignores the size arguments
    let sym = {
        let mut k = o.class;
        let mut found = None;
        while !k.is_null() && unsafe { (*k).abc_index.is_some() } {
            if let Some(&id) = lib().class_symbol.get(unsafe { &(*k).full_name }) {
                found = Some(id);
                break;
            }
            k = unsafe { (*k).sup };
        }
        found
    };
    let d = o.native_mut::<BmpData>().unwrap();
    if let Some(id) = sym {
        if let Some(Char::Bitmap(b)) = lib().get(id) {
            let (w, h) = b.size();
            *d = symbol_data(id, w, h);
            return Ok(Val::UNDEF);
        }
    }
    let w = arg_int(a, 0, 0)?;
    let h = arg_int(a, 1, 0)?;
    let transparent = arg_bool(a, 2, true);
    let fill = if a.len() > 3 { color_arg(a, 3)? } else { 0xFFFF_FFFF };
    if w <= 0 || h <= 0 || w > 8191 || h > 8191 || (w as i64) * (h as i64) > 16_777_215 {
        if crate::log::env_flag!("GCCS_TRACE_ERRORS") {
            eprintln!("[trace] new BitmapData({w}, {h}) of {}", o.class().full_name);
        }
        return Err(throw_error(ErrKind::Argument, "Error #2015: Invalid BitmapData."));
    }
    *d = BmpData::new(w as u32, h as u32, transparent, fill);
    Ok(Val::UNDEF)
}

pub(super) fn rect_arg(a: &[Val], i: usize, name: &str) -> RF<(f64, f64, f64, f64)> {
    geom::rect_of(arg(a, i))?.ok_or_else(|| null_arg(name))
}

pub(super) fn point_arg(a: &[Val], i: usize, name: &str) -> RF<(f64, f64)> {
    geom::point_of(arg(a, i))?.ok_or_else(|| null_arg(name))
}

/// BitmapData.setPixel32(x, y, color).
pub(crate) fn set_pixel32(t: Val, a: &[Val]) -> R {
    let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
    let mut c = color_arg(a, 2)?;
    // a bitmap redrawn from its sprite log (GPU) logs the pixel as a
    // 1x1 fill: what it does to the pixels and the copy alike, so the
    // log (and pixels that wait) are kept
    let q = bmp_q(t)?;
    if q.log.is_some() && crate::render::gpu::active() {
        if x < 0 || y < 0 || x >= q.w as i32 || y >= q.h as i32 {
            return Ok(Val::UNDEF);
        }
        hi_order(q, None);
        q.will_change();
        if !q.transparent {
            c |= 0xFF00_0000;
        }
        let c = premul(c);
        q.end_old_log();
        q.forget_turns((x, y, x + 1, y + 1));
        q.log_op(LogOp::Fill { x0: x, y0: y, x1: x + 1, y1: y + 1, c });
        fill_px(q, x, y, x + 1, y + 1, c);
        q.touch_kept(x, y, x + 1, y + 1);
        return Ok(Val::UNDEF);
    }
    let b = bmp_lo(t)?;
    b.will_change();
    if !b.transparent {
        c |= 0xFF00_0000;
    }
    set_pixel(b, x, y, premul(c));
    Ok(Val::UNDEF)
}

pub(crate) fn copy_pixels(t: Val, a: &[Val]) -> R {
    if skipped(t) {
        return Ok(Val::UNDEF);
    }
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let alpha_v = arg(a, 3);
    let alpha_pt = geom::point_of(arg(a, 4))?.unwrap_or((0.0, 0.0));
    let merge = arg_bool(a, 5, false);
    let dst = bmp_q(t)?;
    copy_pixels_core(t, dst, src_v, (sx, sy, sw, sh), (dx, dy), alpha_v, alpha_pt, merge)
}

/// copyPixels(src, rect, point, null, null, true) into `dst` (the
/// BitmapData of `t`) with the rectangle and point already read: what
/// copy_pixels does after reading its arguments.
pub(crate) fn copy_pixels_merge(t: Val, dst: &'static mut BmpData, src_v: Val, rect: (f64, f64, f64, f64), point: (f64, f64)) -> R {
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    copy_pixels_core(t, dst, src_v, rect, point, Val::NULL, (0.0, 0.0), true)
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn copy_pixels_core(t: Val, dst: &'static mut BmpData, src_v: Val, (sx, sy, sw, sh): (f64, f64, f64, f64), (dx, dy): (f64, f64), alpha_v: Val, alpha_pt: (f64, f64), merge: bool) -> R {
    let src = bmp_q(src_v)?;
    hi_order(dst, Some(src));
    dst.will_change();
    // pixels that wait stay so only if this operation goes in the log
    dst.end_old_log();
    let logged = dst.log.is_some() && src_v != t && (alpha_v.is_nullish() || alpha_v != t);
    if dst.lazy && !logged {
        dst.materialize();
    }
    let (sx, sy, dx, dy) = (sx as i32, sy as i32, dx as i32, dy as i32);
    let (sw, sh) = (sw as i32, sh as i32);
    let (ax, ay) = (alpha_pt.0 as i32, alpha_pt.1 as i32);
    copy_px(unsafe { &mut *(dst as *mut BmpData) }, src_v == t, src_v, (sx, sy, sw, sh), (dx, dy), alpha_v, (ax, ay), merge)?;
    let (w, h) = (dst.w as i32, dst.h as i32);
    dst.touch_kept(dx.max(0), dy.max(0), dx.saturating_add(sw).min(w), dy.saturating_add(sh).min(h));
    Ok(Val::UNDEF)
}

/// copyPixels(src, rect, point, alpha, alphaPoint, true) with its
/// arguments read (`alpha` NULL: none), for `Batch`.
#[derive(Clone, Copy)]
pub(crate) struct Draw {
    pub src: Val,
    pub rect: (f64, f64, f64, f64),
    pub at: (f64, f64),
    pub alpha: Val,
    pub apt: (f64, f64),
}

/// What a Draw does to a bitmap that only logs it (see `Batch::ok`).
#[derive(Clone, Copy)]
pub(crate) struct Prep {
    op: Option<LogOp>,
    src: *mut BmpData,
    ab: *mut BmpData,
    touch: (i32, i32, i32, i32),
}
/// The log entries of a run of Draws into one bitmap, made on any thread:
/// `ok` if each could be made (else: one by one), with what `commit`
/// needs of them.
pub(crate) struct Prepped {
    p: Vec<Prep>,
    pub ok: bool,
    /// entries that go in the log
    pub logs: usize,
    /// the bitmaps those read (each once)
    feeds: Vec<*mut BmpData>,
}
impl Prepped {
    /// The room it took, to be used again.
    pub fn into_buf(self) -> Vec<Prep> {
        self.p
    }
}
unsafe impl Send for Prepped {}
unsafe impl Sync for Prepped {}

impl Prepped {
    /// # Safety
    /// as Batch::prep
    /// (`buf`: room for the entries, kept from an earlier one: see `into_buf`)
    pub unsafe fn make(dst: *const BmpData, t: Val, ds: &[Draw], mut buf: Vec<Prep>) -> Prepped {
        buf.clear();
        buf.reserve(ds.len());
        let mut r = Prepped { p: buf, ok: true, logs: 0, feeds: Vec::new() };
        for d in ds {
            let Some(p) = Batch::prep(dst, t, d) else {
                r.ok = false;
                return r;
            };
            if p.op.is_some() {
                r.logs += 1;
                for f in [p.src, p.ab] {
                    if !f.is_null() && !r.feeds.contains(&f) {
                        r.feeds.push(f);
                    }
                }
            }
            r.p.push(p);
        }
        r
    }
}
unsafe impl Send for Prep {}
unsafe impl Sync for Prep {}

/// Many copyPixels into one bitmap whose pixels wait (lazy) for its
/// sprite log: there each copy only adds to the log and to the bitmap's
/// bookkeeping, so the log entries can be made on any thread and added
/// in order after, with the same result as the copies one by one.
pub(crate) struct Batch;

impl Batch {
    /// Whether `n` copies into `dst` that add to its log (see Prep::logs) each only go into it as
    /// copy_pixels would do them: the pixels wait, nothing makes them
    /// (no log end, no copy read from it), no turned parts.
    pub fn ok(dst: &BmpData, n: usize) -> bool {
        dst.waits()
            && !dst.disposed
            && dst.turns.is_empty()
            && dst.log.as_deref().is_some_and(|l| l.ops.len() + n < LOG_MAX && FRAME.with(|f| f.get()) <= l.born + LOG_FRAMES)
            && !(dst.feeds_gen != 0 && dst.feeds_gen == LAZY_GEN.with(|g| g.get()))
    }

    /// The log entry of `d` into `dst` (the BitmapData of `t`), on any
    /// thread (it only reads); None: not that simple (do it one by one).
    pub unsafe fn prep(dst: *const BmpData, t: Val, d: &Draw) -> Option<Prep> {
        let peek = |v: Val| -> Option<*mut BmpData> {
            let b = v.as_obj()?.native_mut::<BmpData>()? as *mut BmpData;
            (!(*b).disposed && !(*b).lazy && b as *const BmpData != dst).then_some(b)
        };
        if d.src == t || d.alpha == t {
            return None;
        }
        let src = peek(d.src)?;
        let ab = if d.alpha.is_nullish() { std::ptr::null_mut() } else { peek(d.alpha)? };
        let s = &*src;
        let (dw, dh) = ((*dst).w as i32, (*dst).h as i32);
        // as copy_pixels_core and copy_px
        let (sx, sy, dx, dy) = (d.rect.0 as i32, d.rect.1 as i32, d.at.0 as i32, d.at.1 as i32);
        let (sw, sh) = (d.rect.2 as i32, d.rect.3 as i32);
        let (ax, ay) = (d.apt.0 as i32, d.apt.1 as i32);
        let blend = s.transparent || !d.alpha.is_nullish();
        let (x0, y0) = (0.max(-sx).max(-dx), 0.max(-sy).max(-dy));
        let x1 = sw.min(s.w as i32 - sx).min(dw - dx);
        let y1 = sh.min(s.h as i32 - sy).min(dh - dy);
        let op = (x0 < x1 && y0 < y1).then(|| {
            let alpha = if d.alpha.is_nullish() { None } else { Some((d.alpha, ax + x0, ay + y0)) };
            let vers = (s.version, if ab.is_null() { 0 } else { (*ab).version });
            LogOp::Copy { src: d.src, sx: sx + x0, sy: sy + y0, w: x1 - x0, h: y1 - y0, dx: dx + x0, dy: dy + y0, blend, alpha, vers }
        });
        Some(Prep { op, src, ab, touch: (dx.max(0), dy.max(0), dx.saturating_add(sw).min(dw), dy.saturating_add(sh).min(dh)) })
    }

    /// Add what `parts` (made for `dst`, in order) do, in order.
    pub fn commit(dst: &mut BmpData, parts: &[&Prepped]) {
        let n: usize = parts.iter().map(|p| p.p.len()).sum();
        if n == 0 {
            return;
        }
        let g = LAZY_GEN.with(|g| g.get());
        if HIQ_ANY.with(|a| a.get()) || dst.sent_ver != 0 {
            // one by one: the copies' queue may run, changes are kept
            let mut flushed = false;
            for p in parts.iter().flat_map(|x| x.p.iter()) {
                hi_order(dst, Some(p.src));
                if !p.ab.is_null() && !flushed {
                    // (as the first copy with an alpha bitmap does)
                    flush_hi();
                    flushed = true;
                }
                if let Some(op) = p.op {
                    unsafe {
                        (*p.src).feeds_gen = g;
                        if !p.ab.is_null() {
                            (*p.ab).feeds_gen = g;
                        }
                    }
                    dst.log_op(op);
                }
                dst.changed(p.touch.0, p.touch.1, p.touch.2, p.touch.3);
            }
        } else {
            // nothing queued (hi_order and flush_hi do nothing) and no
            // change list kept (changed does nothing): the bitmaps read get
            // the mark, the entries go in at their places
            for p in parts {
                for &f in &p.feeds {
                    unsafe { (*f).feeds_gen = g };
                }
            }
            let l = dst.log.as_deref_mut().expect("Batch::ok");
            let total: usize = parts.iter().map(|p| p.logs).sum();
            l.ops.reserve(total);
            let base = l.ops.len();
            let mut at = Vec::with_capacity(parts.len());
            let mut k = base;
            for p in parts {
                at.push(k);
                k += p.logs;
            }
            let out = crate::render::pool::SharedMut(l.ops.as_mut_ptr());
            let (at, parts_r) = (&at, parts);
            crate::render::pool::items(parts.len(), &|c| {
                let mut w = at[c];
                for p in &parts_r[c].p {
                    if let Some(op) = p.op {
                        // (each part writes its own places, within capacity)
                        unsafe { out.ptr().add(w).write(op) };
                        w += 1;
                    }
                }
            });
            unsafe { l.ops.set_len(base + total) };
        }
        dst.born = 0;
        dst.version = crate::render::next_versions(n as u64);
    }

    /// One Draw as copy_pixels does it (when the batch cannot).
    pub fn one(t: Val, d: &Draw) -> R {
        if d.src.is_nullish() {
            return Err(null_arg("sourceBitmapData"));
        }
        let dst = bmp_q(t)?;
        copy_pixels_core(t, dst, d.src, d.rect, d.at, d.alpha, d.apt, true)
    }
}

/// copyPixels' work on `dst` (`self_copy`: the source is `dst`): its
/// pixels, its log and its copy.
#[allow(clippy::too_many_arguments)]
fn copy_px(dst: &'static mut BmpData, self_copy: bool, src_v: Val, (sx, sy, sw, sh): (i32, i32, i32, i32), (dx, dy): (i32, i32), alpha_v: Val, (ax, ay): (i32, i32), merge: bool) -> RF<()> {
    let src = bmp_q(src_v)?;
    src.materialize();
    let src_transparent = src.transparent;
    let dst_transparent = dst.transparent;
    let blend = merge && (src_transparent || !alpha_v.is_nullish());
    // the part of the rectangle inside both bitmaps, as offsets into it
    let (x0, y0) = (0.max(-sx).max(-dx), 0.max(-sy).max(-dy));
    let x1 = sw.min(src.w as i32 - sx).min(dst.w as i32 - dx);
    let y1 = sh.min(src.h as i32 - sy).min(dst.h as i32 - dy);
    // a copy this operation brings is made from the pixels before it (made
    // after, it would hold the operation twice: blended edges doubled)
    if !dst.waits() && dst.hi.is_none() && src.hi.is_some() && x0 < x1 && y0 < y1 {
        dst.want_hi();
    }
    dst.born = 0;
    let alpha_is_dst = !alpha_v.is_nullish() && bmp_ptr_lazy(alpha_v) == Some(dst as *mut BmpData);
    if dst.waits() {
        // the pixels wait (the operation goes in the log)
    } else if x0 < x1 && y0 < y1 && alpha_v.is_nullish() && !self_copy && (dst.px.busy() || src.px.busy()) {
        flush_hi();
        src.decode();
        dst.decode();
        dst.clear_lo = None;
        let op = CopyRows {
            ci: dx + x0,
            rj: dy + y0,
            cols: ((sx + x0) as u32..(sx + x1) as u32).collect(),
            rows: ((sy + y0) as u32..(sy + y1) as u32).collect(),
            run: true,
            blend,
            transparent: dst_transparent,
        };
        let cost = ((x1 - x0) * (y1 - y0)) as usize;
        work::rows(&mut dst.px, (dst.w, dst.h), &mut [(&mut src.px, (src.w, src.h))], cost, true, Box::new(move |to, from| op.draw(to, &from[0])));
    } else if x0 < x1 && y0 < y1 && alpha_v.is_nullish() && !self_copy && dst.hi.is_some() {
        // queued with the copy's part
        src.decode();
        let op = HiOp::Copy {
            src: src.px_ref().as_ptr(),
            s_w: src.w as usize,
            ci: dx + x0,
            rj: dy + y0,
            cols: ((sx + x0) as u32..(sx + x1) as u32).collect(),
            rows: ((sy + y0) as u32..(sy + y1) as u32).collect(),
            run: true,
            blend,
            transparent: dst_transparent,
        };
        let key = src as *const BmpData;
        hi_queue(dst, false, Some(key), op);
    } else if x0 < x1 && y0 < y1 && alpha_v.is_nullish() && !self_copy {
        dst.dirty_lo(dx + x0, dy + y0, dx + x1, dy + y1);
        // two different bitmaps: copy straight across, by rows
        let n = (x1 - x0) as usize;
        let sw_ = src.w as usize;
        src.decode();
        let spx = src.px_ref();
        let dw = dst.w as usize;
        let dpx = dst.pixels();
        let out = crate::render::pool::SharedMut(dpx.as_mut_ptr());
        let rows = (y1 - y0) as usize;
        let piece = if n * rows >= 1 << 17 { (32768 / n).max(1) } else { rows };
        crate::render::pool::par_for(rows, piece, &|range| {
            for r in range {
                let y = y0 + r as i32;
                let row = &spx[(sy + y) as usize * sw_ + (sx + x0) as usize..][..n];
                // rows are disjoint
                let d = unsafe { out.slice((dy + y) as usize * dw + (dx + x0) as usize, n) };
                match (blend, dst_transparent) {
                    (false, true) => d.copy_from_slice(row),
                    (false, false) => d.iter_mut().zip(row).for_each(|(d, &c)| *d = c | 0xFF00_0000),
                    (true, t) => d.iter_mut().zip(row).for_each(|(d, &c)| {
                        let out = blend_over(*d, c);
                        *d = if t { out } else { out | 0xFF00_0000 };
                    }),
                }
            }
        });
    } else if x0 < x1 && y0 < y1 {
        flush_hi();
        dst.dirty_lo(dx + x0, dy + y0, dx + x1, dy + y1);
        let n = (x1 - x0) as usize;
        // copy through a buffer: source and destination may be the same bitmap
        let mut buf = Vec::with_capacity(n * (y1 - y0) as usize);
        {
            let sw_ = src.w as usize;
            src.decode();
            let spx = src.px_ref();
            for y in y0..y1 {
                let at = (sy + y) as usize * sw_ + (sx + x0) as usize;
                buf.extend_from_slice(&spx[at..at + n]);
            }
        }
        if !alpha_v.is_nullish() {
            let ab = bmp_q(alpha_v)?;
            ab.materialize();
            for y in y0..y1 {
                for x in x0..x1 {
                    let m = ab.get(ax + x, ay + y).map(|p| p >> 24).unwrap_or(0);
                    let f = |v: u32| (v * m + 127) / 255;
                    let c = &mut buf[(y - y0) as usize * n + (x - x0) as usize];
                    *c = (f(*c >> 24) << 24) | (f((*c >> 16) & 0xFF) << 16) | (f((*c >> 8) & 0xFF) << 8) | f(*c & 0xFF);
                }
            }
        }
        let dw = dst.w as usize;
        let dpx = dst.pixels();
        for (y, row) in (y0..y1).zip(buf.chunks(n)) {
            let at = (dy + y) as usize * dw + (dx + x0) as usize;
            let d = &mut dpx[at..at + n];
            match (blend, dst_transparent) {
                (false, true) => d.copy_from_slice(row),
                (false, false) => d.iter_mut().zip(row).for_each(|(d, &c)| *d = c | 0xFF00_0000),
                (true, t) => d.iter_mut().zip(row).for_each(|(d, &c)| {
                    let out = blend_over(*d, c);
                    *d = if t { out } else { out | 0xFF00_0000 };
                }),
            }
        }
    }
    if x0 < x1 && y0 < y1 && (!dst.turns.is_empty() || !src.turns.is_empty()) {
        if self_copy {
            dst.forget_turns((dx + x0, dy + y0, dx + x1, dy + y1));
        } else {
            let src_r = unsafe { &*(src as *const BmpData) };
            dst.copy_turns(src_r, (sx + x0, sy + y0, x1 - x0, y1 - y0), (dx + x0, dy + y0));
        }
    }
    if dst.log.is_some() {
        if self_copy || alpha_is_dst {
            dst.log = None;
        } else if x0 < x1 && y0 < y1 {
            // the alpha point of the clipped rectangle
            let alpha = if alpha_v.is_nullish() { None } else { Some((alpha_v, ax + x0, ay + y0)) };
            let ab = alpha.and_then(|(a, _, _)| bmp_ptr_lazy(a));
            let vers = (src.version, ab.map_or(0, |a| unsafe { (*a).version }));
            if dst.lazy {
                let g = LAZY_GEN.with(|g| g.get());
                src.feeds_gen = g;
                if let Some(a) = ab {
                    unsafe { (*a).feeds_gen = g };
                }
            }
            dst.log_op(LogOp::Copy { src: src_v, sx: sx + x0, sy: sy + y0, w: x1 - x0, h: y1 - y0, dx: dx + x0, dy: dy + y0, blend, alpha, vers });
        }
    }
    let src_hi = src.hi.is_some();
    if dst.waits() {
        // logged: the copy is made when someone reads it
    } else if dst.hi.is_some() || (src_hi && dst.want_hi()) {
        let alpha = if alpha_v.is_nullish() { None } else { Some((alpha_v, ax, ay)) };
        copy_pixels_hi(unsafe { &mut *(dst as *mut BmpData) }, self_copy, src_v, alpha, (sx, sy, sw, sh), (dx, dy), blend)?;
    }
    Ok(())
}

/// Columns of a source sampler for each copy column i0..i1 of a
/// destination at scale s, the source being offset by `off` logical pixels.
fn sample_cols(n0: i32, n1: i32, s: f64, off: f64, f: impl Fn(f64) -> Option<u32>) -> Vec<Option<u32>> {
    (n0..n1).map(|i| f((i as f64 + 0.5) / s + off)).collect()
}

/// Copy indices (x0..x1 at scale s, offset `off` logical pixels) whose
/// source column exists, as (first index, source columns). Source columns
/// grow with the index, so the ones that exist form one run.
fn sample_run(n0: i32, n1: i32, s: f64, off: f64, f: impl Fn(f64) -> Option<u32>) -> (i32, Vec<u32>) {
    let mut first = n1;
    let mut v = Vec::with_capacity((n1 - n0).max(0) as usize);
    for i in n0..n1 {
        match f((i as f64 + 0.5) / s + off) {
            Some(c) => {
                if v.is_empty() {
                    first = i;
                }
                v.push(c);
            }
            None if !v.is_empty() => break,
            None => {}
        }
    }
    (first, v)
}

/// One destination row of copyPixels: `src` gives the source pixel of
/// each destination pixel.
#[inline]
fn put_row(d: &mut [u32], mut src: impl Iterator<Item = u32>, blend: bool, transparent: bool) {
    let fill = if transparent { 0 } else { 0xFF00_0000 };
    if blend {
        let mut buf = [0u32; 256];
        for d in d.chunks_mut(256) {
            let mut n = 0;
            for (o, c) in buf[..d.len()].iter_mut().zip(&mut src) {
                *o = c;
                n += 1;
            }
            blend_over_row(&mut d[..n], &buf[..n], fill);
        }
    } else {
        for (d, c) in d.iter_mut().zip(src) {
            *d = c | fill;
        }
    }
}

/// put_row, blending, from a slice.
#[inline]
fn put_slice(d: &mut [u32], src: &[u32], blend: bool, transparent: bool) {
    if blend {
        blend_over_row(d, src, if transparent { 0 } else { 0xFF00_0000 });
    } else {
        put_row(d, src.iter().copied(), blend, transparent);
    }
}

crate::simd::wide! {
    /// blend_over for a row, `fill` set in every pixel changed (a clear
    /// source pixel changes nothing). Two channels per word: d * 256 / 256
    /// for a clear source and d / 256 = 0 for an opaque one are what the
    /// shortcuts give.
    fn blend_over_row(d: &mut [u32], src: &[u32], fill: u32) {
        for (d, &c) in d.iter_mut().zip(src) {
            let inv = 256 - (c >> 24);
            let rb = ((*d & 0x00FF_00FF).wrapping_mul(inv) >> 8) & 0x00FF_00FF;
            let ag = ((*d >> 8) & 0x00FF_00FF).wrapping_mul(inv) & 0xFF00_FF00;
            let out = crate::render::paint::add_sat(rb | ag, c) | fill;
            *d = if c == 0 { *d } else { out };
        }
    }
}

/// copyPixels on the high-resolution copy of `t` (which has one).
fn copy_pixels_hi(dst: &'static mut BmpData, self_copy: bool, src_v: Val, alpha: Option<(Val, i32, i32)>, (sx, sy, sw, sh): (i32, i32, i32, i32), (dx, dy): (i32, i32), blend: bool) -> RF<()> {
    bmp_q(src_v)?.materialize();
    let transparent = dst.transparent;
    let hi = dst.hi.as_deref().unwrap();
    let (hsx, hsy) = (hi.sx, hi.sy);
    let (i0, j0, i1, j1) = hi.rect(dx, dy, dx + sw, dy + sh);
    if i0 >= i1 || j0 >= j1 {
        return Ok(());
    }
    // destination pixels whose source pixel exists (others are left alone)
    let (ci, cols, rj, rows) = {
        let src = bmp_q(src_v)?.columns();
        let (ci, cols) = sample_run(i0, i1, hsx, (sx - dx) as f64, |x| src.col(x));
        let (rj, rows) = sample_run(j0, j1, hsy, (sy - dy) as f64, |y| src.row(y));
        (ci, cols, rj, rows)
    };
    if cols.is_empty() || rows.is_empty() {
        return Ok(());
    }
    let w = cols.len();
    // source columns side by side: rows are plain slices
    let run = cols.windows(2).all(|p| p[1] == p[0] + 1);
    if alpha.is_none() && !self_copy {
        let src = bmp_q(src_v)?;
        let (dw, dh) = (hi.w, hi.h);
        let dp = &mut dst.hi.as_deref_mut().unwrap().px;
        src.decode();
        let (sp, s_w, s_h) = match src.hi.as_deref_mut() {
            Some(h) => (&mut h.px, h.w, h.h),
            None => (&mut src.px, src.w, src.h),
        };
        if dp.busy() || sp.busy() {
            flush_hi();
            let cost = w * rows.len();
            let op = CopyRows { ci, rj, cols, rows, run, blend, transparent };
            work::rows(dp, (dw, dh), &mut [(sp, (s_w, s_h))], cost, false, Box::new(move |to, from| op.draw(to, &from[0])));
            dst.hi.as_deref_mut().unwrap().clear = None;
            return Ok(());
        }
        let key = src as *const BmpData;
        let s = src.sampler();
        let op = HiOp::Copy { src: s.px.as_ptr(), s_w: s.w as usize, ci, rj, cols, rows, run, blend, transparent };
        hi_queue(dst, true, Some(key), op);
        return Ok(());
    }
    flush_hi();
    dst.hi.as_deref_mut().unwrap().dirty(ci, rj, ci + w as i32, rj + rows.len() as i32);
    // gather first: the source may be this bitmap
    let mut buf: Vec<u32> = Vec::with_capacity(w * rows.len());
    {
        let src = bmp_r(src_v)?.sampler();
        for &r in &rows {
            buf.extend(cols.iter().map(|&c| src.get(c, r)));
        }
    }
    if let Some((av, ax, ay)) = alpha {
        let a = bmp_r(av)?.sampler();
        let acols = sample_cols(ci, ci + w as i32, hsx, (ax - dx) as f64, |x| a.col(x));
        let arows = sample_cols(rj, rj + rows.len() as i32, hsy, (ay - dy) as f64, |y| a.row(y));
        let mut k = 0;
        for r in &arows {
            for c in &acols {
                let m = match (r, c) {
                    (Some(r), Some(c)) => a.get(*c, *r) >> 24,
                    _ => 0,
                };
                let f = |v: u32| (v * m + 127) / 255;
                let c = buf[k];
                buf[k] = (f(c >> 24) << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF);
                k += 1;
            }
        }
    }
    let hi = dst.hi.as_deref_mut().unwrap();
    let hw = hi.w as usize;
    for (k, row) in buf.chunks(w).enumerate() {
        let d = &mut hi.px[(rj as usize + k) * hw + ci as usize..][..w];
        put_slice(d, row, blend, transparent);
    }
    Ok(())
}

fn color_bounds(t: Val, a: &[Val]) -> R {
    let mask = color_arg(a, 0)?;
    let color = color_arg(a, 1)?;
    let find = arg_bool(a, 2, true);
    let b = bmp_r(t)?;
    let (w, h) = (b.w as usize, b.h as usize);
    let [x0, y0, x1, y1] = if w == 0 || h == 0 { [0; 4] } else { find_bounds(b.data(), w, h, mask, color, find) };
    Ok(geom::new_rect(x0 as f64, y0 as f64, (x1 - x0) as f64, (y1 - y0) as f64))
}

crate::simd::wide! {
    /// Is there a pixel with (c & mask == color) == find? (premultiplied
    /// pixels; `alpha`: mask and color are about alpha only)
    fn any_match(px: &[u32], mask: u32, color: u32, find: bool, alpha: bool) -> bool {
        if alpha {
            // (in parts, so that a match ends the search)
            return px.chunks(256).any(|p| p.iter().fold(false, |a, &c| a | (((c & mask) == color) == find)));
        }
        px.iter().any(|&c| ((unmul(c) & mask) == color) == find)
    }
}

/// The smallest (x0, y0, x1, y1) holding every pixel that matches (empty at
/// 0, 0 when none does): rows from both ends, then columns from both sides.
fn find_bounds(px: &[u32], w: usize, h: usize, mask: u32, color: u32, find: bool) -> [usize; 4] {
    // unmultiplying leaves alpha as it is
    let alpha = mask & 0xFF_FFFF == 0;
    let m = |c: u32| ((unmul(c) & mask) == color) == find;
    let row = |y: usize| &px[y * w..][..w];
    let any = |y: &usize| any_match(row(*y), mask, color, find, alpha);
    let Some(y0) = (0..h).find(any) else { return [0; 4] };
    let y1 = (y0..h).rev().find(any).unwrap_or(y0) + 1;
    let (mut x0, mut x1) = (w, 0);
    for y in y0..y1 {
        let r = row(y);
        if let Some(a) = r[..x0].iter().position(|&c| m(c)) {
            x0 = a;
        }
        if any_match(&r[x1..], mask, color, find, alpha) {
            if let Some(b) = r[x1..].iter().rposition(|&c| m(c)) {
                x1 += b + 1;
            }
        }
        if x0 == 0 && x1 == w {
            break;
        }
    }
    [x0, y0, x1, y1]
}

fn color_transform(t: Val, a: &[Val]) -> R {
    let (x, y, w, h) = rect_arg(a, 0, "rect")?;
    let ct: CxForm = geom::cxform_of(arg(a, 1))?.ok_or_else(|| null_arg("colorTransform"))?;
    let b = bmp(t)?;
    let (x0, y0, x1, y1) = b.clip(x, y, w, h);
    let transparent = b.transparent;
    let xf = move |p: u32| {
        let c = unmul(p);
        let ch = |s: u32, i: usize| -> u32 {
            let v = ((c >> s) & 0xFF) as f64 * ct.mul[i] + ct.add[i];
            (v.clamp(0.0, 255.0) as u32) << s
        };
        let mut n = ch(16, 0) | ch(8, 1) | ch(0, 2) | ch(24, 3);
        if !transparent {
            n |= 0xFF00_0000;
        }
        premul(n)
    };
    let on = move |(i0, j0, i1, j1): (i32, i32, i32, i32)| {
        move |to: &mut Band, _: &[Source]| {
            for j in j0.max(to.y0)..j1.min(to.y1) {
                let row = to.row(j, i0, i1);
                // neighbouring pixels are often equal
                let (mut last, mut out) = (0, xf(0));
                for p in row {
                    if *p != last {
                        last = *p;
                        out = xf(last);
                    }
                    *p = out;
                }
            }
        }
    };
    b.decode();
    let (bw, bh) = (b.w, b.h);
    let cost = ((x1 - x0) * (y1 - y0)) as usize;
    if x0 < x1 && y0 < y1 {
        if work::enabled() && (cost as i64 >= ASYNC_MIN || b.px.busy()) {
            work::rows(&mut b.px, (bw, bh), &mut [], cost, true, Box::new(on((x0, y0, x1, y1))));
        } else {
            work::now(&mut b.px, (bw, bh), &[], on((x0, y0, x1, y1)));
        }
        if let Some(hi) = b.hi.as_deref_mut() {
            let r = hi.rect(x0, y0, x1, y1);
            if work::enabled() {
                work::rows(&mut hi.px, (hi.w, hi.h), &mut [], cost * 4, false, Box::new(on(r)));
            } else {
                work::now(&mut hi.px, (hi.w, hi.h), &[], on(r));
            }
        }
    }
    b.touch_hi();
    Ok(Val::UNDEF)
}

fn channel_shift(ch: u32) -> Option<u32> {
    match ch {
        1 => Some(16),
        2 => Some(8),
        4 => Some(0),
        8 => Some(24),
        _ => None,
    }
}

fn copy_channel(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let (Some(ss), Some(ds)) = (channel_shift(conv::to_uint32(arg(a, 3))?), channel_shift(conv::to_uint32(arg(a, 4))?))
    else {
        return Ok(Val::UNDEF);
    };
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw as i32, sh as i32);
    let (dx, dy) = (dx as i32, dy as i32);
    // the part of the rectangle inside both bitmaps, as offsets into it
    let (x0, y0) = (0.max(-sx).max(-dx), 0.max(-sy).max(-dy));
    if src_v != t && work::enabled() {
        let src = bmp_r(src_v)?;
        let dst = bmp(t)?;
        if ds == 24 && !dst.transparent {
            return Ok(Val::UNDEF);
        }
        if (dst.w as i64) * (dst.h as i64) >= ASYNC_MIN || dst.px.busy() || src.px.busy() {
            let (x1, y1) = (sw.min(src.w as i32 - sx).min(dst.w as i32 - dx), sh.min(src.h as i32 - sy).min(dst.h as i32 - dy));
            src.decode();
            dst.decode();
            if x0 < x1 && y0 < y1 {
                let op = move |to: &mut Band, from: &[Source]| {
                    for y in (dy + y0).max(to.y0)..(dy + y1).min(to.y1) {
                        put_channel(to.row(y, dx + x0, dx + x1), &from[0].row(sy + y - dy)[(sx + x0) as usize..], ss, ds);
                    }
                };
                work::rows(&mut dst.px, (dst.w, dst.h), &mut [(&mut src.px, (src.w, src.h))], ((x1 - x0) * (y1 - y0)) as usize, true, Box::new(op));
            }
            dst.touch_rect(dx, dy, dx + sw, dy + sh);
            return Ok(Val::UNDEF);
        }
    }
    let (x1, y1, vals) = {
        let dst = bmp(t)?;
        if ds == 24 && !dst.transparent {
            return Ok(Val::UNDEF);
        }
        let (dw, dh) = (dst.w as i32, dst.h as i32);
        let src = bmp(src_v)?;
        let (x1, y1) = (sw.min(src.w as i32 - sx).min(dw - dx).max(x0), sh.min(src.h as i32 - sy).min(dh - dy).max(y0));
        // the values first: the source may be this bitmap
        let w = src.w as usize;
        let px = src.pixels();
        let n = (x1 - x0) as usize;
        let mut vals = vec![0u8; n * (y1 - y0) as usize];
        if n > 0 {
            for (y, o) in (y0..y1).zip(vals.chunks_exact_mut(n)) {
                for (o, &c) in o.iter_mut().zip(&px[(sy + y) as usize * w + (sx + x0) as usize..]) {
                    *o = (unmul(c) >> ss) as u8;
                }
            }
        }
        (x1, y1, vals)
    };
    let dst = bmp(t)?;
    if x0 < x1 {
        let w = dst.w as usize;
        let px = dst.pixels();
        for (y, v) in (y0..y1).zip(vals.chunks_exact((x1 - x0) as usize)) {
            for (c, &v) in px[(dy + y) as usize * w + (dx + x0) as usize..].iter_mut().zip(v) {
                *c = premul((unmul(*c) & !(0xFF << ds)) | ((v as u32) << ds));
            }
        }
    }
    dst.touch_rect(dx, dy, dx + sw, dy + sh);
    Ok(Val::UNDEF)
}

/// Channel `ss` of `src` into channel `ds` of `dst` (shifts).
fn put_channel(dst: &mut [u32], src: &[u32], ss: u32, ds: u32) {
    for (c, &s) in dst.iter_mut().zip(src) {
        let v = (unmul(s) >> ss) & 0xFF;
        *c = premul((unmul(*c) & !(0xFF << ds)) | (v << ds));
    }
}

fn blend_arg(v: Val) -> RF<u8> {
    if v.is_nullish() {
        return Ok(0);
    }
    Ok(super::misc::blend_code(&conv::to_rust_string(v)?).unwrap_or(0))
}

/// Bitmaps with at least this many pixels are worked on behind the game's
/// back; on smaller ones a thread change costs as much as the work.
const ASYNC_MIN: i64 = 100_000;

/// Queue a drawing on a plane of `size`, with the bitmaps it reads, as
/// `gather` gave them for `hires`. `opaque`: the plane's alpha is 255 again
/// afterwards.
fn draw_async(dst: &mut Plane, size: (u32, u32), (d, reads): (crate::render::Drawing, Vec<*mut BmpData>), opaque: bool, hires: bool) {
    if d.is_empty() && !opaque {
        return;
    }
    let one = |b: &*mut BmpData| {
        // SAFETY: bitmaps of live objects, as bmp_ptr found them just now,
        // each in the list once and none of them the one `dst` is of
        let b = unsafe { &mut **b };
        match b.hi.as_deref_mut() {
            Some(h) if hires => (&mut h.px, (h.w, h.h)),
            _ => (&mut b.px, (b.w, b.h)),
        }
    };
    let mut planes: Vec<Input> = reads.iter().map(one).collect();
    let cost = d.cost;
    let sizes: smallvec::SmallVec<[(u32, u32); 4]> = planes.iter().map(|p| p.1).collect();
    let mark = d.mark(&sizes).map(|m| if opaque { Mark { id: work::mix(m.id, 1), y0: 0, y1: size.1 as i32 } } else { m });
    work::rows_marked(dst, size, &mut planes, cost, !hires, mark, Box::new(move |to, from| {
        d.run(to, from);
        if opaque {
            to.px.iter_mut().for_each(|p| *p |= 0xFF00_0000);
        }
    }));
}

/// While set, draw() and copyPixels() into `SKIP_INTO` do nothing (see
/// fast::render_mana_bar: drawings no one sees, made again once later).
pub static SKIP_INTO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
fn skipped(t: Val) -> bool {
    let k = SKIP_INTO.load(std::sync::atomic::Ordering::Relaxed);
    k != 0 && k == t.0
}

fn draw(t: Val, a: &[Val]) -> R {
    if skipped(t) {
        return Ok(Val::UNDEF);
    }
    MADE.with(|m| m.set((m.get().0 + 1, m.get().1)));
    let source = arg(a, 0);
    if source.is_nullish() {
        return Err(null_arg("source"));
    }
    let matrix = geom::matrix_of(arg(a, 1))?.unwrap_or(geom::Mat::IDENTITY);
    let cx = geom::cxform_of(arg(a, 2))?.unwrap_or(CxForm::IDENTITY);
    let mode = blend_arg(arg(a, 3))?;
    let clip = geom::rect_of(arg(a, 4))?;
    let smoothing = arg_bool(a, 5, false);
    // (bmp(), without starting the drawings gathered so far)
    flush_hi();
    let dst = bmp_q(t)?;
    dst.materialize();
    dst.will_change();
    let (w, h, transparent) = (dst.w as i32, dst.h as i32, dst.transparent);
    let clip = match clip {
        Some((x, y, cw, ch)) => IRect { x0: x.round() as i32, y0: y.round() as i32, x1: (x + cw).round() as i32, y1: (y + ch).round() as i32 },
        None => IRect::wh(w, h),
    };
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let trace = *TRACE.get_or_init(|| std::env::var_os("GCCS_TRACE_DRAWS").is_some());
    let t0 = trace.then(std::time::Instant::now);
    let crisp = crate::render::gains_resolution(source);
    // trees, unless the player wants them sharper (Remaster Options): the
    // copy is made from the logical pixels, enlarged as the ground they
    // are drawn onto is, so the battlefield has one look (none is made for
    // them: each of a tree's many drawings and filters would redo it)
    let soft = crisp && !crate::settings::sharp_trees() && is_tree(source);
    // a copy this drawing brings is made from the pixels before it (made
    // after, it would hold the drawing twice: antialiased edges doubled)
    if dst.hi.is_none() && crisp && !soft {
        dst.want_hi();
    }
    // a drawing turned without stretching: remember what and how far
    let area = (clip.x0.max(0), clip.y0.max(0), clip.x1.min(w), clip.y1.min(h));
    dst.forget_turns(area);
    let unit = |x: f64, y: f64| ((x * x + y * y).sqrt() - 1.0).abs() < 1e-3;
    let rigid = unit(matrix.a, matrix.b) && (matrix.a - matrix.d).abs() < 1e-6 && (matrix.b + matrix.c).abs() < 1e-6;
    if rigid && crate::render::gpu::active() && area.0 < area.2 && area.1 < area.3 {
        if let Some(o) = source.as_obj() {
            if dst.turns.len() < TURNS_MAX {
                let key = o as *const Obj as usize;
                dst.turns.push(Turn { rect: area, key, angle: matrix.b.atan2(matrix.a), pivot: (matrix.tx, matrix.ty) });
            }
        }
    }
    dst.decode();
    dst.born = 0;
    let me = dst as *mut BmpData;
    // only erase and alpha can lower an opaque pixel's alpha: every other
    // blend keeps it at 255 exactly
    let opaque = !transparent && (mode == crate::render::paint::B_ERASE || mode == crate::render::paint::B_ALPHA);
    // the logical pixels: large bitmaps are drawn into behind the game's
    // back (small ones are often read right away)
    let later = work::enabled() && ((w as i64) * (h as i64) >= ASYNC_MIN || dst.px.busy());
    let d = if later { crate::render::gather(me, (w, h), source, &matrix, &cx, mode, clip, smoothing, 1.0, false) } else { None };
    match d {
        Some(d) => draw_async(&mut dst.px, (w as u32, h as u32), d, opaque, false),
        None => {
            let px = dst.data();
            crate::render::draw_into(px, w, h, source, &matrix, &cx, mode, clip, smoothing, 1.0, false);
            if opaque {
                px.iter_mut().for_each(|p| *p |= 0xFF00_0000);
            }
        }
    }
    if let Some(t0) = t0 {
        let what = source.as_obj().map(|o| o.class().full_name.to_string()).unwrap_or_default();
        eprintln!("[draw] {:.2} ms {what} into {w}x{h} clip {}x{} matrix {:?} mode {mode} clip {:?}", t0.elapsed().as_secs_f64() * 1000.0, clip.w().min(w), clip.h().min(h), (matrix.a, matrix.b, matrix.c, matrix.d, matrix.tx, matrix.ty), (clip.x0, clip.y0, clip.x1, clip.y1));
    }
    // vectors and text, or a bitmap with a copy of its own, are drawn into
    // this bitmap's copy at full resolution
    if crate::log::env_flag!("GCCS_TRACE_HI") && crisp && dst.hi.is_none() {
        let what = source.as_obj().map(|o| o.class().full_name.to_string()).unwrap_or_default();
        eprintln!("[hi] draw {what} into {}x{} at {:?}", w, h, (matrix.a, matrix.d, matrix.tx, matrix.ty));
    }
    if soft && dst.hi.is_some() {
        // the resampling filter reaches a few logical pixels past the
        // drawing (see render::lanczos)
        const REACH: f64 = 5.0;
        let o = source.as_obj().unwrap() as *const Obj as *mut Obj;
        let b = crate::render::reach_bounds(o, &matrix, 1.0, false, 0);
        if !b.is_empty_bounds() {
            let x0 = ((b.x0 - REACH).floor() as i32).max(clip.x0);
            let y0 = ((b.y0 - REACH).floor() as i32).max(clip.y0);
            let x1 = ((b.x1 + REACH).ceil() as i32).min(clip.x1);
            let y1 = ((b.y1 + REACH).ceil() as i32).min(clip.y1);
            dst.touch_rect(x0, y0, x1, y1);
        }
    } else if dst.hi.is_some() || (crisp && !soft && dst.want_hi()) {
        // where it can have drawn: the GPU is sent that part again (blood
        // splatted onto the ground at every kill sent the whole copy)
        let reach = drawn_reach(source, &matrix).map(|r| {
            const REACH: f64 = 5.0;
            let x0 = ((r.x0 - REACH).floor().max(-1e9) as i32).max(clip.x0).max(0);
            let y0 = ((r.y0 - REACH).floor().max(-1e9) as i32).max(clip.y0).max(0);
            let x1 = ((r.x1 + REACH).ceil().min(1e9) as i32).min(clip.x1).min(w);
            let y1 = ((r.y1 + REACH).ceil().min(1e9) as i32).min(clip.y1).min(h);
            (x0, y0, x1, y1)
        });
        let hi = dst.hi.as_deref_mut().unwrap();
        let hm = geom::Mat { a: hi.sx, d: hi.sy, ..geom::Mat::IDENTITY }.mul(&matrix);
        let (x0, y0, x1, y1) = hi.rect(clip.x0, clip.y0, clip.x1, clip.y1);
        let hclip = IRect { x0, y0, x1, y1 };
        let scale = hi.sx.min(hi.sy);
        let size = (hi.w as i32, hi.h as i32);
        let d = if work::enabled() { crate::render::gather(me, size, source, &hm, &cx, mode, hclip, smoothing, scale, true) } else { None };
        match d {
            Some(d) => draw_async(&mut hi.px, (hi.w, hi.h), d, opaque, true),
            None => {
                crate::render::draw_into(&mut hi.px, size.0, size.1, source, &hm, &cx, mode, hclip, smoothing, scale, true);
                if opaque {
                    hi.px.iter_mut().for_each(|p| *p |= 0xFF00_0000);
                }
            }
        }
        if let Some((x0, y0, x1, y1)) = reach.filter(|_| !crate::log::env_flag!("GCCS_DRAW_SENDS_ALL")) {
            let sent = dst.sent_ver;
            dst.touch_hi();
            dst.sent_ver = sent;
            dst.changed(x0, y0, x1, y1);
            return Ok(Val::UNDEF);
        }
    }
    dst.touch_hi();
    Ok(Val::UNDEF)
}

/// Where draw() can change pixels drawing `source` with `m` (logical
/// pixels, before clipping), when that is known.
fn drawn_reach(source: Val, m: &geom::Mat) -> Option<geom::Rect> {
    if let Some(b) = bmp_ptr_lazy(source) {
        let b = unsafe { &*b };
        return Some(m.transform_rect(&geom::Rect::xywh(0.0, 0.0, b.w as f64, b.h as f64)));
    }
    let o = source.as_obj()?;
    super::display::try_disp(source)?;
    let r = crate::render::reach_bounds(o as *const Obj as *mut Obj, m, 1.0, false, 0);
    let ok = |v: f64| v.is_finite();
    (ok(r.x0) && ok(r.y0) && ok(r.x1) && ok(r.y1)).then_some(r)
}

/// The game's tree pieces (TreePlanter draws them into the bitmaps trees
/// are made in).
fn is_tree(source: Val) -> bool {
    const TREE: &str = "com.giab.games.gccs.steam.mcDyn::McTreeParts";
    source.as_obj().is_some_and(|o| !o.class.is_null() && &*o.class().full_name == TREE)
}

fn filter_arg(v: Val) -> RF<Filter> {
    if v.is_nullish() {
        return Err(null_arg("filter"));
    }
    crate::render::filters::from_val(v)
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a supported BitmapFilter."))
}

fn apply_filter(t: Val, a: &[Val]) -> R {
    MADE.with(|m| m.set((m.get().0, m.get().1 + 1)));
    if !crate::log::env_flag!("GCCS_TRACE_FILTERS") {
        return apply_filter_now(t, a);
    }
    let t0 = crate::clock::ticks();
    let r = apply_filter_now(t, a);
    eprintln!("[filter]   took {:.2} ms", crate::clock::ticks_to_ms(crate::clock::ticks() - t0));
    r
}

fn apply_filter_now(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let f = filter_arg(arg(a, 3))?;
    let (ml, mt, mr, mb) = f.margins();
    let (ml, mt, mr, mb) = (ml.ceil() as i32, mt.ceil() as i32, mr.ceil() as i32, mb.ceil() as i32);
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw.max(0.0) as i32, sh.max(0.0) as i32);
    let (lw, lh) = (sw + ml + mr, sh + mt + mb);
    if sw == 0 || sh == 0 || (lw as i64) * (lh as i64) > 64 * 1024 * 1024 {
        return Ok(Val::UNDEF);
    }
    if crate::log::env_flag!("GCCS_TRACE_FILTERS") {
        eprintln!("[filter] {f:?} rect ({sx},{sy},{sw},{sh}) to ({dx},{dy}) same={}", src_v == t);
    }
    // a blur of at most 1 pixel changes nothing
    if let Filter::Blur { bx, by, q } = f {
        if src_v == t && (dx as i32, dy as i32) == (sx, sy) && (q == 0 || (bx <= 1.0 && by <= 1.0)) {
            return Ok(Val::UNDEF);
        }
    }
    // a color matrix over whole rows of a bitmap onto itself works in place
    // (no layer to fill and copy back: the game recolors its whole map so)
    if let Filter::Matrix(_) = f {
        let dst = bmp(t)?;
        let (bw, bh) = (dst.w as i32, dst.h as i32);
        if src_v == t && (dx as i32, dy as i32) == (sx, sy) && sx == 0 && sw == bw && sy >= 0 && sy + sh <= bh {
            let opaque = !dst.transparent;
            // rows j0..j1 of a plane
            let on_rows = |j0: i32, j1: i32| {
                let f = f.clone();
                move |to: &mut Band, _: &[Source]| {
                    let w = to.w as usize;
                    let (rows, _) = to.rows(j0, j1);
                    crate::render::filters::apply(&f, rows, w, rows.len() / w);
                    if opaque {
                        rows.iter_mut().for_each(|p| *p |= 0xFF00_0000);
                    }
                }
            };
            let lo = on_rows(sy, sy + sh);
            if work::enabled() && ((bw as i64) * (bh as i64) >= ASYNC_MIN || dst.px.busy()) {
                work::rows(&mut dst.px, (bw as u32, bh as u32), &mut [], (bw * sh) as usize, true, Box::new(lo));
            } else {
                dst.pixels();
                work::now(&mut dst.px, (bw as u32, bh as u32), &[], lo);
            }
            if let Some(hi) = dst.hi.as_deref_mut() {
                let (_, j0, _, j1) = hi.rect(sx, sy, sx + sw, sy + sh);
                let cost = hi.w as usize * (j1 - j0).max(0) as usize;
                let op = on_rows(j0, j1);
                if work::enabled() {
                    work::rows(&mut hi.px, (hi.w, hi.h), &mut [], cost, false, Box::new(op));
                } else {
                    work::now(&mut hi.px, (hi.w, hi.h), &[], op);
                }
            }
            dst.touch_hi();
            return Ok(Val::UNDEF);
        }
        // the same from another bitmap of the same size, all of it (the
        // game recolors its map so as the weather changes): row by row
        if src_v != t && (sx, sy, dx, dy) == (0, 0, 0.0, 0.0) && !crate::log::env_flag!("GCCS_FILTER_LAYERS") {
            let dst = bmp(t)?;
            let src = bmp_r(src_v)?;
            let (bw, bh) = (dst.w, dst.h);
            let same_hi = match (dst.hi.as_deref(), src.hi.as_deref()) {
                (Some(a), Some(b)) => (a.w, a.h, a.sx.to_bits(), a.sy.to_bits()) == (b.w, b.h, b.sx.to_bits(), b.sy.to_bits()),
                (None, None) => true,
                _ => false,
            };
            if (src.w, src.h) == (bw, bh) && (sw, sh) == (bw as i32, bh as i32) && same_hi && !std::ptr::eq(dst, src) {
                dst.decode();
                dst.born = 0;
                src.decode();
                let opaque = !dst.transparent;
                let op = |f: Filter| {
                    move |to: &mut Band, from: &[Source]| {
                        let w = to.w as usize;
                        let (y0, y1) = (to.y0, to.y1);
                        let (rows, _) = to.rows(y0, y1);
                        rows.copy_from_slice(&from[0].px[y0 as usize * w..y1 as usize * w]);
                        crate::render::filters::apply(&f, rows, w, rows.len() / w);
                        if opaque {
                            rows.iter_mut().for_each(|p| *p |= 0xFF00_0000);
                        }
                    }
                };
                let size = (bw, bh);
                if work::enabled() {
                    work::rows(&mut dst.px, size, &mut [(&mut src.px, size)], (bw * bh) as usize, true, Box::new(op(f.clone())));
                } else {
                    work::now(&mut dst.px, size, &[(&mut src.px, size)], op(f.clone()));
                }
                if let (Some(hi), Some(shi)) = (dst.hi.as_deref_mut(), src.hi.as_deref_mut()) {
                    let size = (hi.w, hi.h);
                    if work::enabled() {
                        work::rows(&mut hi.px, size, &mut [(&mut shi.px, size)], (size.0 * size.1) as usize, false, Box::new(op(f.clone())));
                    } else {
                        work::now(&mut hi.px, size, &[(&mut shi.px, size)], op(f.clone()));
                    }
                }
                dst.touch_hi();
                return Ok(Val::UNDEF);
            }
        }
    }
    flush_hi();
    let dst = bmp(t)?;
    dst.decode();
    dst.born = 0;
    // (None: the bitmap itself)
    let mut src = match src_v == t {
        true => None,
        false => {
            let s = bmp_r(src_v)?;
            s.decode();
            Some(s)
        }
    };
    let opaque = !dst.transparent;
    let logical = src.as_deref().map_or((dst.w, dst.h), |s| (s.w, s.h));
    let job = |scale: (f64, f64), src_scale: (f64, f64)| FilterJob {
        f: f.scaled(scale.0, scale.1),
        scale,
        src_scale,
        logical,
        opaque,
        from: (sx, sy, sw, sh),
        to: (dx as i32, dy as i32),
        layer: (dx as i32 - ml, dy as i32 - mt, lw, lh),
    };
    {
        let j = job((1.0, 1.0), (1.0, 1.0));
        let large = (dst.w as i64) * (dst.h as i64) >= ASYNC_MIN && (lw as i64) * (lh as i64) >= ASYNC_MIN / 8;
        let later = work::enabled() && (large || dst.px.busy() || src.as_deref_mut().is_some_and(|s| s.px.busy()));
        j.start(&mut dst.px, (dst.w, dst.h), src.as_deref_mut().map(|s| (&mut s.px, (s.w, s.h))), later, true);
    }
    if dst.hi.is_some() || (src.as_deref().is_some_and(|s| s.hi.is_some()) && dst.want_hi()) {
        let hi = dst.hi.as_deref_mut().unwrap();
        let scale = (hi.sx, hi.sy);
        let (from, src_scale) = match src {
            None => (None, scale),
            Some(s) => match s.hi.as_deref_mut() {
                Some(h) => (Some((&mut h.px, (h.w, h.h))), (h.sx, h.sy)),
                None => (Some((&mut s.px, (s.w, s.h))), (1.0, 1.0)),
            },
        };
        job(scale, src_scale).start(&mut hi.px, (hi.w, hi.h), from, work::enabled(), false);
    }
    dst.touch_hi();
    Ok(Val::UNDEF)
}

/// applyFilter on one plane of the destination, of `scale` pixels per
/// logical pixel: the layer (x, y, w, h) in logical pixels is built at the
/// plane's resolution and filtered with the filter scaled to it.
struct FilterJob {
    f: Filter,
    scale: (f64, f64),
    /// the source's pixels per logical pixel, and its logical size
    src_scale: (f64, f64),
    logical: (u32, u32),
    opaque: bool,
    from: (i32, i32, i32, i32),
    to: (i32, i32),
    layer: (i32, i32, i32, i32),
}

impl FilterJob {
    /// What it does (see work::Mark).
    fn id(&self) -> u64 {
        let (f, t, l) = (self.from, self.to, self.layer);
        let ints = [f.0, f.1, f.2, f.3, t.0, t.1, l.0, l.1, l.2, l.3, self.logical.0 as i32, self.logical.1 as i32, self.opaque as i32];
        let floats = [self.scale.0, self.scale.1, self.src_scale.0, self.src_scale.1];
        let h = ints.iter().fold(self.f.print(), |h, &v| work::mix(h, v as u32 as u64));
        floats.iter().fold(h, |h, v| work::mix(h, v.to_bits()))
    }

    /// Run it on `dst`, `later` as a task. `src`: None for `dst` itself.
    fn start(self, dst: &mut Plane, size: (u32, u32), src: Option<Input>, later: bool, urgent: bool) {
        let mut reads: smallvec::SmallVec<[Input; 1]> = src.into_iter().collect();
        if later {
            work::whole(dst, size, &mut reads, urgent, Some(self.id()), move |to, from| self.run(to, from));
        } else {
            work::now(dst, size, &reads, |to, from| self.run(to, from));
        }
    }

    fn run(self, dst: &mut Band, from: &[Source]) {
        use crate::render::pool::par_rows;
        let FilterJob { f, scale: (hsx, hsy), src_scale, logical, opaque, from: (sx, sy, sw, sh), to: (dx, dy), layer: (ox, oy, lw, lh) } = self;
        // the layer, unclipped, so the filter sees the same surroundings
        let c = |x: i32, s: f64| (x as f64 * s - 0.5).ceil() as i32;
        let (i0, j0, i1, j1) = (c(ox, hsx), c(oy, hsy), c(ox + lw, hsx), c(oy + lh, hsy));
        let (w, h) = (i1 - i0, j1 - j0);
        if w <= 0 || h <= 0 || (w as i64) * (h as i64) > 64 * 1024 * 1024 {
            return;
        }
        let piece = (1 << 18) / w as usize + 1;
        let mut layer = work::scratch((w * h) as usize);
        {
            let src = from.first().copied().unwrap_or(Source { px: &*dst.px, w: dst.w, h: dst.h });
            let at = Sampler { px: src.px, w: src.w as u32, h: src.h as u32, sx: src_scale.0, sy: src_scale.1, lw: logical.0 as i32, lh: logical.1 as i32 };
            // inside the source rectangle only
            let inside = |v: f64, lo: i32, n: i32| v >= lo as f64 && v < (lo + n) as f64;
            let (c0, cols) = sample_run(i0, i1, hsx, (sx - dx) as f64, |x| if inside(x, sx, sw) { at.col(x) } else { None });
            let (r0, rows) = sample_run(j0, j1, hsy, (sy - dy) as f64, |y| if inside(y, sy, sh) { at.row(y) } else { None });
            let run = cols.windows(2).all(|p| p[1] == p[0] + 1);
            if !cols.is_empty() && !rows.is_empty() {
                let first = (r0 - j0) as usize * w as usize;
                par_rows(&mut layer[first..first + rows.len() * w as usize], w as usize, piece, &|k, row| {
                    let srow = src.row(rows[k] as i32);
                    let row = &mut row[(c0 - i0) as usize..][..cols.len()];
                    if run {
                        row.copy_from_slice(&srow[cols[0] as usize..][..cols.len()]);
                    } else {
                        row.iter_mut().zip(&cols).for_each(|(p, &c)| *p = srow[c as usize]);
                    }
                });
            }
        }
        if work::cancelled() {
            return;
        }
        crate::render::filters::apply(&f, &mut layer, w as usize, h as usize);
        // the layer's part inside the plane
        let (x0, x1) = (i0.max(0), i1.min(dst.w));
        if x0 >= x1 {
            return;
        }
        let (hw, n) = (dst.w as usize, (x1 - x0) as usize);
        let (rows, y0) = dst.rows(j0.max(0), j1);
        par_rows(rows, hw, piece, &|k, row| {
            let j = y0 + k as i32;
            let from = &layer[((j - j0) * w + x0 - i0) as usize..][..n];
            let row = &mut row[x0 as usize..][..n];
            if opaque {
                row.iter_mut().zip(from).for_each(|(d, &c)| *d = c | 0xFF00_0000);
            } else {
                row.copy_from_slice(from);
            }
        });
    }
}

fn generate_filter_rect(_t: Val, a: &[Val]) -> R {
    let (x, y, w, h) = rect_arg(a, 0, "sourceRect")?;
    let f = filter_arg(arg(a, 1))?;
    let (l, t, r, b) = f.margins();
    Ok(geom::new_rect(x - l, y - t, w + l + r, h + t + b))
}

pub fn install(c: &mut Classes) {
    let b = define_class("flash.display", "BitmapData", vm().core.object);
    c.bitmap_data = b;
    unsafe {
        (*b).alloc = Some(alloc_bmp);
        (*b).native_ctor = Some(ctor);
    }
    // size and flags read no pixels
    getter(b, "width", |t, _| Ok(Val::int(bmp_q(t)?.w as i32)));
    getter(b, "height", |t, _| Ok(Val::int(bmp_q(t)?.h as i32)));
    getter(b, "transparent", |t, _| Ok(Val::bool(bmp_q(t)?.transparent)));
    getter(b, "rect", |t, _| {
        let b = bmp_q(t)?;
        Ok(geom::new_rect(0.0, 0.0, b.w as f64, b.h as f64))
    });
    method(b, "getPixel", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        Ok(Val::uint(bmp_lo(t)?.get(x, y).map(|c| unmul(c) & 0xFF_FFFF).unwrap_or(0)))
    });
    method(b, "getPixel32", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let b = bmp_lo(t)?;
        let tr = b.transparent;
        Ok(Val::uint(b.get(x, y).map(|c| if tr { unmul(c) } else { c | 0xFF00_0000 }).unwrap_or(0)))
    });
    method(b, "setPixel", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let c = color_arg(a, 2)? & 0xFF_FFFF;
        let b = bmp_lo(t)?;
        b.will_change();
        if let Some(old) = b.get(x, y) {
            let alpha = unmul(old) & 0xFF00_0000;
            set_pixel(b, x, y, premul(alpha | c));
        }
        Ok(Val::UNDEF)
    });
    method(b, "setPixel32", set_pixel32);
    method(b, "fillRect", |t, a| {
        let (x, y, w, h) = rect_arg(a, 0, "rect")?;
        let mut c = color_arg(a, 1)?;
        let b = bmp_q(t)?;
        hi_order(b, None);
        b.will_change();
        if !b.transparent {
            c |= 0xFF00_0000;
        }
        let c = premul(c);
        let (x0, y0, x1, y1) = b.clip(x, y, w, h);
        b.forget_turns((x0, y0, x1, y1));
        let full = (x0, y0, x1, y1) == (0, 0, b.w as i32, b.h as i32) && b.transparent;
        if crate::render::gpu::active() && full {
            b.sent_ver = 0;
            b.log = Some(Box::new(SpriteLog { epoch: next_epoch(), fill: c, ops: Vec::new(), born: FRAME.with(|f| f.get()) }));
            // every pixel is overwritten: from here the pixels can wait
            if !lazy_off() {
                b.set_lazy();
            }
        } else if x0 < x1 && y0 < y1 {
            b.end_old_log();
        }
        if crate::render::gpu::active() && !full && x0 < x1 && y0 < y1 {
            b.log_op(LogOp::Fill { x0, y0, x1, y1, c });
        }
        fill_px(b, x0, y0, x1, y1, c);
        b.touch_kept(x0, y0, x1, y1);
        Ok(Val::UNDEF)
    });
    method(b, "copyPixels", copy_pixels);
    method(b, "copyChannel", copy_channel);
    method(b, "colorTransform", color_transform);
    method(b, "getColorBoundsRect", color_bounds);
    method(b, "scroll", |t, a| {
        let (dx, dy) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let b = bmp(t)?;
        let old = b.pixels().clone();
        let (w, h) = (b.w as i32, b.h as i32);
        if !b.turns.is_empty() {
            b.turns.clear();
        }
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = (x - dx, y - dy);
                if sx >= 0 && sy >= 0 && sx < w && sy < h {
                    b.put(x, y, old[(sy * w + sx) as usize]);
                }
            }
        }
        // the copy scrolls with it when the shift is whole copy pixels
        if let Some(hi) = b.hi.as_deref_mut() {
            let (hx, hy) = (dx as f64 * hi.sx, dy as f64 * hi.sy);
            if (hx - hx.round()).abs() < 1e-6 && (hy - hy.round()).abs() < 1e-6 {
                let (hx, hy, w, h) = (hx.round() as i64, hy.round() as i64, hi.w as i64, hi.h as i64);
                let old = hi.px.clone();
                for y in 0..h {
                    let sy = y - hy;
                    if sy < 0 || sy >= h {
                        continue;
                    }
                    for x in 0..w {
                        let sx = x - hx;
                        if sx >= 0 && sx < w {
                            hi.px[(y * w + x) as usize] = old[(sy * w + sx) as usize];
                        }
                    }
                }
                b.touch_hi();
                return Ok(Val::UNDEF);
            }
        }
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "floodFill", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let mut c = color_arg(a, 2)?;
        let b = bmp(t)?;
        if !b.transparent {
            c |= 0xFF00_0000;
        }
        let c = premul(c);
        let Some(target) = b.get(x, y) else { return Ok(Val::UNDEF) };
        if target == c {
            return Ok(Val::UNDEF);
        }
        let mut stack = vec![(x, y)];
        let (mut x0, mut y0, mut x1, mut y1) = (x, y, x, y);
        while let Some((px, py)) = stack.pop() {
            if b.get(px, py) != Some(target) {
                continue;
            }
            b.put(px, py, c);
            (x0, y0, x1, y1) = (x0.min(px), y0.min(py), x1.max(px), y1.max(py));
            stack.extend([(px + 1, py), (px - 1, py), (px, py + 1), (px, py - 1)]);
        }
        b.touch_rect(x0, y0, x1 + 1, y1 + 1);
        Ok(Val::UNDEF)
    });
    method(b, "clone", |t, _| {
        let src = bmp(t)?;
        let mut n = BmpData::new(0, 0, src.transparent, 0);
        n.born = 0;
        n.w = src.w;
        n.h = src.h;
        n.turns = src.turns.clone();
        if let Some(id) = src.pending {
            n.pending = Some(id);
        } else {
            n.px = copy_plane(&mut src.px, (src.w, src.h));
        }
        if let Some(hi) = src.hi.as_deref_mut() {
            let bytes = hi.px.size() * 4;
            if HI_BYTES.load(std::sync::atomic::Ordering::Relaxed) + bytes <= hi_budget() {
                hi_added(bytes);
                hi_made(src.w, src.h);
                let mut h = Hi::new(hi.w, hi.h, hi.sx, hi.sy, Vec::new());
                h.px = copy_plane(&mut hi.px, (hi.w, hi.h));
                n.hi = Some(Box::new(h));
            }
        }
        Ok(Val::obj(vm().alloc(cls().bitmap_data, ObjKind::Native(Box::new(n)))))
    });
    method(b, "dispose", |t, _| {
        flush_hi();
        let o = this_obj(t)?;
        if let Some(b) = o.native_mut::<BmpData>() {
            b.will_change();
            b.px = Plane::default();
            b.hi = None;
            b.turns = Turns::default();
            b.lazy = false;
            b.log = None;
            b.changes = Vec::new();
            b.pending = None;
            b.w = 0;
            b.h = 0;
            b.disposed = true;
        }
        Ok(Val::UNDEF)
    });
    method(b, "lock", |t, _| {
        bmp_q(t)?.locked = true;
        Ok(Val::UNDEF)
    });
    method(b, "unlock", |t, _| {
        // every change already marked what it touched
        bmp_q(t)?.locked = false;
        Ok(Val::UNDEF)
    });
    method(b, "getPixels", |t, a| {
        let (x, y, w, h) = rect_arg(a, 0, "rect")?;
        let b = bmp(t)?;
        let (x0, y0, x1, y1) = b.clip(x, y, w, h);
        let mut out = Vec::new();
        for py in y0..y1 {
            for px in x0..x1 {
                out.extend_from_slice(&unmul(b.get(px, py).unwrap()).to_be_bytes());
            }
        }
        let ba = vm().alloc(
            crate::builtins::class_named("flash.utils::ByteArray"),
            ObjKind::ByteArray(crate::builtins::bytearray::ByteArrayData { data: out, ..Default::default() }),
        );
        Ok(Val::obj(ba))
    });
    method(b, "draw", draw);
    method(b, "drawWithQuality", draw);
    method(b, "applyFilter", apply_filter);
    super::bitmapops::install(b);
    method(b, "generateFilterRect", generate_filter_rect);

    let ch = define_class("flash.display", "BitmapDataChannel", vm().core.object);
    for (n, v) in [("RED", 1), ("GREEN", 2), ("BLUE", 4), ("ALPHA", 8)] {
        sconst_int(ch, n, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_budget_follows_screen_and_memory() {
        let k = |w: f64| w / 1088.0;
        assert_eq!(budget_for(k(1920.0), Some(32768)), 1536);
        assert_eq!(budget_for(k(2560.0), Some(32768)), 1536);
        assert_eq!(budget_for(k(3840.0), Some(32768)), 3456);
        assert_eq!(budget_for(k(3840.0), Some(8192)), 2048);
        // never less than before, whatever the memory
        assert_eq!(budget_for(k(3840.0), Some(4096)), 1536);
        assert_eq!(budget_for(k(3840.0), None), 1536);
    }

    #[test]
    fn set_pixels_join() {
        let mut s = SetPixels { of: std::ptr::null_mut(), rects: Vec::new() };
        // column by column, then row by row
        (3..9).for_each(|x| (2..7).for_each(|y| s.add(x, y)));
        s.settle();
        assert_eq!(s.rects, [(3, 2, 9, 7)]);
        s.rects.clear();
        (2..7).for_each(|y| (3..9).for_each(|x| s.add(x, y)));
        s.settle();
        assert_eq!(s.rects, [(3, 2, 9, 7)]);
        // corners stay apart
        s.rects.clear();
        [(0, 0), (9, 0), (9, 9), (0, 9), (0, 9)].iter().for_each(|&(x, y)| s.add(x, y));
        s.settle();
        assert_eq!(s.rects, [(0, 0, 1, 1), (9, 0, 10, 1), (9, 9, 10, 10), (0, 9, 1, 10)]);
    }

    #[test]
    fn premultiply_round_trip() {
        // opaque colors are unchanged
        assert_eq!(unmul(premul(0xFF12_3456)), 0xFF12_3456);
        // half alpha loses precision exactly as Flash does: green 0x80
        // is stored as 0x40 and reads back as 0x7F
        let p = premul(0x80FF_8040);
        assert_eq!(p, 0x8080_4020);
        assert_eq!(unmul(p), 0x80FF_7F40);
        assert_eq!(unmul(0x0000_0000), 0);
    }

    #[test]
    fn blend_over_opaque_source_replaces() {
        let mut r = 0x2468_ACE1u32;
        let mut next = || {
            r ^= r << 13;
            r ^= r >> 17;
            r ^= r << 5;
            match r % 5 { 0 => 0, 1 => r | 0xFF00_0000, 2 => r & 0x00FF_FFFF, _ => r }
        };
        for n in 0..700usize {
            let (src, dst): (Vec<u32>, Vec<u32>) = (0..n).map(|_| (next(), next())).unzip();
            for transparent in [true, false] {
                let fill = if transparent { 0 } else { 0xFF00_0000 };
                let want: Vec<u32> = dst.iter().zip(&src).map(|(&d, &c)| if c == 0 { d } else { blend_over(d, c) | fill }).collect();
                let (mut a, mut b) = (dst.clone(), dst.clone());
                put_slice(&mut a, &src, true, transparent);
                put_row(&mut b, src.iter().copied(), true, transparent);
                assert_eq!(a, want);
                assert_eq!(b, want);
            }
        }
        assert_eq!(blend_over(0xFF00_00FF, 0xFFFF_0000), 0xFFFF_0000);
        assert_eq!(blend_over(0xFF00_00FF, 0x0000_0000), 0xFF00_00FF);
    }
}
