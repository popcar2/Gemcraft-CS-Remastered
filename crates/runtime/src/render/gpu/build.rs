//! Building a scene from the display list (on the game thread, after a
//! game frame). Mirrors Renderer::render_object: the same objects, layers
//! and masks, but each object's own drawing becomes a texture, filled by
//! the GPU from the outlines recorded here.

use std::collections::HashMap;
use std::sync::Arc;
use rustc_hash::FxHashMap;

use super::{Item, Layer, Node, Scene, SpriteOp, SpriteOps, SpriteTurn, Sprites, SrcTex, TexId, TexOp, Tf};
use crate::flash::bitmapdata::{bmp_ptr, bmp_ptr_lazy, turns_gen, BmpData, LogOp, Turn};
use crate::gc::Val;
use crate::flash::display::{disp, local_bounds, player, self_bounds, DKind, Disp};
use crate::flash::geom::{CxForm, Mat, Rect};
use crate::object::Obj;
use crate::render::raster::IRect;
use crate::render::still::{self, H};
use crate::render::{filters, interp, shape};

/// Bitmap textures not used for this many scenes are freed.
const KEEP_SCENES: u64 = 150;
/// Object textures not used for this many scenes are freed (animated
/// shapes make a new one every frame).
const KEEP_LEAVES: u64 = 8;
/// Most bytes of object textures kept.
const LEAF_BUDGET: usize = 1 << 30;
/// Leaf texture ids have this bit (bitmap ids are addresses).
const LEAF_BIT: u64 = 1 << 63;
/// Textures of the SWF's bitmaps have this bit, and the bitmap's id.
const SYMBOL_BIT: u64 = 1 << 62;
/// A sprite moved farther than this (logical pixels) is another sprite.
const SPRITE_REACH: i32 = 40;

struct LeafEntry {
    tex: TexId,
    /// relative to the whole-pixel part of the matrix it was drawn with
    rect: (i32, i32, i32, i32),
    /// the fractional part of that matrix's translation
    frac: (f64, f64),
    used: u64,
    bytes: usize,
}

struct BmpEntry {
    version: u64,
    size: (u32, u32),
    used: u64,
    /// large bitmaps: a hash of each HASH_TILE texture tile as the GPU has
    /// it, so a bitmap redrawn whole with few real changes (the game
    /// clears and redraws its building layers whenever one is built) is
    /// sent as the tiles that differ
    hashes: Option<Box<[u64]>>,
    /// full sends left before hashing is tried again, after it found most
    /// of the bitmap changed
    cool: u8,
    /// the fingerprints of its strips of rows (work::STRIP) as the GPU has
    /// it, if known
    strips: Option<Vec<u64>>,
}

impl BmpEntry {
    fn new(version: u64, size: (u32, u32), used: u64) -> BmpEntry {
        BmpEntry { version, size, used, hashes: None, cool: 0, strips: None }
    }
}

/// Texture tiles hashed for BmpEntry::hashes (texels each way).
const HASH_TILE: u32 = 64;
/// Bitmaps with fewer texels are always sent whole when not patched.
const HASH_MIN: u64 = 256 * 1024;
/// Full sends without hashing after most of a bitmap was found changed.
const HASH_COOL: u8 = 8;

#[derive(Clone, Copy)]
struct LogPos {
    src: usize,
    w: i32,
    h: i32,
    dst: (i32, i32),
    /// where it is shown (its place with the game's rounding taken out)
    /// and how fast that moves per frame
    est: (f64, f64),
    /// the game's places in the frames before (oldest first), newest last
    hist: [(i32, i32); HIST],
    n: u8,
    /// for a pre-turned frame (see bitmapdata::Turn): the object turned
    /// (0: none), its pivot from the sprite's corner, the frame's angle
    /// and the angle shown (eased toward the frame's: the game steps)
    key: usize,
    pv: (f64, f64),
    angle: f64,
    shown: f64,
}

const HIST: usize = 8;

/// The difference a - b of two angles, in -pi..pi.
fn turn_diff(a: f64, b: f64) -> f64 {
    let d = a - b;
    // within a turn the remainder is d itself (fmod is slow)
    let d = if d.abs() < std::f64::consts::TAU { d } else { d % std::f64::consts::TAU };
    if d > std::f64::consts::PI {
        d - std::f64::consts::TAU
    } else if d < -std::f64::consts::PI {
        d + std::f64::consts::TAU
    } else {
        d
    }
}

/// How far a shown angle moves toward the game's in one game frame: half
/// the way, at least TURN_MIN (a quarter turn takes ~5 frames).
const TURN_MIN: f64 = std::f64::consts::PI / 32.0;

impl LogPos {
    fn at(src: usize, w: i32, h: i32, dst: (i32, i32)) -> LogPos {
        let mut hist = [(0, 0); HIST];
        hist[HIST - 1] = dst;
        LogPos { src, w, h, dst, est: (dst.0 as f64, dst.1 as f64), hist, n: 1, key: 0, pv: (0.0, 0.0), angle: 0.0, shown: 0.0 }
    }

    /// A pre-turned frame: places follow its pivot (whole pixels of it),
    /// so frames of different sizes line up.
    fn turned(src: usize, w: i32, h: i32, dst: (i32, i32), key: usize, pv: (f64, f64), angle: f64) -> LogPos {
        let p = (dst.0 + pv.0.floor() as i32, dst.1 + pv.1.floor() as i32);
        LogPos { key, pv, angle, shown: angle, ..LogPos::at(src, w, h, p) }
    }

    /// Where the sprite's pivot is shown for an estimated place `est`.
    fn pivot_at(&self, est: (f64, f64)) -> (f64, f64) {
        (est.0 + self.pv.0 - self.pv.0.floor(), est.1 + self.pv.1 - self.pv.1.floor())
    }

    /// This sprite, a frame after `prev`. The game rounds sprites to whole
    /// pixels, so a slow one steps a pixel, waits, steps again; the shown
    /// position is a straight line fitted through its last few places,
    /// read at now, which is exact for steady motion and never more than
    /// a pixel from the game's place. A jump or turn restarts the fit.
    fn after(mut self, prev: &LogPos) -> LogPos {
        let mut hist = prev.hist;
        hist.rotate_left(1);
        hist[HIST - 1] = self.dst;
        let mut n = (prev.n as usize + 1).min(HIST);
        loop {
            // both axes at once
            let pts = &hist[HIST - n..];
            let m = n as f64;
            let mx = (m - 1.0) / 2.0;
            let mut my = [0.0f64; 2];
            for p in pts {
                my[0] += p.0 as f64;
                my[1] += p.1 as f64;
            }
            my[0] /= m;
            my[1] /= m;
            let (mut sxy, mut sxx) = ([0.0f64; 2], 0.0);
            for (i, p) in pts.iter().enumerate() {
                let dx = i as f64 - mx;
                sxy[0] += dx * (p.0 as f64 - my[0]);
                sxy[1] += dx * (p.1 as f64 - my[1]);
                sxx += dx * dx;
            }
            let line = |k: usize| my[k] + if sxx > 0.0 { sxy[k] / sxx } else { 0.0 } * (m - 1.0 - mx);
            let (ex, ey) = (line(0), line(1));
            if n <= 2 || ((ex - self.dst.0 as f64).abs() <= 1.0 && (ey - self.dst.1 as f64).abs() <= 1.0) {
                self.est = (ex, ey);
                break;
            }
            // the line no longer fits (a turn or a jump): keep the recent part
            n = 2.max(n / 2);
        }
        if (self.est.0 - self.dst.0 as f64).abs() > 1.0 || (self.est.1 - self.dst.1 as f64).abs() > 1.0 {
            self.est = (self.dst.0 as f64, self.dst.1 as f64);
            n = 1;
        }
        // the angle eases toward the game's (which steps between frames
        // and snaps round corners); a jump or another object snaps it
        self.shown = self.angle;
        if self.key != 0 && prev.key == self.key && n > 1 {
            let d = turn_diff(self.angle, prev.shown);
            let step = (d.abs() * 0.5).max(TURN_MIN).min(d.abs());
            self.shown = prev.shown + step.copysign(d);
        }
        self.hist = hist;
        self.n = n as u8;
        self
    }
}

struct LogEntry {
    epoch: u64,
    /// (made on the sprite thread for a big log)
    ops: Arc<std::sync::OnceLock<Vec<LogPos>>>,
    used: u64,
}

/// Sprite logs with at least this many sprites are finished on the
/// sprite thread.
const SPRITES_AWAY: usize = 2000;

/// What sprite_ops needs of a log operation, its textures looked up
/// (Skip: one not drawn).
#[derive(Clone, Copy)]
enum WOp {
    Copy { src: SrcTex, sx: i32, sy: i32, w: i32, h: i32, blend: bool, alpha: Option<(SrcTex, i32, i32)> },
    Fill { x0: i32, y0: i32, x1: i32, y1: i32, c: u32 },
    Skip,
}

/// One operation of a sprite log as Builder::sprites hands it to the job:
/// the copy it makes (an index in the job's `uniq`, or FILL_BIT and an
/// index in its `fills`) and where it goes.
#[derive(Clone, Copy)]
struct SeqOp {
    u: u32,
    dx: i32,
    dy: i32,
    blend: bool,
}

const FILL_BIT: u32 = 1 << 31;

/// A copy (source rectangle, alpha) as many sprites of a log make it, with
/// what was looked up for it.
#[derive(Clone, Copy)]
struct Uniq {
    sp: Option<*mut BmpData>,
    part: Option<Part>,
    alpha_sheet: Option<(Option<*mut BmpData>, i32, i32)>,
    sx: i32,
    sy: i32,
    w: i32,
    h: i32,
    tex: Option<SrcTex>,
    alpha_tex: Option<(SrcTex, i32, i32)>,
    /// drawn (its textures were found)
    ok: bool,
}

// the job only compares the sheet pointers (as numbers)
unsafe impl Send for Uniq {}

/// The rest of Builder::sprites' work on one log, which needs no game
/// state: matching each sprite with its earlier self, the places and
/// angles shown, the ops for the GPU.
struct SpriteJob {
    seq: Vec<SeqOp>,
    uniq: Vec<Uniq>,
    fills: Vec<(i32, i32, i32, i32, u32)>,
    prev: Option<LogEntry>,
    epoch: u64,
    interp: bool,
    frames: Vec<Arc<Frames>>,
    frame: u64,
    size: (u32, u32),
}

impl SpriteJob {
    /// Each operation of the log as Builder::sprites used to give it: its
    /// place (LogPos), its turned part, and what the GPU draws (WOp).
    fn expand(seq: &[SeqOp], uniq: &[Uniq], fills: &[(i32, i32, i32, i32, u32)]) -> (Vec<WOp>, Vec<LogPos>, Vec<Option<Part>>) {
        let mut wops = Vec::with_capacity(seq.len());
        let mut pos = Vec::with_capacity(seq.len());
        let mut parts = Vec::with_capacity(seq.len());
        for o in seq {
            if o.u & FILL_BIT != 0 {
                let (x0, y0, x1, y1, c) = fills[(o.u & !FILL_BIT) as usize];
                parts.push(None);
                pos.push(LogPos::at(0, x1 - x0, y1 - y0, (x0, y0)));
                wops.push(WOp::Fill { x0, y0, x1, y1, c });
                continue;
            }
            let q = &uniq[o.u as usize];
            let (w, h) = (q.w, q.h);
            let sp = q.sp.map_or(1, |p| p as usize);
            parts.push(q.part);
            pos.push(match q.part {
                Some(Part { turn: t, x, y, .. }) => LogPos::turned(sp, w, h, (o.dx, o.dy), t.key, (t.pivot.0 - x as f64, t.pivot.1 - y as f64), t.angle),
                None => LogPos::at(sp, w, h, (o.dx, o.dy)),
            });
            wops.push(match (q.ok, q.tex) {
                (true, Some(src)) => WOp::Copy { src, sx: q.sx, sy: q.sy, w, h, blend: o.blend, alpha: q.alpha_tex },
                _ => WOp::Skip,
            });
        }
        (wops, pos, parts)
    }

    fn run(self) -> (Vec<SpriteOp>, Vec<LogPos>) {
        let SpriteJob { seq, uniq, fills, prev, epoch, interp, frames, frame, size } = self;
        let (wops, mut pos, parts) = SpriteJob::expand(&seq, &uniq, &fills);
        drop((seq, uniq, fills));
        // (the one before is done first, on the same thread)
        let prev = prev.as_ref().map(|p| (p.epoch, p.ops.wait()));
        // each sprite's earlier self, if any
        let matched: Vec<Option<usize>> = match prev {
            Some((e, p)) if e == epoch => (0..pos.len()).map(|i| (i < p.len()).then_some(i)).collect(),
            Some((_, p)) if interp => match_sprites(&pos, p),
            _ => vec![None; pos.len()],
        };
        let same = prev.is_some_and(|p| p.0 == epoch);
        // shown positions (and angles) now and a frame earlier
        let mut pest: Vec<(f64, f64)> = Vec::with_capacity(pos.len());
        let mut pshown: Vec<f64> = Vec::with_capacity(pos.len());
        for (i, m) in matched.iter().enumerate() {
            match (m, prev) {
                (Some(j), Some((_, p))) => {
                    let before = &p[*j];
                    if same {
                        // nothing was drawn again: it stays where it is shown
                        pos[i] = *before;
                    } else {
                        pos[i] = pos[i].after(before);
                    }
                    pest.push(before.est);
                    pshown.push(if before.key == pos[i].key { before.shown } else { pos[i].shown });
                }
                _ => {
                    pest.push(pos[i].est);
                    pshown.push(pos[i].shown);
                }
            }
        }
        let mut out = Vec::with_capacity(wops.len());
        for (i, op) in wops.iter().enumerate() {
            match *op {
                WOp::Copy { src, mut sx, mut sy, mut w, mut h, blend, mut alpha } => {
                    let p = &pos[i];
                    let (mut dst, mut pdst) = (p.est, pest[i]);
                    let mut turn = None;
                    if p.key != 0 {
                        // the frame turned closest to the angle shown,
                        // turned the rest of the way about its pivot
                        if let Some((f, x, y)) = parts[i].as_ref().and_then(|t| turned_frame(&frames, t, w, h, p.shown)) {
                            let (ox, oy) = (f.rect.0 - x, f.rect.1 - y);
                            (sx, sy, w, h) = (sx + ox, sy + oy, f.rect.2 - f.rect.0, f.rect.3 - f.rect.1);
                            if let Some((_, ax, ay)) = alpha.as_mut() {
                                (*ax, *ay) = (*ax + ox, *ay + oy);
                            }
                            let pv = (f.pivot.0 - f.rect.0 as f64, f.pivot.1 - f.rect.1 as f64);
                            let (c, pc) = (p.pivot_at(p.est), p.pivot_at(pest[i]));
                            dst = (c.0 - pv.0, c.1 - pv.1);
                            pdst = (pc.0 - pv.0, pc.1 - pv.1);
                            let angle = turn_diff(p.shown, f.angle);
                            let pangle = angle + turn_diff(pshown[i], p.shown);
                            if angle != 0.0 || pangle != 0.0 {
                                turn = Some(SpriteTurn { pivot: pv, angle, pangle });
                            }
                        } else {
                            let off = (p.pv.0.floor(), p.pv.1.floor());
                            dst = (dst.0 - off.0, dst.1 - off.1);
                            pdst = (pdst.0 - off.0, pdst.1 - off.1);
                        }
                    }
                    out.push(SpriteOp::Copy { src, sx, sy, w, h, dst, pdst, blend, alpha, turn });
                }
                WOp::Fill { x0, y0, x1, y1, c } => out.push(SpriteOp::Fill { x0, y0, x1, y1, c }),
                WOp::Skip => {}
            }
        }
        if crate::log::env_flag!("GCCS_SPRITE_STATS") && frame % 30 == 0 {
            let copies = out.iter().filter(|o| matches!(o, SpriteOp::Copy { .. })).count();
            let moving = out.iter().filter(|o| o.moving()).count();
            let turned = pos.iter().filter(|p| p.key != 0).count();
            let turning = out.iter().filter(|o| matches!(o, SpriteOp::Copy { turn: Some(t), .. } if t.angle != t.pangle)).count();
            eprintln!("[sprites] {}x{}: {} ops, {} sprites, {} moving, {} pre-turned, {} turning", size.0, size.1, out.len(), copies, moving, turned, turning);
        }
        (out, pos)
    }
}

/// Run `job` on the sprite thread (one, so jobs run in order).
fn sprite_thread(job: Box<dyn FnOnce() + Send>) {
    static TX: std::sync::OnceLock<std::sync::Mutex<std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::Builder::new()
            .name("sprites".into())
            .spawn(move || {
                while let Ok(j) = rx.recv() {
                    j();
                }
            })
            .expect("no sprite thread");
        std::sync::Mutex::new(tx)
    });
    tx.lock().unwrap().send(job).expect("the sprite thread is gone");
}

struct Job {
    o: *mut Obj,
    m: Mat,
    mask: bool,
    r: IRect,
    tex: TexId,
}

// leaves are rasterized on the render threads after the display list is
// walked; the objects are only read then
unsafe impl Sync for Job {}
unsafe impl Send for Job {}

pub struct Builder {
    frame: u64,
    serial: u64,
    leaves: HashMap<(u64, u64), LeafEntry>,
    leaf_bytes: usize,
    bitmaps: FxHashMap<TexId, BmpEntry>,
    logs: HashMap<usize, LogEntry>,
    turned: TurnCache,
    next_leaf: u64,
    tex: Vec<TexOp>,
    jobs: Vec<Job>,
    stage_m: Mat,
    scale: f64,
    view: IRect,
    max_tex: i32,
    interp: bool,
    /// "Apply Lanczos filter", as it stood when this build started
    lanczos: bool,
    /// seconds in bitmap_tex this build (GCCS_HITCHES)
    bt: f64,
    /// GCCS_PATCH_VERIFY: what the GPU's copy of each bitmap holds
    shadow: FxHashMap<TexId, Vec<u32>>,
    /// patches checked and pixels found wrong
    checked: (u64, u64),
}

/// Shared across the threads recording leaves.
struct JobsOut(*mut Vec<crate::render::VPath>);
unsafe impl Sync for JobsOut {}

fn finish(h: &H) -> u64 {
    let (a, b) = h.key();
    a ^ b.rotate_left(32)
}

impl Default for Builder {
    fn default() -> Builder {
        Builder::new()
    }
}

impl Builder {
    pub fn new() -> Builder {
        Builder {
            frame: 0,
            serial: 0,
            leaves: HashMap::new(),
            leaf_bytes: 0,
            bitmaps: FxHashMap::default(),
            logs: HashMap::new(),
            turned: TurnCache::default(),
            next_leaf: 0,
            tex: Vec::new(),
            jobs: Vec::new(),
            stage_m: Mat::IDENTITY,
            scale: 1.0,
            view: IRect::EMPTY,
            max_tex: 8192,
            interp: interp::enabled(),
            lanczos: false,
            bt: 0.0,
            shadow: FxHashMap::default(),
            checked: (0, 0),
        }
    }

    /// The scene of the stage as it is now, for an output of `out` pixels.
    pub fn build(&mut self, out: (i32, i32), at: f64, step: f64) -> Scene {
        let c0 = crate::window::hitch_clock();
        crate::flash::bitmapdata::flush_hi();
        let c1 = crate::window::hitch_clock();
        let p = player();
        crate::render::prepare_gpu(p.stage);
        let c2 = crate::window::hitch_clock();
        self.bt = 0.0;
        self.frame += 1;
        self.serial += 1;
        self.max_tex = super::max_texture();
        let l = crate::swfdata::lib();
        let (ox, oy, fw, fh) = crate::render::frame_layout(out.0, out.1);
        let k = (fw as f64 / l.stage_w, fh as f64 / l.stage_h);
        self.stage_m = Mat { a: k.0, b: 0.0, c: 0.0, d: k.1, tx: ox as f64, ty: oy as f64 };
        self.scale = k.0.min(k.1);
        self.lanczos = crate::render::lanczos::enabled();
        // drawings are kept a whole screen past its edges: the window
        // shows things between their places in two game frames, and a
        // sliding screen moves far in one (the skills screen's bottom was
        // cut off while it slid away)
        let pad = out.0.max(out.1).max(64);
        self.view = IRect { x0: -pad, y0: -pad, x1: out.0 + pad, y1: out.1 + pad };
        let root = self.node(p.stage, Some(Tf::fixed(self.stage_m)), false, &Mat::IDENTITY, &CxForm::IDENTITY, 0).unwrap_or(Node {
            tf: Tf::fixed(self.stage_m),
            layer: None,
            items: Vec::new(),
            hash: 0,
            moving: false,
        });
        let c3 = crate::window::hitch_clock();
        self.run_jobs();
        let c4 = crate::window::hitch_clock();
        self.evict();
        let c5 = crate::window::hitch_clock();
        crate::window::hitch(&format!("scene build parts: flush {:.1} prepare {:.1} walk {:.1} (bitmap copies {:.1}) leaves {:.1} evict {:.1}, total", (c1 - c0) * 1e3, (c2 - c1) * 1e3, (c3 - c2) * 1e3, self.bt * 1e3, (c4 - c3) * 1e3, (c5 - c4) * 1e3), 0, (c5 - c0) * 1e3);
        Scene {
            at,
            step,
            stage: (l.stage_w, l.stage_h),
            bg: 0xFF00_0000 | (p.background & 0xFF_FFFF),
            tex: std::mem::take(&mut self.tex),
            moving: root.moving,
            root,
            serial: self.serial,
        }
    }

    fn tf_of(&self, d: &Disp) -> Tf {
        let valid = self.interp && interp::prev_valid(d);
        Tf {
            m: d.matrix,
            pm: (valid && d.prev_matrix != d.matrix).then_some(d.prev_matrix),
            cx: d.cxform,
            pcx: (valid && d.prev_cxform != d.cxform).then_some(d.prev_cxform),
            scroll: d.scroll_rect,
            pscroll: if valid && d.prev_scroll != d.scroll_rect { d.prev_scroll } else { None },
        }
    }

    /// The node of `o`. `root`: drawn with this transform, as the stage or
    /// a mask is (visibility and the object's own effects do not count).
    /// `pfull` is the parent's device matrix and `pcx` its color
    /// transform (both as now).
    fn node(&mut self, o: *mut Obj, root: Option<Tf>, mask: bool, pfull: &Mat, pcx: &CxForm, depth: u32) -> Option<Node> {
        if o.is_null() || depth > 200 {
            return None;
        }
        let ob = unsafe { &*o };
        let d = disp(ob);
        let is_root = root.is_some();
        let tf = match root {
            Some(tf) => tf,
            None => {
                if !d.visible || d.is_mask {
                    return None;
                }
                self.tf_of(d)
            }
        };
        let cx = if is_root { *pcx } else { pcx.mul(&tf.cx) };
        if !mask && d.filters.is_empty() && !is_root {
            let pcx_prev = pcx.mul(&tf.pcx.unwrap_or(tf.cx));
            let gone = |c: &CxForm| c.mul[3] <= 0.0 && c.add[3] <= 0.0;
            if gone(&cx) && gone(&pcx_prev) {
                return None;
            }
        }
        let full = pfull.mul(&tf.m);
        let inner = match tf.scroll {
            Some((sx, sy, _, _)) => full.mul(&Mat { tx: -sx, ty: -sy, ..Mat::IDENTITY }),
            None => full,
        };
        let mut h = H::new(depth as u64);
        let mut moving = false;
        let normal = !is_root && !mask;
        let filters: Vec<filters::Filter> = if normal {
            d.filters.iter().filter_map(|f| filters::from_val(*f)).map(|f| f.scaled(self.scale, self.scale)).collect()
        } else {
            Vec::new()
        };
        let layered = normal && still::layered(d, &cx, !filters.is_empty());
        // inside a layer, drawing starts again from no color transform
        let ccx = if layered { CxForm::IDENTITY } else { cx };
        let mut items = Vec::new();
        self.own(o, &inner, mask, &mut items, &mut h, &mut moving);
        let children = d.children.clone();
        let mut i = 0;
        while i < children.len() {
            let ch = children[i];
            let cd = disp(unsafe { &*ch });
            if cd.clip_depth > 0 {
                let mut j = i + 1;
                while j < children.len() && disp(unsafe { &*children[j] }).depth <= cd.clip_depth as i32 {
                    j += 1;
                }
                let mtf = Tf { cx: CxForm::IDENTITY, pcx: None, ..self.tf_of(cd) };
                let bounds = local_bounds(unsafe { &*ch });
                if let Some(mn) = self.node(ch, Some(mtf), true, &inner, &CxForm::IDENTITY, depth + 1) {
                    let mut nodes = Vec::new();
                    for &it in &children[i + 1..j] {
                        if let Some(n) = self.node(it, None, mask, &inner, &ccx, depth + 1) {
                            nodes.push(n);
                        }
                    }
                    if !nodes.is_empty() {
                        h.u(6);
                        hash_child(&mut h, &mn);
                        moving |= mn.moving || mn.tf.moving();
                        for n in &nodes {
                            hash_child(&mut h, n);
                            moving |= n.moving || n.tf.moving();
                        }
                        items.push(Item::Clipped { mask: Box::new(mn), bounds, items: nodes });
                    }
                }
                i = j;
                continue;
            }
            if let Some(n) = self.node(ch, None, mask, &inner, &ccx, depth + 1) {
                hash_child(&mut h, &n);
                moving |= n.moving || n.tf.moving();
                items.push(Item::Child(n));
            }
            i += 1;
        }
        let layer = if layered {
            let reach = if tf.scroll.is_some() {
                full.transform_rect(&local_bounds(ob))
            } else {
                crate::render::reach_bounds(o, &full, self.scale, false, 0)
            };
            let mask_node = if d.mask.is_null() {
                None
            } else {
                let mo = d.mask;
                let (cur, prev) = concat_both(mo, self.interp);
                let mtf = Tf { m: cur, pm: (prev != cur).then_some(prev), ..Tf::fixed(cur) };
                let n = self.node(mo, Some(mtf), true, &self.stage_m.clone(), &CxForm::IDENTITY, depth + 1);
                if let Some(n) = &n {
                    h.u(4);
                    hash_child(&mut h, n);
                    moving |= n.moving || n.tf.moving();
                }
                n.map(Box::new)
            };
            h.u(d.blend as u64);
            for f in &filters {
                let _ = std::fmt::Write::write_fmt(&mut h, format_args!("{f:?}"));
            }
            Some(Box::new(Layer { filters, blend: d.blend, mask: mask_node, reach, full }))
        } else {
            None
        };
        Some(Node { tf, layer, items, hash: finish(&h), moving })
    }

    /// The object's own drawing as items.
    fn own(&mut self, o: *mut Obj, m: &Mat, mask: bool, items: &mut Vec<Item>, h: &mut H, moving: &mut bool) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        if let DKind::Bitmap { data, smoothing, snapping } = &d.kind {
            let (data, smooth, snap) = (*data, *smoothing, *snapping == crate::render::shrink::ALWAYS);
            if !d.opaque_bg.is_nullish() {
                let col = crate::conv::to_uint32(d.opaque_bg).unwrap_or(0);
                let b = local_bounds(ob);
                if !b.is_empty_bounds() {
                    let color = if mask { 0xFFFF_FFFF } else { 0xFF00_0000 | col };
                    h.u(color as u64);
                    items.push(Item::Solid { color, rect: b });
                }
            }
            if let Some(it) = self.bitmap_item(data, smooth, snap, mask, h, moving) {
                items.push(it);
            }
            return;
        }
        let graphics = d.graphics.as_obj().and_then(|g| g.native::<crate::flash::graphics::GraphicsData>());
        let has_graphics = graphics.is_some_and(|g| !g.cmds.is_empty());
        let has_kind = matches!(d.kind, DKind::Shape | DKind::Morph | DKind::StaticText | DKind::Text(_));
        let bg = !d.opaque_bg.is_nullish();
        if !has_kind && !has_graphics && !bg {
            return;
        }
        let mut b = self_bounds(ob);
        if bg {
            b.union(&local_bounds(ob));
        }
        if b.is_empty_bounds() {
            return;
        }
        let det = m.a * m.d - m.b * m.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return;
        }
        // upright text stands on whole pixels wherever it is, so one drawing
        // does for all its places (and it looks the same moving and still)
        let text = !has_graphics && matches!(d.kind, DKind::StaticText | DKind::Text(_));
        let m = &if text { crate::render::textfit::placed(m) } else { *m };
        let whole_px = text && m.tx == m.tx.floor() && m.ty == m.ty.floor();
        // strokes that do not scale reach past the bounds
        let mut fixed = 0.0f64;
        match &d.kind {
            DKind::Shape => {
                if let Some(g) = d.symbol.and_then(shape::shape) {
                    fixed = fixed.max(g.fixed_pad);
                }
            }
            DKind::Morph => {
                if let Some(g) = d.symbol.and_then(|id| shape::morph_at(id, d.ratio)) {
                    fixed = fixed.max(g.fixed_pad);
                }
            }
            _ => {}
        }
        if let Some((_, g)) = graphics.and_then(|g| g.geom.as_ref()) {
            fixed = fixed.max(g.fixed_pad);
        }
        let dev = m.transform_rect(&b);
        let pad = 3.0 + fixed * self.scale;
        let whole = IRect::cover(dev.x0 - pad, dev.y0 - pad, dev.x1 + pad, dev.y1 + pad);
        let mut r = whole.intersect(&self.view);
        if r.is_empty() {
            return;
        }
        let max = self.max_tex;
        if r.w() > max || r.h() > max {
            r = IRect { x0: r.x0, y0: r.y0, x1: r.x0 + r.w().min(max), y1: r.y0 + r.h().min(max) };
        }
        let clipped = r != whole;
        let mut kh = H::new(0x1EAF);
        still::own(o, &mut kh);
        kh.u(mask as u64 | (self.lanczos as u64) << 1);
        let (fx, fy) = (m.tx.floor(), m.ty.floor());
        // an object only moving (not turning or scaling) between the game
        // frames keeps one drawing, placed between pixels by the GPU; once
        // it stops it is drawn again at its exact place (a sliding screen
        // drew every text and shape again each frame)
        let sliding = !clipped && !whole_px && self.interp && translated(ob);
        if sliding {
            kh.u(0x511D);
            for v in [m.a, m.b, m.c, m.d, self.scale] {
                kh.f(v);
            }
        } else {
            for v in [m.a, m.b, m.c, m.d, m.tx - fx, m.ty - fy, self.scale] {
                kh.f(v);
            }
        }
        if clipped {
            kh.f(fx);
            kh.f(fy);
            kh.u(((r.x0 as u32 as u64) << 32) | r.y0 as u32 as u64);
            kh.u(((r.w() as u32 as u64) << 32) | r.h() as u32 as u64);
        }
        let key = kh.key();
        let (ix, iy) = (fx as i32, fy as i32);
        let (tex, rect, frac) = match self.leaves.get_mut(&key) {
            Some(e) => {
                e.used = self.frame;
                (e.tex, (e.rect.0 + ix, e.rect.1 + iy, e.rect.2, e.rect.3), e.frac)
            }
            None => {
                self.next_leaf += 1;
                let tex = LEAF_BIT | self.next_leaf;
                let bytes = r.w() as usize * r.h() as usize * 4;
                self.leaf_bytes += bytes;
                let frac = (m.tx - fx, m.ty - fy);
                self.leaves.insert(key, LeafEntry { tex, rect: (r.x0 - ix, r.y0 - iy, r.w(), r.h()), frac, used: self.frame, bytes });
                self.jobs.push(Job { o, m: *m, mask, r, tex });
                (tex, (r.x0, r.y0, r.w(), r.h()), frac)
            }
        };
        // the fingerprint holds what is drawn relative to the object, not
        // where: the texture (made at a fixed offset and fraction from the
        // object's whole-pixel origin) is placed by the matrix, which every
        // use of the fingerprint takes into account; a moved object keeps
        // its fingerprint, so layers holding it are not drawn again
        h.u(tex);
        h.u((((rect.0 - ix) as u32 as u64) << 32) | (rect.1 - iy) as u32 as u64);
        // the matrix the drawing was made with, at today's whole pixels
        let drawn = Mat { tx: fx + frac.0, ty: fy + frac.1, ..*m };
        items.push(Item::Leaf { tex, rect, inv: drawn.invert() });
    }

    fn bitmap_item(&mut self, data: crate::gc::Val, smooth: bool, snap: bool, mask: bool, h: &mut H, moving: &mut bool) -> Option<Item> {
        let b = unsafe { &mut *bmp_ptr_lazy(data)? };
        if b.disposed || b.w == 0 || b.h == 0 {
            return None;
        }
        if mask {
            h.u(0xB17);
            return Some(Item::Solid { color: 0xFFFF_FFFF, rect: Rect::xywh(0.0, 0.0, b.w as f64, b.h as f64) });
        }
        if b.log.is_some() {
            let s = self.sprites(b, smooth);
            h.u(0x5B);
            h.u(b.log.as_ref().map_or(0, |l| l.epoch));
            h.u(s.ops.len() as u64);
            // (one made away is taken to move: it is a crowd)
            if s.ops.away || s.ops.iter().any(|o| o.moving()) {
                *moving = true;
            }
            return Some(Item::Sprites(Box::new(s)));
        }
        let t = self.bitmap_tex(b)?;
        h.u(t.tex);
        h.u(b.version);
        let lanczos = !smooth && self.lanczos;
        let shrink = crate::render::shrink::wanted(t.k, self.scale);
        h.u(smooth as u64 | (lanczos as u64) << 1 | (shrink as u64) << 2 | (snap as u64) << 3);
        Some(Item::Bitmap { tex: t.tex, tw: t.tw, th: t.th, k: t.k, smooth, lanczos, shrink, snap })
    }

    /// The bitmap's texture, sent again when it changed.
    fn bitmap_tex(&mut self, b: &mut BmpData) -> Option<SrcTex> {
        // timed only for GCCS_HITCHES (it runs for every sprite)
        if !crate::log::env_flag!("GCCS_HITCHES") {
            return self.bitmap_tex_(b);
        }
        let t0 = crate::window::hitch_clock();
        let r = self.bitmap_tex_(b);
        self.bt += crate::window::hitch_clock() - t0;
        r
    }

    fn bitmap_tex_(&mut self, b: &mut BmpData) -> Option<SrcTex> {
        let id = b as *const BmpData as u64;
        b.decode();
        let max = self.max_tex as u32;
        let (w, h, k) = match b.hi.as_deref() {
            Some(hi) if hi.w <= max && hi.h <= max && !crate::render::shrink::plain(self.scale) => (hi.w, hi.h, (hi.sx, hi.sy)),
            _ => (b.w, b.h, (1.0, 1.0)),
        };
        if w > max || h > max || w == 0 || h == 0 {
            return None;
        }
        let entry = self.bitmaps.remove(&id).filter(|e| e.size == (w, h));
        let have = entry.as_ref().map(|e| e.version);
        let mut e = entry.unwrap_or_else(|| BmpEntry::new(0, (w, h), 0));
        (e.version, e.used) = (b.version, self.frame);
        if have != Some(b.version) {
            // only the parts that changed, when they are known and few
            let mut parts = b.take_changes(have).and_then(|c| changed_parts(b, &c, (w, h)));
            let px = sent_px(b, k);
            let strips = sent_strips(b, k).map(|s| s.to_vec());
            // redrawn whole: the rows that can differ from the GPU's
            let rows = match (&parts, &e.strips, &strips) {
                (None, Some(a), Some(b)) if have.is_some() && a.len() == b.len() => Some(differing_rows(a, b, h)),
                _ => None,
            };
            e.strips = strips;
            if px.len() < (w * h) as usize {
                if have.is_some() {
                    self.tex.push(TexOp::Free(id));
                }
                return None;
            }
            match (&parts, e.hashes.as_deref_mut()) {
                // the GPU's tile hashes follow the patch
                (Some(parts), Some(hs)) => {
                    for &(x, y, pw, ph, _) in parts {
                        rehash(px, (w, h), hs, (x, y, x + pw, y + ph));
                    }
                }
                // sent whole: only the tiles that differ from the GPU's
                (None, Some(_)) => parts = self.differing_tiles(&mut e, px, rows.as_deref()),
                // (without hashes: the rows)
                (None, None) => {
                    if let Some(r) = rows.filter(|r| r.iter().map(|r| r.1 - r.0).sum::<u32>() * 2 <= h) {
                        let of = |&(y0, y1): &(u32, u32)| (0, y0, w, y1 - y0, px[(y0 * w) as usize..(y1 * w) as usize].to_vec());
                        parts = Some(r.iter().map(of).collect());
                    }
                }
                _ => {}
            }
            if let Some(parts) = parts {
                if crate::log::env_flag!("GCCS_PATCH_VERIFY") {
                    self.verify_patch(id, b, &parts, (w, h));
                }
                if !parts.is_empty() {
                    self.tex.push(TexOp::Patch { id, parts });
                }
                self.bitmaps.insert(id, e);
                return Some(SrcTex { tex: id, tw: w, th: h, k });
            }
            if crate::log::env_flag!("GCCS_TRACE_UPLOADS") && w * h > 1_000_000 {
                eprintln!("[upload] frame {} {}x{} (logical {}x{}) version {} log {}", self.frame, w, h, b.w, b.h, b.version, b.log.is_some());
            }
            if e.hashes.is_none() && w as u64 * h as u64 >= HASH_MIN && !no_tile_hashes() {
                if e.cool > 0 {
                    e.cool -= 1;
                } else {
                    e.hashes = Some(tile_hashes(px, (w, h)));
                }
            }
            let px = px.to_vec();
            if crate::log::env_flag!("GCCS_PATCH_VERIFY") {
                self.shadow.insert(id, px.clone());
            }
            self.tex.push(TexOp::Upload { id, w, h, px });
        }
        self.bitmaps.insert(id, e);
        Some(SrcTex { tex: id, tw: w, th: h, k })
    }

    /// The tiles of `px` whose hashes differ from what the GPU has (None:
    /// most of them, send it whole). The entry's hashes become px's.
    /// `rows`: the only ones that can differ, if known.
    fn differing_tiles(&mut self, e: &mut BmpEntry, px: &[u32], rows: Option<&[(u32, u32)]>) -> Option<Vec<(u32, u32, u32, u32, Vec<u32>)>> {
        let (w, h) = e.size;
        let old = e.hashes.as_deref().unwrap();
        let now = match rows {
            Some(rows) => {
                let mut now: Box<[u64]> = old.into();
                rows.iter().for_each(|&(y0, y1)| rehash(px, (w, h), &mut now, (0, y0, w, y1)));
                now
            }
            None => tile_hashes(px, (w, h)),
        };
        let tw = w.div_ceil(HASH_TILE) as usize;
        let changed = now.iter().zip(old).filter(|(a, b)| a != b).count();
        if changed * 2 > now.len() {
            e.hashes = None;
            e.cool = HASH_COOL;
            return None;
        }
        // runs of changed tiles along each tile row, joined with the same
        // run in the row above
        let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut open: Vec<usize> = Vec::new();
        for (ty, row) in now.chunks(tw).enumerate() {
            let was = &old[ty * tw..][..tw];
            let mut next = Vec::new();
            let mut tx = 0;
            while tx < tw {
                if row[tx] == was[tx] {
                    tx += 1;
                    continue;
                }
                let t0 = tx;
                while tx < tw && row[tx] != was[tx] {
                    tx += 1;
                }
                let (x0, x1) = (t0 as u32 * HASH_TILE, (tx as u32 * HASH_TILE).min(w));
                let y1 = ((ty as u32 + 1) * HASH_TILE).min(h);
                match open.iter().find(|&&i| rects[i].0 == x0 && rects[i].2 == x1) {
                    Some(&i) => {
                        rects[i].3 = y1;
                        next.push(i);
                    }
                    None => {
                        next.push(rects.len());
                        rects.push((x0, ty as u32 * HASH_TILE, x1, y1));
                    }
                }
            }
            open = next;
        }
        if crate::log::env_flag!("GCCS_PATCH_VERIFY") {
            eprintln!("[tiles] frame {} {w}x{h}: {changed} of {} tiles sent", self.frame, now.len());
        }
        e.hashes = Some(now);
        Some(
            rects
                .into_iter()
                .map(|(x0, y0, x1, y1)| {
                    let mut v = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
                    for y in y0..y1 {
                        let at = (y * w) as usize;
                        v.extend_from_slice(&px[at + x0 as usize..at + x1 as usize]);
                    }
                    (x0, y0, x1 - x0, y1 - y0, v)
                })
                .collect(),
        )
    }

    /// GCCS_PATCH_VERIFY: patch the copy kept here as the GPU will and
    /// compare it with the bitmap.
    fn verify_patch(&mut self, id: TexId, b: &BmpData, parts: &[(u32, u32, u32, u32, Vec<u32>)], (w, h): (u32, u32)) {
        let Some(sh) = self.shadow.get_mut(&id) else { return };
        for (x, y, pw, ph, v) in parts {
            for r in 0..*ph as usize {
                let at = (*y as usize + r) * w as usize + *x as usize;
                sh[at..at + *pw as usize].copy_from_slice(&v[r * *pw as usize..][..*pw as usize]);
            }
        }
        let now = match b.hi.as_deref() {
            Some(hi) if (hi.w, hi.h) == (w, h) => &hi.px[..],
            _ => b.px_ref(),
        };
        let bad = sh.iter().zip(now).filter(|(a, b)| a != b).count() as u64;
        self.checked.0 += 1;
        self.checked.1 += bad;
        if bad > 0 || self.checked.0 % 500 == 0 || crate::log::env_flag!("GCCS_TRACE_UPLOADS") {
            eprintln!("[patch] frame {} {w}x{h}: {bad} pixels wrong ({} patches checked, {} wrong in all)", self.frame, self.checked.0, self.checked.1);
            sh.copy_from_slice(now);
        }
    }

    /// A bitmap built from a sprite log, each sprite matched with where it
    /// was in the bitmap's previous drawing. Here the sprites' turned parts
    /// and textures are looked up; the rest (matching, the places shown) is
    /// done by sprite_ops, on the sprite thread for a big log when drawings
    /// go between game frames (the renderer waits for it if it must).
    fn sprites(&mut self, b: &mut BmpData, smooth: bool) -> Sprites {
        let key = b as *const BmpData as usize;
        let k = b.hi.as_deref().filter(|_| !crate::render::shrink::plain(self.scale)).map_or((1.0, 1.0), |hi| (hi.sx, hi.sy));
        let (w, hh) = (b.w, b.h);
        let log = b.log.as_deref().unwrap();
        let (epoch, fill) = (log.epoch, log.fill);
        // (the log does not change while the scene is built)
        let ops: &[LogOp] = unsafe { &*(log.ops.as_slice() as *const [LogOp]) };
        let mut tc = std::mem::take(&mut self.turned);
        tc.refresh();
        // most sprites share their sheet with the one before
        let mut sheets = Sheets::default();
        // Each different copy (source, rectangle, alpha) is looked up once:
        // its sheet, its turned part, then its textures. What is looked up
        // gives the same answer every time within one scene, and the
        // textures are asked for in the order the copies first appear, as
        // before. The rest, per sprite, is done by the job (SpriteJob::expand).
        let mut uniq: Vec<Uniq> = Vec::new();
        let mut fills: Vec<(i32, i32, i32, i32, u32)> = Vec::new();
        let mut seq: Vec<SeqOp> = Vec::with_capacity(ops.len());
        const MEMO: usize = 4096;
        let mut memo: Vec<(u64, i32, i32, i32, i32, u32)> = vec![(0, 0, 0, 0, 0, u32::MAX); MEMO];
        for op in ops {
            match *op {
                LogOp::Copy { src, sx, sy, w, h, dx, dy, blend, alpha, .. } => {
                    let slot = if alpha.is_none() {
                        let hsh = (src.0 ^ (sx as u64).wrapping_mul(0x9E37_79B9) ^ (sy as u64).wrapping_mul(0x85EB_CA6B) ^ ((w as u64) << 20) ^ ((h as u64) << 40)).wrapping_mul(0x2545_F491_4F6C_DD1D);
                        Some((hsh >> 52) as usize % MEMO)
                    } else {
                        None
                    };
                    let hit = slot.and_then(|i| {
                        let m = memo[i];
                        (m.5 != u32::MAX && m.0 == src.0 && (m.1, m.2, m.3, m.4) == (sx, sy, w, h)).then_some(m.5)
                    });
                    let u = match hit {
                        Some(u) => u,
                        None => {
                            let sp = sheets.get(src);
                            let part = tc.part(&mut sheets, src, sx, sy, w, h, alpha);
                            let alpha_sheet = alpha.map(|(a, ax, ay)| (sheets.get(a), ax, ay));
                            uniq.push(Uniq { sp, part, alpha_sheet, sx, sy, w, h, tex: None, alpha_tex: None, ok: false });
                            let u = uniq.len() as u32 - 1;
                            if let Some(i) = slot {
                                memo[i] = (src.0, sx, sy, w, h, u);
                            }
                            u
                        }
                    };
                    seq.push(SeqOp { u, dx, dy, blend });
                }
                LogOp::Fill { x0, y0, x1, y1, c } => {
                    fills.push((x0, y0, x1, y1, c));
                    seq.push(SeqOp { u: FILL_BIT | (fills.len() as u32 - 1), dx: 0, dy: 0, blend: false });
                }
            }
        }
        // the sheets looked up last: most sprites share theirs with the one
        // before, or its shadow's
        let mut last: [(*mut BmpData, Option<SrcTex>); 4] = [(std::ptr::null_mut(), None); 4];
        let mut tex_of = |me: &mut Self, p: *mut BmpData| {
            if let Some((_, t)) = last.iter().find(|l| l.0 == p) {
                return *t;
            }
            let t = me.bitmap_tex(unsafe { &mut *p });
            last.rotate_right(1);
            last[0] = (p, t);
            t
        };
        for q in uniq.iter_mut() {
            let Some(sp) = q.sp else { continue };
            let Some(st) = tex_of(self, sp) else { continue };
            q.tex = Some(st);
            match q.alpha_sheet {
                Some((a, ax, ay)) => match a.and_then(|a| tex_of(self, a)) {
                    Some(at) => {
                        q.alpha_tex = Some((at, ax, ay));
                        q.ok = true;
                    }
                    None => {}
                },
                None => q.ok = true,
            }
        }
        let n = seq.iter().filter(|o| o.u & FILL_BIT != 0 || uniq[o.u as usize].ok).count();
        let job = SpriteJob { seq, uniq, fills, prev: self.logs.remove(&key), epoch, interp: self.interp, frames: tc.frames.clone(), frame: self.frame, size: (w, hh) };
        self.turned = tc;
        let done = Arc::new(std::sync::OnceLock::new());
        let placed = Arc::new(std::sync::OnceLock::new());
        let away = self.interp && n >= SPRITES_AWAY && !crate::log::env_flag!("GCCS_SYNC_SPRITES");
        if away {
            let (d, p) = (done.clone(), placed.clone());
            sprite_thread(Box::new(move || {
                let (ops, pos) = job.run();
                let _ = d.set(ops);
                let _ = p.set(pos);
            }));
        } else {
            let (ops, pos) = job.run();
            let _ = done.set(ops);
            let _ = placed.set(pos);
        }
        self.logs.insert(key, LogEntry { epoch, ops: placed, used: self.frame });
        Sprites { epoch, w, h: hh, k, fill, smooth, ops: SpriteOps { n, away, v: done } }
    }

    /// Make the new leaves: their outlines are recorded on the render
    /// threads (curves flattened, strokes outlined), then the GPU fills them.
    fn run_jobs(&mut self) {
        if self.jobs.is_empty() {
            return;
        }
        let jobs = std::mem::take(&mut self.jobs);
        let t0 = crate::window::hitch_clock();
        let mut outs: Vec<Vec<crate::render::VPath>> = (0..jobs.len()).map(|_| Vec::new()).collect();
        let sink = JobsOut(outs.as_mut_ptr());
        let scale = self.scale;
        let jr = &jobs;
        let sk = &sink;
        crate::render::pool::par_for(jobs.len(), 1, &|range| {
            for i in range {
                let j = &jr[i];
                let paths = crate::render::record_own(j.o, &j.m, scale, j.mask, j.r);
                // each index is written by one thread
                unsafe { *sk.0.add(i) = paths };
            }
        });
        let n_lines: usize = outs.iter().flatten().map(|p| p.lines.len()).sum();
        crate::window::hitch(&format!("recording {} leaves, {} edges:", jobs.len(), n_lines), 0, (crate::window::hitch_clock() - t0) * 1000.0);
        for (j, paths) in jobs.into_iter().zip(outs) {
            let paths: Vec<super::GPath> = paths.into_iter().filter_map(|p| self.gpath(p)).collect();
            self.tex.push(TexOp::Vector { id: j.tex, origin: (j.r.x0, j.r.y0), w: j.r.w() as u32, h: j.r.h() as u32, paths });
        }
    }

    /// A recorded path with its bitmap paint turned into a texture.
    fn gpath(&mut self, p: crate::render::VPath) -> Option<super::GPath> {
        use crate::render::VPaint;
        use super::GPaint;
        let paint = match p.paint {
            VPaint::Solid(c) => GPaint::Solid(c),
            VPaint::Gradient { lut, inv, radial, focal, spread } => GPaint::Gradient { lut, inv, radial, focal, spread },
            VPaint::Bitmap { src, m, repeat, smooth } => {
                let t = match src {
                    shape::BmpRef::Data(v) => {
                        let b = unsafe { &mut *bmp_ptr(v)? };
                        if b.disposed || b.w == 0 || b.h == 0 {
                            return None;
                        }
                        self.bitmap_tex(b)?
                    }
                    shape::BmpRef::Symbol(id) => self.symbol_tex(id)?,
                };
                let inv = m.mul(&Mat { a: 1.0 / t.k.0, d: 1.0 / t.k.1, ..Mat::IDENTITY }).invert();
                let k = crate::render::lanczos::MIN_SCALE;
                let lanczos = !smooth && self.lanczos && (inv.a * inv.d - inv.b * inv.c).abs() * k * k < 1.0;
                use crate::render::shrink;
                let shrink = shrink::wanted(t.k, self.scale) && shrink::shrinks(&inv);
                GPaint::Bitmap { tex: t.tex, tw: t.tw, th: t.th, inv, repeat, smooth, lanczos, shrink }
            }
        };
        Some(super::GPath { lines: p.lines, rule: p.rule, paint, clip: p.clip })
    }

    /// The texture of a bitmap from the SWF (fills of shapes).
    fn symbol_tex(&mut self, id: u16) -> Option<SrcTex> {
        let (w, h, px) = crate::flash::bitmapdata::symbol_bits(id)?;
        let (w, h) = (*w, *h);
        if w == 0 || h == 0 || w > self.max_tex as u32 || h > self.max_tex as u32 || px.len() < (w * h) as usize {
            return None;
        }
        let tid = SYMBOL_BIT | id as u64;
        if !self.bitmaps.contains_key(&tid) {
            self.tex.push(TexOp::Upload { id: tid, w, h, px: px.clone() });
        }
        self.bitmaps.insert(tid, BmpEntry::new(0, (w, h), self.frame));
        Some(SrcTex { tex: tid, tw: w, th: h, k: (1.0, 1.0) })
    }

    /// Free textures not used lately (and the oldest leaves past the budget).
    fn evict(&mut self) {
        let old = self.frame.saturating_sub(KEEP_SCENES);
        let old_leaf = self.frame.saturating_sub(KEEP_LEAVES);
        let mut gone = Vec::new();
        self.leaves.retain(|_, e| {
            let keep = e.used > old_leaf;
            if !keep {
                gone.push(e.tex);
            }
            keep
        });
        if self.leaf_bytes > LEAF_BUDGET {
            let mut by_age: Vec<(u64, (u64, u64))> = self.leaves.iter().filter(|(_, e)| e.used < self.frame).map(|(k, e)| (e.used, *k)).collect();
            by_age.sort_unstable();
            let mut bytes: usize = self.leaves.values().map(|e| e.bytes).sum();
            for (_, k) in by_age {
                if bytes <= LEAF_BUDGET * 3 / 4 {
                    break;
                }
                if let Some(e) = self.leaves.remove(&k) {
                    bytes -= e.bytes;
                    gone.push(e.tex);
                }
            }
        }
        self.leaf_bytes = self.leaves.values().map(|e| e.bytes).sum();
        self.bitmaps.retain(|id, e| {
            let keep = e.used > old;
            if !keep {
                gone.push(*id);
            }
            keep
        });
        let f = self.frame;
        self.logs.retain(|_, e| e.used + 2 >= f);
        self.tex.extend(gone.into_iter().map(TexOp::Free));
    }
}

/// The pixels the GPU is sent for `b`: its copy's when the texture is the
/// copy (scale `k`), else the logical ones.
fn sent_px(b: &BmpData, k: (f64, f64)) -> &[u32] {
    match b.hi.as_deref() {
        Some(hi) if k != (1.0, 1.0) => &hi.px[..],
        _ => b.px_ref(),
    }
}

/// The fingerprints of the strips of `sent_px`, if known.
fn sent_strips(b: &BmpData, k: (f64, f64)) -> Option<&[u64]> {
    match b.hi.as_deref() {
        Some(hi) if k != (1.0, 1.0) => hi.px.strips(),
        _ => b.strips(),
    }
}

/// The rows (y0, y1) of a bitmap `h` high whose strips' fingerprints differ.
fn differing_rows(a: &[u64], b: &[u64], h: u32) -> Vec<(u32, u32)> {
    const S: u32 = crate::render::work::STRIP as u32;
    let mut v: Vec<(u32, u32)> = Vec::new();
    for i in (0..a.len()).filter(|&i| a[i] != b[i]) {
        let (y0, y1) = (i as u32 * S, ((i as u32 + 1) * S).min(h));
        match v.last_mut() {
            Some(l) if l.1 == y0 => l.1 = y1,
            _ => v.push((y0, y1)),
        }
    }
    v
}

/// GCCS_NO_TILE_HASHES: bitmaps redrawn whole are always sent whole.
fn no_tile_hashes() -> bool {
    crate::log::env_flag!("GCCS_NO_TILE_HASHES")
}

/// A hash of the texels (x0..x1, y0..y1) of `px` (rows of `w`). Each step
/// is a bijection of the lane, so a tile differing in one 8-byte word
/// always hashes differently.
fn tile_hash(px: &[u32], w: u32, (x0, y0, x1, y1): (u32, u32, u32, u32)) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut l = [0x243F_6A88_85A3_08D3u64, 0x1319_8A2E_0370_7344, 0xA409_3822_299F_31D0, 0x082E_FA98_EC4E_6C89];
    let mix = |l: u64, v: u64| (l ^ v).wrapping_mul(K).rotate_left(31);
    for y in y0..y1 {
        let row = &px[(y * w + x0) as usize..(y * w + x1) as usize];
        let mut c = row.chunks_exact(8);
        for p in &mut c {
            let v = |i: usize| p[i] as u64 | (p[i + 1] as u64) << 32;
            l[0] = mix(l[0], v(0));
            l[1] = mix(l[1], v(2));
            l[2] = mix(l[2], v(4));
            l[3] = mix(l[3], v(6));
        }
        for &p in c.remainder() {
            l[0] = mix(l[0], p as u64);
        }
    }
    mix(mix(mix(l[0], l[1]), l[2]), l[3])
}

/// The hashes of all HASH_TILE tiles of `px` (`size`), row by row.
fn tile_hashes(px: &[u32], (w, h): (u32, u32)) -> Box<[u64]> {
    let (tw, th) = (w.div_ceil(HASH_TILE) as usize, h.div_ceil(HASH_TILE) as usize);
    let mut out = vec![0u64; tw * th];
    crate::render::pool::par_chunks(&mut out, tw, &|at, row| {
        let y0 = (at / tw) as u32 * HASH_TILE;
        for (i, o) in row.iter_mut().enumerate() {
            let x0 = i as u32 * HASH_TILE;
            *o = tile_hash(px, w, (x0, y0, (x0 + HASH_TILE).min(w), (y0 + HASH_TILE).min(h)));
        }
    });
    out.into_boxed_slice()
}

/// Hash again the tiles of `hs` that texels (x0, y0, x1, y1) touch.
fn rehash(px: &[u32], (w, h): (u32, u32), hs: &mut [u64], (x0, y0, x1, y1): (u32, u32, u32, u32)) {
    let tw = w.div_ceil(HASH_TILE);
    for ty in y0 / HASH_TILE..y1.div_ceil(HASH_TILE) {
        for tx in x0 / HASH_TILE..x1.div_ceil(HASH_TILE) {
            let (a, b) = (tx * HASH_TILE, ty * HASH_TILE);
            hs[(ty * tw + tx) as usize] = tile_hash(px, w, (a, b, (a + HASH_TILE).min(w), (b + HASH_TILE).min(h)));
        }
    }
}

/// The texels (of the copy, if it is what is sent: `size`) covering the
/// changed logical rectangles of `b`; None when sending all of it is as good.
fn changed_parts(b: &BmpData, changes: &[[i32; 4]], size: (u32, u32)) -> Option<Vec<(u32, u32, u32, u32, Vec<u32>)>> {
    let hi = b.hi.as_deref().filter(|hi| (hi.w, hi.h) == size);
    let px = match hi {
        Some(hi) => &hi.px[..],
        None => b.px_ref(),
    };
    if px.len() < size.0 as usize * size.1 as usize {
        return None;
    }
    let rects: Vec<(i32, i32, i32, i32)> = changes
        .iter()
        .map(|r| match hi {
            Some(hi) => {
                // a texel more all round: copies made through other scales
                // may reach the next one
                let (x0, y0, x1, y1) = hi.rect(r[0], r[1], r[2], r[3]);
                ((x0 - 1).max(0), (y0 - 1).max(0), (x1 + 1).min(size.0 as i32), (y1 + 1).min(size.1 as i32))
            }
            None => (r[0].max(0), r[1].max(0), r[2].min(size.0 as i32), r[3].min(size.1 as i32)),
        })
        .filter(|r| r.0 < r.2 && r.1 < r.3)
        .collect();
    let area: i64 = rects.iter().map(|r| (r.2 - r.0) as i64 * (r.3 - r.1) as i64).sum();
    if area * 2 > size.0 as i64 * size.1 as i64 {
        return None;
    }
    Some(
        rects
            .into_iter()
            .map(|(x0, y0, x1, y1)| {
                let mut v = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
                for y in y0..y1 {
                    let at = y as usize * size.0 as usize;
                    v.extend_from_slice(&px[at + x0 as usize..at + x1 as usize]);
                }
                (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32, v)
            })
            .collect(),
    )
}

/// The object's place on the stage moved between the last two game frames
/// without turning or scaling.
fn translated(o: &Obj) -> bool {
    let (mut now, mut before) = (Mat::IDENTITY, Mat::IDENTITY);
    let mut p: *const Obj = o;
    while !p.is_null() {
        let d = disp(unsafe { &*p });
        let prev = if interp::prev_valid(d) { d.prev_matrix } else { d.matrix };
        now = d.matrix.mul(&now);
        before = prev.mul(&before);
        p = d.parent;
    }
    now.a == before.a && now.b == before.b && now.c == before.c && now.d == before.d && (now.tx != before.tx || now.ty != before.ty)
}

fn hash_child(h: &mut H, n: &Node) {
    h.u(n.hash);
    h.mat(&n.tf.m);
    h.cx(&n.tf.cx);
    if let Some(m) = n.tf.pm {
        h.mat(&m);
    }
    if let Some(c) = n.tf.pcx {
        h.cx(&c);
    }
    for r in [n.tf.scroll, n.tf.pscroll].into_iter().flatten() {
        for v in [r.0, r.1, r.2, r.3] {
            h.f(v);
        }
    }
}

/// An object's stage transform as now and as a game frame earlier.
fn concat_both(o: *mut Obj, interp_on: bool) -> (Mat, Mat) {
    let (mut cur, mut prev) = (Mat::IDENTITY, Mat::IDENTITY);
    let mut p: *const Obj = o;
    let mut n = 0;
    while !p.is_null() && n < 256 {
        let d = disp(unsafe { &*p });
        cur = d.matrix.mul(&cur);
        let pm = if interp_on && interp::prev_valid(d) { d.prev_matrix } else { d.matrix };
        prev = pm.mul(&prev);
        p = d.parent;
        n += 1;
    }
    (cur, prev)
}

/// The bitmaps behind the sheets used last (the GPU renderer's build does
/// not change them).
#[derive(Default)]
struct Sheets {
    last: [Option<(Val, *mut BmpData)>; 4],
    next: usize,
}

impl Sheets {
    /// As bmp_ptr().
    fn get(&mut self, v: Val) -> Option<*mut BmpData> {
        if let Some(s) = self.last.iter().flatten().find(|s| s.0 == v) {
            return Some(s.1);
        }
        let p = bmp_ptr(v)?;
        self.last[self.next] = Some((v, p));
        self.next = (self.next + 1) % self.last.len();
        Some(p)
    }
}

/// The turned part (see bitmapdata::Turn) a sprite copies.
#[derive(Clone, Copy)]
struct Part {
    turn: Turn,
    /// its frames (TurnCache::frames)
    frames: u32,
    /// the corner of the rectangle looked up
    x: i32,
    y: i32,
}

/// The pre-turned frames of one object in one bitmap.
struct Frames {
    /// in the bitmap's order
    turns: Vec<Turn>,
    /// (angle in 0..2pi, place in `turns`) by angle; of frames turned
    /// alike, the first
    by_angle: Vec<(f64, u32)>,
}

impl Frames {
    fn new(turns: Vec<Turn>) -> Frames {
        let mut by_angle: Vec<(f64, u32)> = Vec::new();
        for (i, t) in turns.iter().enumerate() {
            if !turns[..i].iter().any(|u| u.angle.to_bits() == t.angle.to_bits()) {
                by_angle.push((t.angle.rem_euclid(std::f64::consts::TAU), i as u32));
            }
        }
        by_angle.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        Frames { turns, by_angle }
    }

    /// The frame turned closest to `angle` (of equally close ones, the
    /// first).
    fn nearest(&self, angle: f64) -> Option<&Turn> {
        let n = self.by_angle.len();
        let off = |i: u32| turn_diff(self.turns[i as usize].angle, angle).abs();
        let mut best: Option<(f64, u32)> = None;
        let mut try_one = |i: u32| {
            let d = off(i);
            if best.is_none_or(|b| d.total_cmp(&b.0).then(i.cmp(&b.1)).is_lt()) {
                best = Some((d, i));
            }
        };
        if n <= 4 {
            self.by_angle.iter().for_each(|a| try_one(a.1));
        } else {
            // the two on either side (around the circle)
            let q = angle.rem_euclid(std::f64::consts::TAU);
            let at = self.by_angle.partition_point(|a| a.0 < q);
            for k in 0..4 {
                try_one(self.by_angle[(at + n + k - 2) % n].1);
            }
        }
        best.map(|b| &self.turns[b.1 as usize])
    }
}

/// Lookups of turned parts, kept until a bitmap's parts change (thousands
/// of sprites look in the same few sheets).
#[derive(Default)]
struct TurnCache {
    gen: u64,
    /// (bitmap, x, y, w, h) -> the turned part holding that rectangle, and
    /// its frames
    at: FxHashMap<(usize, i32, i32, i32, i32), Option<(Turn, u32)>>,
    /// (bitmap, object turned) -> place in `frames`
    groups: FxHashMap<(usize, usize), u32>,
    frames: Vec<Arc<Frames>>,
}

impl TurnCache {
    fn refresh(&mut self) {
        let gen = turns_gen();
        if self.gen != gen || self.at.len() > 1 << 16 {
            self.at.clear();
            self.groups.clear();
            self.frames.clear();
            self.gen = gen;
        }
    }

    /// The turned part a sprite copies: in the alpha bitmap when there is
    /// one (the shape comes from it), else in the source.
    #[allow(clippy::too_many_arguments)]
    fn part(&mut self, sheets: &mut Sheets, src: Val, sx: i32, sy: i32, w: i32, h: i32, alpha: Option<(Val, i32, i32)>) -> Option<Part> {
        let (b, x, y) = match alpha {
            Some((a, ax, ay)) => (a, ax, ay),
            None => (src, sx, sy),
        };
        let b = sheets.get(b)?;
        let (groups, frames) = (&mut self.groups, &mut self.frames);
        let found = *self.at.entry((b as usize, x, y, w, h)).or_insert_with(|| {
            let b = unsafe { &*b };
            let t = *b.turn_at(x, y, w, h)?;
            let g = *groups.entry((b as *const BmpData as usize, t.key)).or_insert_with(|| {
                frames.push(Arc::new(Frames::new(b.turns.iter().filter(|f| f.key == t.key).copied().collect())));
                frames.len() as u32 - 1
            });
            Some((t, g))
        });
        found.map(|(turn, frames)| Part { turn, frames, x, y })
    }

}

/// For a sprite `w` x `h` that copies a whole pre-turned frame: the frame
/// of the same sheet and object turned closest to `angle` (and the corner
/// looked up).
fn turned_frame(frames: &[Arc<Frames>], p: &Part, w: i32, h: i32, angle: f64) -> Option<(Turn, i32, i32)> {
    if p.turn.rect != (p.x, p.y, p.x + w, p.y + h) {
        return None;
    }
    frames[p.frames as usize].nearest(angle).map(|t| (*t, p.x, p.y))
}

/// Where each sprite of a new drawing was in the previous one: the nearest
/// unclaimed sprite from the same source with the same size (or, failing
/// that, of the same size), within reach; else where it is now.
fn match_sprites(cur: &[LogPos], prev: &[LogPos]) -> Vec<Option<usize>> {
    let mut out: Vec<Option<usize>> = vec![None; cur.len()];
    // a pre-turned frame is known by the object turned (its frames differ
    // in size; another sheet of the same object is another of its looks)
    let kind = |p: &LogPos| if p.key != 0 { (p.src, p.key as i64, i64::MIN) } else { (p.src, p.w as i64, p.h as i64) };
    let loose = |p: &LogPos| if p.key != 0 { (0, p.key as i64, i64::MIN) } else { (0, p.w as i64, p.h as i64) };
    let mut taken = vec![false; prev.len()];
    let mut grid = SpriteGrid::new(prev, |i| prev[i].src != 0, &kind);
    let mut unmatched = Vec::new();
    for (ci, q) in cur.iter().enumerate() {
        if q.src == 0 {
            continue;
        }
        match grid.take(kind(q), q.dst) {
            Some(i) => {
                taken[i] = true;
                out[ci] = Some(i);
            }
            None => unmatched.push(ci),
        }
    }
    if unmatched.is_empty() {
        return out;
    }
    let mut grid = SpriteGrid::new(prev, |i| prev[i].src != 0 && !taken[i], &loose);
    for ci in unmatched {
        let q = &cur[ci];
        if let Some(i) = grid.take(loose(q), q.dst) {
            out[ci] = Some(i);
        }
    }
    out
}

/// Smallest grid cell side for sprite matching, as a power of two (pixels;
/// larger for sprites spread far apart, to keep the grid small).
const SPRITE_CELL: u32 = 3;

/// The unclaimed sprites of the previous drawing by kind and grid cell,
/// for finding the nearest within reach without looking at all of them (a
/// swarm of one kind of monster is thousands of sprites).
struct SpriteGrid<K> {
    /// kinds present -> their grid
    kinds: FxHashMap<K, u32>,
    grids: Vec<KindGrid>,
    /// for each grid's cells, where its sprites begin in `items` (and one
    /// more: where the last cell's end)
    start: Vec<u32>,
    /// by grid, then cell
    items: Vec<GridItem>,
    /// by grid, then as in the previous drawing: place in `items`, index
    /// in the previous drawing
    order: Vec<(u32, u32)>,
}

/// (a claimed one is moved far away)
#[derive(Clone, Copy)]
struct GridItem {
    x: i32,
    y: i32,
    /// the how-manieth of its kind
    nth: u32,
}

/// The grid of one kind.
struct KindGrid {
    /// the first cell's corner, the cell side (as a power of two), the
    /// grid's size in cells
    x0: i32,
    y0: i32,
    cell: u32,
    gw: i32,
    gh: i32,
    /// its part of `start` and of `order`
    start: u32,
    first: u32,
    count: u32,
    /// the likely next one: sprites are mostly drawn in the same order again
    next: u32,
}

impl<K: std::hash::Hash + Eq> SpriteGrid<K> {
    fn new(prev: &[LogPos], keep: impl Fn(usize) -> bool, kind: &impl Fn(&LogPos) -> K) -> SpriteGrid<K> {
        let mut kinds = FxHashMap::default();
        let mut grids: Vec<KindGrid> = Vec::new();
        // each kind's corners (the far one in gw, gh for now) and count
        let mut of: Vec<(u32, u32)> = Vec::with_capacity(prev.len());
        for i in (0..prev.len()).filter(|&i| keep(i)) {
            let next = kinds.len() as u32;
            let k = *kinds.entry(kind(&prev[i])).or_insert(next);
            let (x, y) = prev[i].dst;
            if k as usize == grids.len() {
                grids.push(KindGrid { x0: x, y0: y, cell: SPRITE_CELL, gw: x, gh: y, start: 0, first: 0, count: 0, next: 0 });
            }
            let g = &mut grids[k as usize];
            (g.x0, g.y0, g.gw, g.gh) = (g.x0.min(x), g.y0.min(y), g.gw.max(x), g.gh.max(y));
            g.count += 1;
            of.push((k, i as u32));
        }
        let (mut cells, mut first) = (0u32, 0u32);
        for g in &mut grids {
            let (w, h) = ((g.gw as i64 - g.x0 as i64), (g.gh as i64 - g.y0 as i64));
            while ((w >> g.cell) + 1) * ((h >> g.cell) + 1) > 4 * g.count as i64 + 64 {
                g.cell += 1;
            }
            (g.gw, g.gh) = ((w >> g.cell) as i32 + 1, (h >> g.cell) as i32 + 1);
            (g.start, g.first) = (cells, first);
            cells += (g.gw * g.gh) as u32 + 1;
            first += g.count;
        }
        // count each cell's, then fill them: start[c] ends up where cell c
        // begins
        let mut start = vec![0u32; cells as usize];
        let cell_of = |g: &KindGrid, i: u32| g.start as usize + g.cell_at(prev[i as usize].dst);
        for &(k, i) in &of {
            start[cell_of(&grids[k as usize], i)] += 1;
        }
        let mut sum = 0;
        for c in start.iter_mut() {
            sum += *c;
            *c = sum;
        }
        let mut items = vec![GridItem { x: 0, y: 0, nth: 0 }; of.len()];
        let mut order = vec![(0, 0); of.len()];
        for &(k, i) in of.iter().rev() {
            let g = &mut grids[k as usize];
            let c = cell_of(g, i);
            start[c] -= 1;
            // (from the last: `next` counts back down to 0)
            let nth = g.count - 1 - g.next;
            g.next += 1;
            let (x, y) = prev[i as usize].dst;
            items[start[c] as usize] = GridItem { x, y, nth };
            order[(g.first + nth) as usize] = (start[c], i);
        }
        for g in &mut grids {
            g.next = 0;
        }
        SpriteGrid { kinds, grids, start, items, order }
    }

    /// Claim the nearest unclaimed sprite of kind `k` within reach of `q`
    /// (of equally near ones, the first).
    fn take(&mut self, k: K, q: (i32, i32)) -> Option<usize> {
        let k = *self.kinds.get(&k)?;
        let g = &mut self.grids[k as usize];
        let order = &self.order[g.first as usize..][..g.count as usize];
        // distance squared, then how-manieth, in one number: the smallest
        // is the one to take (NONE: a claimed one's, or farther than any)
        const NONE: u64 = u64::MAX;
        let rank = |i: &GridItem| {
            let (dx, dy) = ((i.x as i64 - q.0 as i64).abs().min(1 << 20), (i.y as i64 - q.1 as i64).abs().min(1 << 20));
            // (no branches: in a crowd they go either way)
            let d = (dx * dx + dy * dy) as u64;
            (d.min(1 << 31) << 32) | i.nth as u64
        };
        // the rank past all within `r`
        let past = |r: i32| (r as u64 * r as u64 + 1) << 32;
        let mut best = NONE;
        // a good guess leaves little to search
        let guess = (g.next as usize).saturating_sub(1).min(order.len())..(g.next as usize + 2).min(order.len());
        for o in &order[guess] {
            best = best.min(rank(&self.items[o.0 as usize]));
        }
        // all within `r` pixels; farther when there is none
        let reach = |best: u64, r: i32| if best < past(r) { ((best >> 32) as f64).sqrt().ceil() as i32 } else { r };
        let mut r = reach(best, 8);
        loop {
            let x1 = ((q.0 as i64 + r as i64 - g.x0 as i64) >> g.cell).min(g.gw as i64 - 1);
            let y1 = ((q.1 as i64 + r as i64 - g.y0 as i64) >> g.cell).min(g.gh as i64 - 1);
            let x0 = ((q.0 as i64 - r as i64 - g.x0 as i64) >> g.cell).max(0);
            let y0 = ((q.1 as i64 - r as i64 - g.y0 as i64) >> g.cell).max(0);
            if x0 <= x1 {
                for y in y0..=y1 {
                    // a row of cells is one run of sprites
                    let row = g.start as usize + y as usize * g.gw as usize;
                    let run = self.start[row + x0 as usize] as usize..self.start[row + x1 as usize + 1] as usize;
                    for i in &self.items[run] {
                        best = best.min(rank(i));
                    }
                }
            }
            if best < past(r) || r >= SPRITE_REACH {
                break;
            }
            r = reach(best, if r < 16 { 16 } else { SPRITE_REACH });
        }
        if best >= past(SPRITE_REACH) {
            return None;
        }
        let nth = best as u32;
        let (at, i) = order[nth as usize];
        // out of everyone's reach from now on
        self.items[at as usize].x = i32::MAX;
        // (in a crowd the nearest may be a neighbour's: keep in step)
        g.next = if nth.abs_diff(g.next) <= 2 { nth + 1 } else { g.next + 1 };
        Some(i as usize)
    }
}

impl KindGrid {
    fn cell_at(&self, p: (i32, i32)) -> usize {
        let (x, y) = ((p.0 as i64 - self.x0 as i64) >> self.cell, (p.1 as i64 - self.y0 as i64) >> self.cell);
        y as usize * self.gw as usize + x as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(src: usize, x: i32, y: i32) -> LogPos {
        LogPos::at(src, 10, 10, (x, y))
    }

    #[test]
    fn sprites_match_their_nearest_earlier_place() {
        let prev = [at(1, 0, 0), at(1, 100, 0), at(2, 50, 50)];
        let cur = [at(1, 103, 1), at(1, 2, 0), at(2, 52, 49), at(1, 300, 300)];
        assert_eq!(match_sprites(&cur, &prev), vec![Some(1), Some(0), Some(2), None]);
    }

    /// The plain search the grid replaced.
    fn match_brute(cur: &[LogPos], prev: &[LogPos]) -> Vec<Option<usize>> {
        let mut out = vec![None; cur.len()];
        let mut taken = vec![false; prev.len()];
        let kind = |p: &LogPos| (p.src, p.w as i64, p.h as i64);
        let loose = |p: &LogPos| (0, p.w as i64, p.h as i64);
        let reach2 = (SPRITE_REACH * SPRITE_REACH) as i64;
        let nearest = |q: &LogPos, f: &dyn Fn(&LogPos) -> (usize, i64, i64), taken: &[bool]| {
            let mut best: Option<(i64, usize)> = None;
            for (i, p) in prev.iter().enumerate() {
                if taken[i] || p.src == 0 || f(p) != f(q) {
                    continue;
                }
                let (dx, dy) = ((p.dst.0 - q.dst.0) as i64, (p.dst.1 - q.dst.1) as i64);
                let d2 = dx * dx + dy * dy;
                if d2 <= reach2 && best.is_none_or(|(b, _)| d2 < b) {
                    best = Some((d2, i));
                }
            }
            best.map(|b| b.1)
        };
        let mut un = Vec::new();
        for (ci, q) in cur.iter().enumerate() {
            if q.src == 0 {
                continue;
            }
            match nearest(q, &kind, &taken) {
                Some(i) => {
                    taken[i] = true;
                    out[ci] = Some(i);
                }
                None => un.push(ci),
            }
        }
        for ci in un {
            if let Some(i) = nearest(&cur[ci], &loose, &taken) {
                taken[i] = true;
                out[ci] = Some(i);
            }
        }
        out
    }

    #[test]
    fn sprite_grid_matches_like_a_plain_search() {
        let mut seed = 12345u64;
        let mut rnd = |n: i32| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) % n as u64) as i32
        };
        for round in 0..40 {
            let spread = [30, 100, 400, 20000][round % 4];
            let mk = |rnd: &mut dyn FnMut(i32) -> i32| {
                let src = 1 + rnd(3) as usize;
                LogPos::at(src, 10 + rnd(2) * 5, 10, (rnd(spread) - spread / 2, rnd(spread) - spread / 2))
            };
            let prev: Vec<LogPos> = (0..300).map(|_| mk(&mut rnd)).collect();
            let cur: Vec<LogPos> = (0..300).map(|_| mk(&mut rnd)).collect();
            assert_eq!(match_sprites(&cur, &prev), match_brute(&cur, &prev), "round {round}");
        }
    }

    #[test]
    fn nearest_frame_is_the_one_a_plain_search_finds() {
        let pi = std::f64::consts::PI;
        let turn = |a: f64, k: i32| Turn { rect: (k, 0, k + 1, 1), key: 1, angle: a, pivot: (0.0, 0.0) };
        let step = |n: usize| (0..n).map(|i| turn((i as f64 * 2.0 * pi / n as f64).sin().atan2((i as f64 * 2.0 * pi / n as f64).cos()), i as i32)).collect::<Vec<_>>();
        let mut sets = vec![step(1), step(3), step(8), step(32), step(64)];
        // the same angles twice, and both ends of the circle
        sets.push(step(16).into_iter().chain(step(16)).collect());
        sets.push(vec![turn(pi, 0), turn(-pi, 1), turn(0.0, 2), turn(1.0, 3), turn(2.0, 4), turn(-1.0, 5), turn(0.0, 6)]);
        for turns in sets {
            let f = Frames::new(turns.clone());
            for k in -4000..4000 {
                for q in [k as f64 * 0.003, k as f64 * pi / 64.0] {
                    let plain = turns.iter().min_by(|f, g| turn_diff(f.angle, q).abs().total_cmp(&turn_diff(g.angle, q).abs()));
                    assert_eq!(f.nearest(q), plain, "{q} of {}", turns.len());
                }
            }
        }
    }

    #[test]
    fn turns_ease_toward_the_games_angle() {
        use std::f64::consts::{FRAC_PI_2, PI};
        let fr = |x: i32, ang: f64| LogPos::turned(1, 20, 20, (x, 0), 7, (10.0, 10.0), ang);
        // a quarter turn at a corner, the game snapping straight to it
        let mut p = fr(0, 0.0);
        p = fr(1, 0.0).after(&p);
        let mut shown = vec![p.shown];
        for x in 2..10 {
            p = fr(x, FRAC_PI_2).after(&p);
            shown.push(p.shown);
        }
        assert!(shown.windows(2).all(|w| w[1] >= w[0]), "{shown:?}");
        assert!(shown[1] < FRAC_PI_2 * 0.6, "{shown:?}");
        assert_eq!(*shown.last().unwrap(), FRAC_PI_2);
        // the short way round across +-pi
        let mut q = fr(0, PI - 0.1);
        q = fr(1, PI - 0.1).after(&q);
        q = fr(2, -PI + 0.1).after(&q);
        assert!(turn_diff(q.shown, PI).abs() < 0.1 + 1e-9, "{}", q.shown);
        // another object's frames snap
        let r = LogPos::turned(1, 20, 20, (3, 0), 8, (10.0, 10.0), 1.0).after(&q);
        assert_eq!(r.shown, 1.0);
    }

    #[test]
    fn rounded_steps_become_a_steady_glide() {
        // a sprite at x = 0.4 * frame, rounded by the game
        let mut p = at(1, 0, 0);
        let mut shown = Vec::new();
        for f in 1..20 {
            p = at(1, (f as f64 * 0.4).round() as i32, 0).after(&p);
            shown.push(p.est.0);
        }
        // past the first frames, every step is close to 0.4
        for w in shown[6..].windows(2) {
            assert!((w[1] - w[0] - 0.4).abs() < 0.25, "{shown:?}");
        }
    }
}
