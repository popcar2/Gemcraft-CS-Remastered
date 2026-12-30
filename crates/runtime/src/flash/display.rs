//! The display list: DisplayObject and its subclasses, the Stage, timelines
//! and the player state shared by the frame loop.
//!
//! Some algorithms (setting width/height under rotation, frame-phase order)
//! follow Ruffle, which matches Flash Player's observable behaviour.

use rustc_hash::FxHashMap;

use super::events::{self, flash_data, FlashData};
use super::geom::{self, CxForm, Mat, Rect};
use super::*;
use crate::gc::Marker;
use crate::props;
use crate::swfdata::{lib, Char, Placed, Timeline};

// ------------------------------------------------------------------ data

pub enum DKind {
    Container,
    Shape,
    Morph,
    StaticText,
    Bitmap { data: Val, smoothing: bool, snapping: u8 },
    Text(Box<super::text::TextData>),
    Stage,
}

/// MovieClip timeline state.
pub struct Clip {
    pub timeline: Option<&'static Timeline>,
    pub cur: u16,
    pub total: u16,
    pub playing: bool,
    /// frame scripts by 0-based frame
    pub scripts: Vec<Val>,
    pub script_pending: bool,
    pub enabled: bool,
}

pub struct Disp {
    pub parent: *mut Obj,
    pub children: Vec<*mut Obj>,
    pub kind: DKind,
    pub clip: Option<Box<Clip>>,
    /// character id this object was made from (0 = main timeline)
    pub symbol: Option<u16>,
    /// placed by a timeline: its depth and the frame it was created on
    pub from_timeline: bool,
    pub depth: i32,
    pub born: u16,
    pub clip_depth: u16,
    pub ratio: u16,
    pub name: Val,
    pub matrix: Mat,
    // cached decomposition, as Flash keeps it (scale -1 stays -1)
    pub sx: f64,
    pub sy: f64,
    pub rot: f64,
    pub skew_y: f64,
    pub cxform: CxForm,
    pub visible: bool,
    pub blend: u8,
    pub filters: Vec<Val>,
    pub scroll_rect: Option<(f64, f64, f64, f64)>,
    pub mask: *mut Obj,
    pub cache_as_bitmap: bool,
    pub opaque_bg: Val,
    pub mouse_enabled: bool,
    pub mouse_children: bool,
    pub double_click: bool,
    pub tab_enabled: Val,
    pub tab_children: bool,
    pub tab_index: i32,
    pub button_mode: bool,
    pub use_hand_cursor: bool,
    pub hit_area: *mut Obj,
    pub context_menu: Val,
    pub graphics: Val,
    pub sound_transform: Val,
    pub focus_rect: Val,
    /// script changed the transform: the timeline no longer moves it
    pub script_transform: bool,
    /// set as another object's mask: not drawn on its own
    pub is_mask: bool,
    /// transform before the last game frame (frame interpolation, see
    /// render::interp), remembered on game frame `prev_tick`
    pub prev_matrix: Mat,
    pub prev_cxform: CxForm,
    pub prev_scroll: Option<(f64, f64, f64, f64)>,
    pub prev_parent: *mut Obj,
    pub prev_tick: u32,
}

impl Disp {
    pub fn new(kind: DKind) -> Disp {
        Disp {
            parent: std::ptr::null_mut(),
            children: Vec::new(),
            kind,
            clip: None,
            symbol: None,
            from_timeline: false,
            depth: 0,
            born: 0,
            clip_depth: 0,
            ratio: 0,
            name: Val::NULL,
            matrix: Mat::IDENTITY,
            sx: 1.0,
            sy: 1.0,
            rot: 0.0,
            skew_y: 0.0,
            cxform: CxForm::IDENTITY,
            visible: true,
            blend: 0,
            filters: Vec::new(),
            scroll_rect: None,
            mask: std::ptr::null_mut(),
            cache_as_bitmap: false,
            opaque_bg: Val::NULL,
            mouse_enabled: true,
            mouse_children: true,
            double_click: false,
            tab_enabled: Val::UNDEF,
            tab_children: true,
            tab_index: -1,
            button_mode: false,
            use_hand_cursor: true,
            hit_area: std::ptr::null_mut(),
            context_menu: Val::NULL,
            graphics: Val::NULL,
            sound_transform: Val::NULL,
            focus_rect: Val::NULL,
            script_transform: false,
            is_mask: false,
            prev_matrix: Mat::IDENTITY,
            prev_cxform: CxForm::IDENTITY,
            prev_scroll: None,
            prev_parent: std::ptr::null_mut(),
            prev_tick: 0,
        }
    }

    pub fn trace(&self, m: &mut Marker) {
        m.obj(self.parent);
        for &c in &self.children {
            m.obj(c);
        }
        m.val(self.name);
        for f in &self.filters {
            m.val(*f);
        }
        m.obj(self.mask);
        m.obj(self.hit_area);
        m.val(self.opaque_bg);
        m.val(self.tab_enabled);
        m.val(self.context_menu);
        m.val(self.graphics);
        m.val(self.sound_transform);
        m.val(self.focus_rect);
        match &self.kind {
            DKind::Bitmap { data, .. } => m.val(*data),
            DKind::Text(t) => t.trace(m),
            _ => {}
        }
        if let Some(c) = &self.clip {
            for s in &c.scripts {
                m.val(*s);
            }
        }
    }

    pub fn set_matrix(&mut self, m: Mat) {
        self.matrix = m;
        self.sx = libm::hypot(m.a, m.b);
        self.sy = libm::hypot(m.c, m.d);
        self.rot = libm::atan2(m.b, m.a);
        self.skew_y = libm::atan2(-m.c, m.d);
    }

    fn rebuild_matrix(&mut self) {
        let (tx, ty) = (self.matrix.tx, self.matrix.ty);
        self.matrix = Mat {
            a: self.sx * libm::cos(self.rot),
            b: self.sx * libm::sin(self.rot),
            c: -self.sy * libm::sin(self.skew_y),
            d: self.sy * libm::cos(self.skew_y),
            tx,
            ty,
        };
    }

    pub fn is_container(&self) -> bool {
        matches!(self.kind, DKind::Container | DKind::Stage)
    }
}

/// Display state of an object known to be a display object.
pub fn disp(o: &Obj) -> &'static mut Disp {
    match flash_data(o).and_then(|f| f.disp.as_deref_mut()) {
        Some(d) => unsafe { &mut *(d as *mut Disp) },
        None => panic!("{} is not a display object", o.class().full_name),
    }
}

pub fn try_disp(v: Val) -> Option<&'static mut Disp> {
    let o = v.as_obj()?;
    flash_data(o)?.disp.as_deref_mut().map(|d| unsafe { &mut *(d as *mut Disp) })
}

pub fn dsp(this: Val) -> RF<&'static mut Disp> {
    try_disp(this).ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a DisplayObject."))
}

fn display_arg(v: Val, name: &str) -> RF<*mut Obj> {
    if v.is_nullish() {
        return Err(null_arg(name));
    }
    if try_disp(v).is_none() {
        return Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: cannot convert value to flash.display.DisplayObject."));
    }
    Ok(v.obj_ptr())
}

fn alloc_with(kind: DKind, clip: bool) -> ObjKind {
    let mut f = FlashData::new();
    let mut d = Disp::new(kind);
    if clip {
        d.clip = Some(Box::new(Clip {
            timeline: None,
            cur: 1,
            total: 1,
            playing: true,
            scripts: Vec::new(),
            script_pending: false,
            enabled: true,
        }));
    }
    f.disp = Some(Box::new(d));
    ObjKind::Native(Box::new(f))
}

// ------------------------------------------------------------------ player state

pub struct Player {
    pub stage: *mut Obj,
    pub root: *mut Obj,
    /// display objects listening for broadcast events (enterFrame...)
    pub broadcast: Vec<*mut Obj>,
    /// every MovieClip with a timeline (weak): orphans still play
    pub clips: Vec<*mut Obj>,
    pub type_counts: FxHashMap<*mut Str, u32>,
    pub mouse_x: f64,
    pub mouse_y: f64,
    pub stage_w: f64,
    pub stage_h: f64,
    pub frame_rate: f64,
    pub background: u32,
    pub scale_mode: Val,
    pub align: Val,
    pub quality: Val,
    pub display_state: Val,
    /// a window size the game asked for, until the window takes it
    pub window_size: (Option<f64>, Option<f64>),
    pub focus: *mut Obj,
    pub instance_count: u32,
    pub broadcast_types: [*mut Str; 6],
    pub t_added_to_stage: *mut Str,
    pub t_removed_from_stage: *mut Str,
    pub t_added: *mut Str,
    pub t_removed: *mut Str,
    pub linked: FxHashMap<u16, *mut ClassRt>,
    /// set when the game asks to quit
    pub exit_requested: Option<i32>,
    pub input: super::input::InputState,
}

static mut PLAYER: Option<Player> = None;

pub fn player() -> &'static mut Player {
    unsafe { (*std::ptr::addr_of_mut!(PLAYER)).as_mut().expect("player not started") }
}

pub fn has_player() -> bool {
    unsafe { (*std::ptr::addr_of!(PLAYER)).is_some() }
}

pub fn trace_roots(m: &mut Marker) {
    if !has_player() {
        return;
    }
    let p = player();
    m.obj(p.stage);
    m.obj(p.root);
    for &o in &p.broadcast {
        m.obj(o);
    }
    m.obj(p.focus);
    p.input.trace(m);
    for v in [p.scale_mode, p.align, p.quality, p.display_state] {
        m.val(v);
    }
}

fn prune_weak() {
    if !has_player() {
        return;
    }
    player().clips.retain(|&o| crate::gc::reached(o));
}

fn init_player() {
    let vm_ = vm();
    let t = |s: &str| vm().intern(s);
    let l = lib();
    let p = Player {
        stage: std::ptr::null_mut(),
        root: std::ptr::null_mut(),
        broadcast: Vec::new(),
        clips: Vec::new(),
        type_counts: FxHashMap::default(),
        mouse_x: 0.0,
        mouse_y: 0.0,
        stage_w: l.stage_w,
        stage_h: l.stage_h,
        frame_rate: l.frame_rate,
        background: l.background,
        scale_mode: vm_.str_val("showAll"),
        align: vm_.str_val(""),
        quality: vm_.str_val("HIGH"),
        display_state: vm_.str_val("normal"),
        window_size: (None, None),
        focus: std::ptr::null_mut(),
        instance_count: 0,
        broadcast_types: [
            t("enterFrame"),
            t("exitFrame"),
            t("frameConstructed"),
            t("render"),
            t("activate"),
            t("deactivate"),
        ],
        t_added_to_stage: t("addedToStage"),
        t_removed_from_stage: t("removedFromStage"),
        t_added: t("added"),
        t_removed: t("removed"),
        linked: FxHashMap::default(),
        exit_requested: None,
        input: Default::default(),
    };
    unsafe { *std::ptr::addr_of_mut!(PLAYER) = Some(p) };
    vm_.weak_hooks.push(prune_weak);
    let stage = new_obj(cls().stage);
    player().stage = stage;
}

pub fn listener_added(target: Val, ty: *mut Str) {
    if !has_player() {
        return;
    }
    let p = player();
    *p.type_counts.entry(ty).or_insert(0) += 1;
    if p.broadcast_types.contains(&ty) {
        let o = target.obj_ptr();
        if try_disp(target).is_some() && !p.broadcast.contains(&o) {
            p.broadcast.push(o);
        }
    }
}

pub fn listener_removed(target: Val, ty: *mut Str) {
    if !has_player() {
        return;
    }
    let p = player();
    if let Some(c) = p.type_counts.get_mut(&ty) {
        *c = c.saturating_sub(1);
    }
    if p.broadcast_types.contains(&ty) {
        let o = target.obj_ptr();
        let still = flash_data(unsafe { &*o })
            .map(|f| f.listeners.iter().any(|l| p.broadcast_types.contains(&l.ty)))
            .unwrap_or(false);
        if !still {
            p.broadcast.retain(|&x| x != o);
        }
    }
}

fn anyone_listens(ty: *mut Str) -> bool {
    player().type_counts.get(&ty).copied().unwrap_or(0) > 0
}

/// Report an uncaught error from player-driven code and carry on, as Flash does.
pub fn report(r: RF<()>, what: &str) {
    if r.is_err() {
        let v = vm().take_pending();
        eprintln!("[game] uncaught error in {}: {}", what, crate::errors::message_of(v));
    }
}

// ------------------------------------------------------------------ tree

pub fn is_on_stage(o: *mut Obj) -> bool {
    let stage = player().stage;
    let mut p = o;
    while !p.is_null() {
        if p == stage {
            return true;
        }
        p = disp(unsafe { &*p }).parent;
    }
    false
}

/// The timelines that are not on the stage.
/// Off-stage clips (`pending`: only those with a frame script waiting,
/// the only ones the script phase runs; scripts run there cannot leave
/// another clip's waiting, as a goto runs them at once).
fn clips_off_stage(pending: bool) -> Vec<*mut Obj> {
    // clips made together mostly share their parent: one walk for all
    let mut last = (std::ptr::null_mut(), false);
    let p = player();
    let off = |&o: &*mut Obj| {
        let d = disp(unsafe { &*o });
        if pending && !d.clip.as_ref().is_some_and(|c| c.script_pending) {
            return false;
        }
        let parent = d.parent;
        if parent.is_null() {
            return o != p.stage;
        }
        if last.0 != parent {
            last = (parent, is_on_stage(parent));
        }
        !last.1
    };
    p.clips.iter().copied().filter(off).collect()
}

/// The clips with no parent (but the stage): roots of off-stage trees.
fn clips_without_parent() -> Vec<*mut Obj> {
    let p = player();
    p.clips.iter().copied().filter(|&o| o != p.stage && disp(unsafe { &*o }).parent.is_null()).collect()
}

fn is_ancestor(a: *mut Obj, of: *mut Obj) -> bool {
    let mut p = of;
    while !p.is_null() {
        if p == a {
            return true;
        }
        p = disp(unsafe { &*p }).parent;
    }
    false
}

/// Depth-first list of `o` and its descendants.
fn subtree(o: *mut Obj, out: &mut Vec<*mut Obj>) {
    out.push(o);
    for &c in &disp(unsafe { &*o }).children {
        subtree(c, out);
    }
}

fn stage_event(o: *mut Obj, ty: *mut Str) {
    if !anyone_listens(ty) {
        return;
    }
    let mut all = Vec::new();
    subtree(o, &mut all);
    let name = unsafe { (*ty).to_string_lossy() };
    for x in all {
        report(events::fire(Val::obj(x), &name), &name);
    }
}

fn bubbling_event(o: *mut Obj, ty: *mut Str) -> RF<()> {
    if !anyone_listens(ty) {
        return Ok(());
    }
    let name = unsafe { (*ty).to_string_lossy() };
    let (e, _) = events::new_event(cls().event, &name, true);
    events::dispatch(Val::obj(o), e).map(|_| ())
}

/// Insert `child` into `parent` at `index` (removing it from its old parent).
pub fn add_child_at(parent: *mut Obj, child: *mut Obj, index: usize) -> RF<()> {
    if parent == child {
        return Err(throw_error(ErrKind::Argument, "Error #2024: An object cannot be added as a child of itself."));
    }
    if is_ancestor(child, parent) {
        return Err(throw_error(
            ErrKind::Argument,
            "Error #2150: An object cannot be added as a child to one of it's children (or children's children, etc.).",
        ));
    }
    let pd = disp(unsafe { &*parent });
    let cd = disp(unsafe { &*child });
    let mut index = index;
    if cd.parent == parent {
        let cur = pd.children.iter().position(|&c| c == child).unwrap();
        pd.children.remove(cur);
        index = index.min(pd.children.len());
        pd.children.insert(index, child);
        return Ok(());
    }
    if !cd.parent.is_null() {
        remove_child(cd.parent, child)?;
    }
    let pd = disp(unsafe { &*parent });
    index = index.min(pd.children.len());
    pd.children.insert(index, child);
    cd.parent = parent;
    cd.from_timeline = false;
    let p = player();
    bubbling_event(child, p.t_added)?;
    if is_on_stage(parent) {
        stage_event(child, p.t_added_to_stage);
    }
    Ok(())
}

pub fn remove_child(parent: *mut Obj, child: *mut Obj) -> RF<()> {
    let p = player();
    bubbling_event(child, p.t_removed)?;
    if is_on_stage(parent) {
        stage_event(child, p.t_removed_from_stage);
    }
    let pd = disp(unsafe { &*parent });
    if let Some(i) = pd.children.iter().position(|&c| c == child) {
        pd.children.remove(i);
    }
    let cd = disp(unsafe { &*child });
    cd.parent = std::ptr::null_mut();
    if p.focus == child {
        p.focus = std::ptr::null_mut();
    }
    Ok(())
}

fn child_index(parent: *mut Obj, child: *mut Obj) -> Option<usize> {
    disp(unsafe { &*parent }).children.iter().position(|&c| c == child)
}

// ------------------------------------------------------------------ transforms

pub fn set_matrix(o: &Obj, m: Mat) {
    let d = disp(o);
    d.set_matrix(m);
    d.script_transform = true;
}

pub fn concat_matrix(o: &Obj) -> Mat {
    let mut m = Mat::IDENTITY;
    let mut p: *const Obj = o;
    while !p.is_null() {
        let d = disp(unsafe { &*p });
        m = d.matrix.mul(&m);
        p = d.parent;
    }
    m
}

/// Matrix from `o`'s space to the stage, without the stage's own transform.
pub fn local_to_stage(v: Val, x: f64, y: f64) -> (f64, f64) {
    match v.as_obj() {
        Some(o) if try_disp(v).is_some() => concat_matrix(o).apply(x, y),
        _ => (x, y),
    }
}

fn twips(v: f64) -> f64 {
    ((v * 20.0) as i32) as f64 / 20.0
}

/// Content bounds of the object itself (no children), local space.
pub fn self_bounds(o: &Obj) -> Rect {
    let d = disp(o);
    let mut r = match &d.kind {
        DKind::Shape | DKind::Morph | DKind::StaticText => {
            d.symbol.map(|id| lib().bounds(id, d.ratio)).unwrap_or(Rect::EMPTY)
        }
        DKind::Bitmap { data, .. } => match super::bitmapdata::size_of(*data) {
            Some((w, h)) => Rect::xywh(0.0, 0.0, w as f64, h as f64),
            None => Rect::EMPTY,
        },
        DKind::Text(t) => t.bounds(),
        _ => Rect::EMPTY,
    };
    if !d.graphics.is_null() {
        r.union(&super::graphics::bounds(d.graphics));
    }
    r
}

/// Bounds of the object and its children, in its own space.
pub fn local_bounds(o: &Obj) -> Rect {
    let mut r = self_bounds(o);
    let d = disp(o);
    for &c in &d.children {
        let c = unsafe { &*c };
        let cd = disp(c);
        // timeline mask layers do not count
        if cd.clip_depth > 0 {
            continue;
        }
        r.union(&cd.matrix.transform_rect(&local_bounds(c)));
    }
    if let Some((x, y, w, h)) = d.scroll_rect {
        r = Rect::xywh(0.0, 0.0, w, h);
        let _ = (x, y);
    }
    r
}

/// Bounds in the parent's space (what width/height measure).
fn parent_bounds(o: &Obj) -> Rect {
    disp(o).matrix.transform_rect(&local_bounds(o))
}

fn bounds_in(o: &Obj, target: Val) -> Rect {
    let to_stage = concat_matrix(o);
    let m = match target.as_obj() {
        Some(t) if try_disp(target).is_some() => concat_matrix(t).invert().mul(&to_stage),
        _ => to_stage,
    };
    m.transform_rect(&local_bounds(o))
}

fn set_width(o: &Obj, value: f64) {
    let b = local_bounds(o);
    let (ow, oh) = (b.w(), b.h());
    let aspect = oh / ow;
    let (tx, ty) = if ow != 0.0 { (value / ow, value / oh) } else { (0.0, 0.0) };
    let d = disp(o);
    let (cos, sin) = (libm::cos(d.rot).abs(), libm::sin(d.rot).abs());
    let nx = aspect * (cos * tx + sin * ty) / ((cos + aspect * sin) * (aspect * cos + sin));
    let ny = (sin * d.sx + aspect * cos * d.sy) / (aspect * cos + sin);
    d.sx = if nx.is_finite() { nx } else { 0.0 };
    d.sy = if ny.is_finite() { ny } else { 0.0 };
    d.rebuild_matrix();
    d.script_transform = true;
}

fn set_height(o: &Obj, value: f64) {
    let b = local_bounds(o);
    let (ow, oh) = (b.w(), b.h());
    let aspect = ow / oh;
    let (tx, ty) = if oh != 0.0 { (value / ow, value / oh) } else { (0.0, 0.0) };
    let d = disp(o);
    let (cos, sin) = (libm::cos(d.rot).abs(), libm::sin(d.rot).abs());
    let nx = (aspect * cos * d.sx + sin * d.sy) / (aspect * cos + sin);
    let ny = aspect * (sin * tx + cos * ty) / ((cos + aspect * sin) * (aspect * cos + sin));
    d.sx = if nx.is_finite() { nx } else { 0.0 };
    d.sy = if ny.is_finite() { ny } else { 0.0 };
    d.rebuild_matrix();
    d.script_transform = true;
}

// ------------------------------------------------------------------ timelines

fn class_symbol(c: *mut ClassRt) -> Option<u16> {
    let l = lib();
    let mut k = c;
    while !k.is_null() {
        let kr = unsafe { &*k };
        if kr.abc_index.is_none() {
            return None; // reached a native class
        }
        if let Some(&id) = l.class_symbol.get(&kr.full_name) {
            return Some(id);
        }
        k = kr.sup;
    }
    None
}

/// The game class linked to a character, if any (runs its script on first use).
pub fn linked_class(id: u16) -> RF<Option<*mut ClassRt>> {
    if let Some(&c) = player().linked.get(&id) {
        return Ok(Some(c));
    }
    let Some(full) = lib().symbol_class.get(&id) else { return Ok(None) };
    let (pkg, name) = full.rsplit_once("::").unwrap_or(("", full.as_str()));
    let vm_ = vm();
    let n = vm_.intern(name);
    let ns = vm_.ns_public_uri(pkg);
    let Some(v) = props::get_global(n, &NsSpec::One(ns))? else { return Ok(None) };
    let c = props::class_of_value(v);
    if c.is_null() {
        return Ok(None);
    }
    player().linked.insert(id, c);
    Ok(Some(c))
}

fn next_instance_name() -> Val {
    let p = player();
    p.instance_count += 1;
    vm().str_val(&format!("instance{}", p.instance_count))
}

fn apply_placed(d: &mut Disp, p: &Placed, first: bool) {
    if first || !d.script_transform {
        d.set_matrix(p.matrix);
        d.cxform = p.cxform;
    }
    d.ratio = p.ratio;
    if first {
        d.blend = p.blend;
        d.visible = p.visible;
        d.cache_as_bitmap = p.cache_as_bitmap;
        d.clip_depth = p.clip_depth;
        if let Some(f) = p.filters {
            d.filters = super::filters::from_swf(f);
        }
    }
}

/// Create the display object for a timeline entry and add it to `parent`.
fn instantiate(parent: *mut Obj, p: &Placed) -> RF<()> {
    let c = cls();
    let (class, kind_hint) = match lib().get(p.id) {
        Some(Char::Sprite(_)) => (linked_class(p.id)?.unwrap_or(c.movie_clip), 0),
        Some(Char::Shape(_)) => (c.shape, 1),
        Some(Char::Morph(_)) => (c.morph_shape, 2),
        Some(Char::EditText(_)) => (linked_class(p.id)?.unwrap_or(c.text_field), 3),
        Some(Char::Text(_)) => (c.static_text, 4),
        Some(Char::Bitmap(_)) => (c.bitmap, 5),
        _ => return Ok(()),
    };
    let o = new_obj(class);
    let ov = Val::obj(o);
    let d = disp(o);
    d.symbol = Some(p.id);
    d.from_timeline = true;
    d.depth = p.depth as i32;
    d.born = p.born;
    apply_placed(d, p, true);
    d.name = match &p.name {
        Some(n) => vm().str_val(n),
        None => next_instance_name(),
    };
    match kind_hint {
        3 => {
            if let Some(Char::EditText(t)) = lib().get(p.id) {
                super::text::init_from_tag(o, t);
            }
        }
        5 => {
            let bd = super::bitmapdata::from_symbol(p.id)?;
            if let DKind::Bitmap { data, .. } = &mut d.kind {
                *data = bd;
            }
        }
        _ => {}
    }
    // insert before the first timeline child with a greater depth
    let pd = disp(unsafe { &*parent });
    let pos = pd
        .children
        .iter()
        .position(|&k| {
            let kd = disp(unsafe { &*k });
            kd.from_timeline && kd.depth > d.depth
        })
        .unwrap_or(pd.children.len());
    pd.children.insert(pos, o);
    d.parent = parent;
    // named instances become properties of the parent
    if let Some(n) = &p.name {
        let nm = vm().intern(n);
        let pv = Val::obj(parent);
        let pc = unsafe { (*parent).class() };
        match pc.itraits.find_ns(nm, NS_PUBLIC).copied() {
            Some(b @ Binding::Slot { .. }) => {
                let r = props::write_binding(pv, parent, &b, ov, true);
                report(r, "placing a named instance");
            }
            Some(_) => {}
            None if !pc.sealed => unsafe { (*parent).set_dyn(nm, ov) },
            None => {}
        }
    }
    props::construct_super(ov, class, &[])?;
    let pl = player();
    if anyone_listens(pl.t_added) {
        bubbling_event(o, pl.t_added)?;
    }
    if is_on_stage(parent) {
        stage_event(o, pl.t_added_to_stage);
    }
    Ok(())
}

/// Bring the timeline children of `o` to the state of `frame`. With
/// `only_new`, entries already passed are not re-created (a normal advance).
fn apply_frame(o: *mut Obj, frame: u16, only_new: bool) -> RF<()> {
    let d = disp(unsafe { &*o });
    let Some(tl) = d.symbol.and_then(|id| lib().timeline(id)) else { return Ok(()) };
    let Some(f) = tl.frame(frame) else { return Ok(()) };
    // remove or update existing timeline children
    let kids = d.children.clone();
    for k in kids {
        let kd = disp(unsafe { &*k });
        if !kd.from_timeline {
            continue;
        }
        match f.items.binary_search_by_key(&(kd.depth as u16), |p| p.depth) {
            Ok(i) if f.items[i].id == kd.symbol.unwrap_or(u16::MAX) && f.items[i].born == kd.born => {
                apply_placed(kd, &f.items[i], false);
            }
            _ => remove_child(o, k)?,
        }
    }
    // add entries that have no object yet
    for p in &f.items {
        if only_new && p.born + 1 != frame {
            continue;
        }
        let exists = disp(unsafe { &*o })
            .children
            .iter()
            .any(|&k| {
                let kd = disp(unsafe { &*k });
                kd.from_timeline && kd.depth == p.depth as i32
            });
        if !exists {
            instantiate(o, p)?;
        }
    }
    Ok(())
}

/// Native constructor work shared by Sprite and MovieClip: build the symbol's
/// first frame.
fn init_symbol(this: Val) -> RF<()> {
    let o = this_obj(this)?;
    let d = disp(o);
    if d.symbol.is_none() {
        d.symbol = class_symbol(o.class);
    }
    let Some(id) = d.symbol else {
        return Ok(());
    };
    let Some(tl) = lib().timeline(id) else { return Ok(()) };
    if let Some(c) = &mut d.clip {
        c.timeline = Some(tl);
        c.total = tl.total();
        c.cur = 1;
        mark_pending(o as *const Obj as *mut Obj, c);
        if c.total > 1 {
            player().clips.push(o);
        }
    }
    apply_frame(o, 1, false)
}

fn clip_of(this: Val) -> RF<&'static mut Clip> {
    dsp(this)?
        .clip
        .as_deref_mut()
        .map(|c| unsafe { &mut *(c as *mut Clip) })
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a MovieClip."))
}

/// Clips made to wait for their frame script, since the script phase of
/// the frame started, whose script was there to run (or added while they
/// waited); "unknown" after a collection (the list could hold freed clips).
/// A goto's walk for waiting scripts (over the whole display list, for
/// every button a goto changed) runs scripts only of those it reaches: when
/// none of them is in reach it is not made (the clips it would find have
/// no script; the phase visits every clip, so none waits after it).
struct Waiting {
    list: Vec<*mut Obj>,
    unknown: bool,
}
static mut WAITING: Waiting = Waiting { list: Vec::new(), unknown: false };

/// The phase that visits every clip starts.
fn waiting_reset() {
    unsafe {
        let w = &mut *std::ptr::addr_of_mut!(WAITING);
        w.list.clear();
        w.unknown = false;
    }
}

/// Before a collection (the clips listed may be freed).
pub fn before_collect() {
    unsafe {
        let w = &mut *std::ptr::addr_of_mut!(WAITING);
        if !w.list.is_empty() {
            w.list.clear();
            w.unknown = true;
        }
    }
}

fn waits(o: *mut Obj) -> bool {
    let Some(c) = disp(unsafe { &*o }).clip.as_ref() else { return false };
    c.script_pending && props::is_callable(c.scripts.get((c.cur as usize).wrapping_sub(1)).copied().unwrap_or(Val::UNDEF))
}

fn inside(mut p: *mut Obj, top: *mut Obj) -> bool {
    while !p.is_null() {
        if p == top {
            return true;
        }
        p = disp(unsafe { &*p }).parent;
    }
    false
}

/// Whether a goto of `o` must walk for waiting scripts: over the stage,
/// and at all.
fn scripts_waiting(o: *mut Obj) -> (bool, bool) {
    if crate::log::env_flag!("GCCS_GOTO_WALKS") {
        return (true, true);
    }
    let w = unsafe { &mut *std::ptr::addr_of_mut!(WAITING) };
    if w.unknown {
        return (true, true);
    }
    w.list.retain(|&c| waits(c));
    if w.list.len() > 64 {
        return (true, true);
    }
    let stage = player().stage;
    let on_stage = w.list.iter().any(|&c| inside(c, stage));
    // (a building drawn by the game is not on the stage and often waits
    // for its own script only)
    (on_stage, on_stage || !is_on_stage(o) && w.list.iter().any(|&c| inside(c, o)))
}

/// The clip waits for the script of its frame.
fn mark_pending(o: *mut Obj, c: &mut Clip) {
    c.script_pending = true;
    let f = c.scripts.get((c.cur as usize).wrapping_sub(1)).copied().unwrap_or(Val::UNDEF);
    if props::is_callable(f) {
        unsafe { (*std::ptr::addr_of_mut!(WAITING)).list.push(o) };
    }
}

/// Run the pending frame script of one clip.
fn run_own_script(o: *mut Obj) -> RF<()> {
    let d = disp(unsafe { &*o });
    let Some(c) = d.clip.as_mut() else { return Ok(()) };
    if !c.script_pending {
        return Ok(());
    }
    c.script_pending = false;
    let f = c.scripts.get(c.cur as usize - 1).copied().unwrap_or(Val::UNDEF);
    if props::is_callable(f) {
        props::call_value(f, Val::obj(o), &[])?;
    }
    Ok(())
}

/// Frame-script phase over a subtree (parents before children).
fn run_scripts_tree(o: *mut Obj) {
    // each object's children as they are once its own script has run, on
    // one stack (a goto in a script walks with another)
    fn walk(o: *mut Obj, kids: &mut Vec<*mut Obj>) {
        report(run_own_script(o), "a frame script");
        let from = kids.len();
        kids.extend_from_slice(&disp(unsafe { &*o }).children);
        let to = kids.len();
        for i in from..to {
            walk(kids[i], kids);
        }
        kids.truncate(from);
    }
    thread_local!(static KIDS: std::cell::Cell<Vec<*mut Obj>> = const { std::cell::Cell::new(Vec::new()) });
    let mut kids = KIDS.take();
    kids.clear();
    walk(o, &mut kids);
    KIDS.set(kids);
}

fn goto(this: Val, frame: u16, play: bool) -> RF<()> {
    let o = this.obj_ptr();
    let c = clip_of(this)?;
    c.playing = play;
    let target = frame.clamp(1, c.total.max(1));
    if target == c.cur {
        return Ok(());
    }
    let step = target == c.cur + 1;
    apply_frame(o, target, step)?;
    let c = clip_of(this)?;
    c.cur = target;
    mark_pending(o, c);
    let (stage, walk) = scripts_waiting(o);
    // a goto runs a nested frame: scripts, then exitFrame (the walk for
    // them only if one may be waiting: see SCRIPTS_WAITING)
    if walk {
        if stage {
            run_scripts_tree(player().stage);
        }
        if !is_on_stage(o) {
            run_scripts_tree(o);
        }
    } else {
        // (what the walk does to the clips it finds with no script)
        c.script_pending = false;
    }
    broadcast("exitFrame");
    Ok(())
}

fn frame_arg(this: Val, v: Val) -> RF<u16> {
    let c = clip_of(this)?;
    if v.is_str() {
        let s = conv::to_rust_string(v)?;
        if let Some(f) = c.timeline.and_then(|t| t.label_frame(&s)) {
            return Ok(f);
        }
        let n = conv::to_number(v)?;
        if n.is_finite() {
            return Ok(n.max(1.0).min(u16::MAX as f64) as u16);
        }
        return Err(throw_error(
            ErrKind::Argument,
            &format!("Error #2109: Frame label {s} not found in scene {s}."),
        ));
    }
    let n = conv::to_number(v)?;
    Ok(if n.is_finite() { n.max(1.0).min(u16::MAX as f64) as u16 } else { 1 })
}

/// Advance one playing clip by a frame (enter-frame phase).
fn advance_clip(o: *mut Obj) -> RF<()> {
    let d = disp(unsafe { &*o });
    let Some(c) = d.clip.as_mut() else { return Ok(()) };
    if !c.playing || c.total <= 1 {
        return Ok(());
    }
    let next = if c.cur >= c.total { 1 } else { c.cur + 1 };
    let looped = next == 1;
    apply_frame(o, next, !looped)?;
    let c = disp(unsafe { &*o }).clip.as_mut().unwrap();
    c.cur = next;
    mark_pending(o, c);
    Ok(())
}

fn advance_tree(o: *mut Obj) {
    // children first, then the clip itself (Flash resolves removals bottom-up)
    let kids = disp(unsafe { &*o }).children.clone();
    for k in kids.iter().rev() {
        advance_tree(*k);
    }
    report(advance_clip(o), "a timeline");
}

// ------------------------------------------------------------------ frame phases

pub fn broadcast(ty: &str) {
    let t = vm().intern(ty);
    let list = player().broadcast.clone();
    for o in list {
        if !events::has_listener(Val::obj(o), t) {
            continue;
        }
        let (e, _) = events::new_event(cls().event, ty, false);
        report(events::dispatch(Val::obj(o), e).map(|_| ()), ty);
    }
}

/// One frame of the player: timelines, enterFrame, frame scripts, exitFrame.
pub fn run_frame() {
    let p = player();
    // enter: advance timelines on stage, then orphans
    advance_tree(p.stage);
    for o in clips_without_parent() {
        // (one advanced before may have taken it in)
        if disp(unsafe { &*o }).parent.is_null() {
            advance_tree(o);
        }
    }
    broadcast("enterFrame");
    broadcast("frameConstructed");
    // frame scripts (every clip is visited: none waits after)
    waiting_reset();
    run_scripts_tree(player().stage);
    for o in clips_off_stage(true) {
        report(run_own_script(o), "a frame script");
    }
    broadcast("exitFrame");
}

/// Create the stage and the document class instance on it.
pub fn start(doc_class: *mut ClassRt) -> RF<Val> {
    init_player();
    let root = new_obj(doc_class);
    let rv = Val::obj(root);
    let d = disp(root);
    d.symbol = Some(0);
    d.name = vm().str_val("root1");
    let p = player();
    p.root = root;
    let sd = disp(unsafe { &*p.stage });
    sd.children.push(root);
    d.parent = p.stage;
    props::construct_super(rv, doc_class, &[])?;
    Ok(rv)
}

/// Print the display list (debugging aid for `--dump-tree`).
pub fn dump_tree(o: *mut Obj, depth: usize, out: &mut String) {
    let ob = unsafe { &*o };
    let d = disp(ob);
    let name = conv::to_rust_string(d.name).unwrap_or_default();
    let kind = match &d.kind {
        DKind::Container => "",
        DKind::Shape => " shape",
        DKind::Morph => " morph",
        DKind::StaticText => " static-text",
        DKind::Bitmap { .. } => " bitmap",
        DKind::Text(_) => " text",
        DKind::Stage => " stage",
    };
    let frame = d.clip.as_ref().map(|c| format!(" frame {}/{}", c.cur, c.total)).unwrap_or_default();
    let text = match &d.kind {
        DKind::Text(t) => format!(" \"{}\"", String::from_utf16_lossy(&t.text).chars().take(40).collect::<String>()),
        _ => String::new(),
    };
    out.push_str(&format!(
        "{}{} [{}]{}{}{} at ({}, {}){}\n",
        "  ".repeat(depth),
        name,
        ob.class().full_name,
        kind,
        frame,
        text,
        d.matrix.tx,
        d.matrix.ty,
        if d.visible { "" } else { " hidden" }
    ));
    for &c in &d.children {
        dump_tree(c, depth + 1, out);
    }
}

// ------------------------------------------------------------------ hit tests

fn hit_bounds(o: &Obj, sx: f64, sy: f64) -> bool {
    let m = concat_matrix(o).invert();
    let (lx, ly) = m.apply(sx, sy);
    local_bounds(o).contains(lx, ly)
}

/// Whether the object's own drawing (not its children) covers a local point.
pub fn self_hit(o: &Obj, lx: f64, ly: f64) -> bool {
    use crate::render::shape;
    let d = disp(o);
    let own = match &d.kind {
        DKind::Shape => d.symbol.and_then(shape::shape).is_some_and(|g| shape::hit(g, lx, ly)),
        DKind::Morph => d.symbol.and_then(|id| shape::morph_at(id, d.ratio)).is_some_and(|g| shape::hit(g, lx, ly)),
        DKind::StaticText | DKind::Bitmap { .. } | DKind::Text(_) => self_bounds(o).contains(lx, ly),
        _ => false,
    };
    if own {
        return true;
    }
    match d.graphics.as_obj().and_then(|g| g.native::<super::graphics::GraphicsData>()) {
        Some(g) if !g.cmds.is_empty() && g.bounds.contains(lx, ly) => match &g.geom {
            Some((v, geom)) if *v == g.version => shape::hit(geom, lx, ly),
            _ => shape::hit(&shape::from_commands(&g.cmds), lx, ly),
        },
        _ => false,
    }
}

/// Shape-accurate hit test in stage coordinates.
pub fn hit_shape(o: &Obj, sx: f64, sy: f64) -> bool {
    let d = disp(o);
    if !d.visible {
        return false;
    }
    let inv = concat_matrix(o).invert();
    let (lx, ly) = inv.apply(sx, sy);
    if self_hit(o, lx, ly) {
        return true;
    }
    d.children.iter().any(|&c| {
        let cd = disp(unsafe { &*c });
        cd.clip_depth == 0 && hit_shape(unsafe { &*c }, sx, sy)
    })
}

// ------------------------------------------------------------------ classes

fn num_arg(a: &[Val]) -> RF<f64> {
    arg_num(a, 0, f64::NAN)
}

fn undef(_: ()) -> R {
    Ok(Val::UNDEF)
}

/// How far a text field's x and y are from its matrix: they are where its
/// box starts, which need not be at the field's own origin (a field drawn in
/// the Flash editor starts 2 px up and left of it). (0, 0) for the rest.
fn text_origin(d: &Disp) -> (f64, f64) {
    match &d.kind {
        DKind::Text(t) => (d.sx * t.x0, d.sy * t.y0),
        _ => (0.0, 0.0),
    }
}

fn install_display_object(c: &mut Classes) {
    let d = define_class("flash.display", "DisplayObject", c.event_dispatcher);
    c.display_object = d;
    unsafe {
        (*d).alloc = Some(|_| alloc_with(DKind::Shape, false));
        (*d).native_ctor = Some(|t, _| {
            let d = dsp(t)?;
            if d.name.is_null() {
                d.name = next_instance_name();
            }
            Ok(Val::UNDEF)
        });
    }
    accessor(d, "x", |t, _| dsp(t).map(|d| Val::num(d.matrix.tx + text_origin(d).0)), |t, a| {
        let d = dsp(t)?;
        let v = num_arg(a)?;
        d.matrix.tx = twips(v - text_origin(d).0);
        d.script_transform = true;
        Ok(Val::UNDEF)
    });
    accessor(d, "y", |t, _| dsp(t).map(|d| Val::num(d.matrix.ty + text_origin(d).1)), |t, a| {
        let d = dsp(t)?;
        let v = num_arg(a)?;
        d.matrix.ty = twips(v - text_origin(d).1);
        d.script_transform = true;
        Ok(Val::UNDEF)
    });
    accessor(d, "z", |_, _| Ok(Val::num(0.0)), |_, _| Ok(Val::UNDEF));
    accessor(d, "scaleX", |t, _| Ok(Val::num(dsp(t)?.sx)), |t, a| {
        let d = dsp(t)?;
        d.sx = num_arg(a)?;
        d.rebuild_matrix();
        d.script_transform = true;
        Ok(Val::UNDEF)
    });
    accessor(d, "scaleY", |t, _| Ok(Val::num(dsp(t)?.sy)), |t, a| {
        let d = dsp(t)?;
        d.sy = num_arg(a)?;
        d.rebuild_matrix();
        d.script_transform = true;
        Ok(Val::UNDEF)
    });
    accessor(d, "scaleZ", |_, _| Ok(Val::num(1.0)), |_, _| Ok(Val::UNDEF));
    accessor(
        d,
        "rotation",
        |t, _| Ok(Val::num(dsp(t)?.rot.to_degrees())),
        |t, a| {
            let d = dsp(t)?;
            let mut deg = num_arg(a)? % 360.0;
            if deg > 180.0 {
                deg -= 360.0;
            } else if deg < -180.0 {
                deg += 360.0;
            }
            if !deg.is_finite() {
                return Ok(Val::UNDEF);
            }
            let r = deg.to_radians();
            d.skew_y += r - d.rot;
            d.rot = r;
            d.rebuild_matrix();
            d.script_transform = true;
            Ok(Val::UNDEF)
        },
    );
    accessor(
        d,
        "width",
        |t, _| Ok(Val::num(parent_bounds(this_obj(t)?).w())),
        |t, a| {
            let v = num_arg(a)?;
            if let DKind::Text(td) = &mut dsp(t)?.kind {
                // a text field's width is its box, not a scale
                if v.is_finite() && v >= 0.0 {
                    td.w = v;
                    td.layout_dirty = true;
                }
                return Ok(Val::UNDEF);
            }
            if v.is_finite() && v >= 0.0 {
                set_width(this_obj(t)?, v);
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        d,
        "height",
        |t, _| Ok(Val::num(parent_bounds(this_obj(t)?).h())),
        |t, a| {
            let v = num_arg(a)?;
            if let DKind::Text(td) = &mut dsp(t)?.kind {
                if v.is_finite() && v >= 0.0 {
                    td.h = v;
                }
                return Ok(Val::UNDEF);
            }
            if v.is_finite() && v >= 0.0 {
                set_height(this_obj(t)?, v);
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        d,
        "alpha",
        |t, _| Ok(Val::num(dsp(t)?.cxform.mul[3])),
        |t, a| {
            // stored as 8.8 fixed point, like Flash
            let v = num_arg(a)?;
            let q = if v.is_nan() { 0.0 } else { ((v * 256.0) as i16) as f64 / 256.0 };
            dsp(t)?.cxform.mul[3] = q;
            Ok(Val::UNDEF)
        },
    );
    accessor(d, "visible", |t, _| Ok(Val::bool(dsp(t)?.visible)), |t, a| {
        dsp(t)?.visible = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    accessor(d, "name", |t, _| Ok(dsp(t)?.name), |t, a| {
        let d = dsp(t)?;
        if d.from_timeline {
            return Err(throw_error(
                ErrKind::Error,
                "Error #2078: The name property of a Timeline-placed object cannot be modified.",
            ));
        }
        d.name = conv::coerce_str(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    getter(d, "parent", |t, _| {
        let p = dsp(t)?.parent;
        Ok(if p.is_null() { Val::NULL } else { Val::obj(p) })
    });
    getter(d, "stage", |t, _| {
        let o = this_obj(t)?;
        Ok(if is_on_stage(o) { Val::obj(player().stage) } else { Val::NULL })
    });
    getter(d, "root", |t, _| {
        let o: *mut Obj = this_obj(t)?;
        let p = player();
        if o == p.stage {
            return Ok(Val::obj(o));
        }
        if is_on_stage(o) {
            return Ok(Val::obj(p.root));
        }
        // off the display list: the topmost ancestor if it is a timeline root
        let mut top = o;
        while !disp(unsafe { &*top }).parent.is_null() {
            top = disp(unsafe { &*top }).parent;
        }
        Ok(if top == p.root { Val::obj(top) } else { Val::NULL })
    });
    getter(d, "loaderInfo", |_, _| Ok(Val::NULL));
    accessor(
        d,
        "mask",
        |t, _| {
            let m = dsp(t)?.mask;
            Ok(if m.is_null() { Val::NULL } else { Val::obj(m) })
        },
        |t, a| {
            let v = arg(a, 0);
            let m = if v.is_nullish() { std::ptr::null_mut() } else { display_arg(v, "mask")? };
            let d = dsp(t)?;
            if !d.mask.is_null() {
                disp(unsafe { &*d.mask }).is_mask = false;
            }
            d.mask = m;
            if !m.is_null() {
                disp(unsafe { &*m }).is_mask = true;
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        d,
        "filters",
        |t, _| {
            let list = dsp(t)?.filters.clone();
            let copies = super::filters::clone_all(&list)?;
            Ok(Val::obj(vm().new_array(copies)))
        },
        |t, a| {
            let v = arg(a, 0);
            let items: Vec<Val> = match v.as_obj().map(|o| &o.kind) {
                Some(ObjKind::Array(x)) => x.clone(),
                _ => Vec::new(),
            };
            let copies = super::filters::clone_all(&items)?;
            dsp(t)?.filters = copies;
            Ok(Val::UNDEF)
        },
    );
    accessor(
        d,
        "blendMode",
        |t, _| ok_str(super::misc::blend_name(dsp(t)?.blend)),
        |t, a| {
            let s = arg_string(a, 0)?;
            match super::misc::blend_code(&s) {
                Some(b) => {
                    dsp(t)?.blend = b;
                    Ok(Val::UNDEF)
                }
                None => Err(throw_error(ErrKind::Argument, "Error #2008: Parameter blendMode must be one of the accepted values.")),
            }
        },
    );
    accessor(d, "cacheAsBitmap", |t, _| Ok(Val::bool(dsp(t)?.cache_as_bitmap)), |t, a| {
        dsp(t)?.cache_as_bitmap = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(d, "opaqueBackground", |t, _| Ok(dsp(t)?.opaque_bg), |t, a| {
        dsp(t)?.opaque_bg = arg(a, 0);
        Ok(Val::UNDEF)
    });
    accessor(
        d,
        "scrollRect",
        |t, _| {
            Ok(match dsp(t)?.scroll_rect {
                Some((x, y, w, h)) => geom::new_rect(x, y, w, h),
                None => Val::NULL,
            })
        },
        |t, a| {
            dsp(t)?.scroll_rect = geom::rect_of(arg(a, 0))?;
            Ok(Val::UNDEF)
        },
    );
    accessor(d, "scale9Grid", |_, _| Ok(Val::NULL), |_, _| Ok(Val::UNDEF));
    accessor(
        d,
        "transform",
        |t, _| Ok(geom::new_transform(t)),
        |t, a| {
            let src = arg(a, 0);
            if src.is_nullish() {
                return Err(null_arg("transform"));
            }
            let m = props::get_public(src, vm().intern("matrix"))?;
            let ct = props::get_public(src, vm().intern("colorTransform"))?;
            let o = this_obj(t)?;
            if let Some(m) = geom::matrix_of(m)? {
                set_matrix(o, m);
            }
            if let Some(c) = geom::cxform_of(ct)? {
                disp(o).cxform = c;
            }
            Ok(Val::UNDEF)
        },
    );
    getter(d, "mouseX", |t, _| {
        let o = this_obj(t)?;
        let p = player();
        Ok(Val::num(twips(concat_matrix(o).invert().apply(p.mouse_x, p.mouse_y).0)))
    });
    getter(d, "mouseY", |t, _| {
        let o = this_obj(t)?;
        let p = player();
        Ok(Val::num(twips(concat_matrix(o).invert().apply(p.mouse_x, p.mouse_y).1)))
    });
    method(d, "getBounds", |t, a| Ok(geom::rect_val(&bounds_in(this_obj(t)?, arg(a, 0)))));
    method(d, "getRect", |t, a| Ok(geom::rect_val(&bounds_in(this_obj(t)?, arg(a, 0)))));
    method(d, "localToGlobal", |t, a| {
        let (x, y) = geom::point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        let (gx, gy) = concat_matrix(this_obj(t)?).apply(x, y);
        Ok(geom::new_point(gx, gy))
    });
    method(d, "globalToLocal", |t, a| {
        let (x, y) = geom::point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        let (lx, ly) = concat_matrix(this_obj(t)?).invert().apply(x, y);
        Ok(geom::new_point(lx, ly))
    });
    method(d, "hitTestPoint", |t, a| {
        let o = this_obj(t)?;
        let (x, y) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
        let shape = arg_bool(a, 2, false);
        Ok(Val::bool(if shape { hit_shape(o, x, y) } else { hit_bounds(o, x, y) }))
    });
    method(d, "hitTestObject", |t, a| {
        let o = this_obj(t)?;
        let other = display_arg(arg(a, 0), "obj")?;
        let r1 = concat_matrix(o).transform_rect(&local_bounds(o));
        let other = unsafe { &*other };
        let r2 = concat_matrix(other).transform_rect(&local_bounds(other));
        Ok(Val::bool(
            !r1.is_empty_bounds()
                && !r2.is_empty_bounds()
                && r1.x0 < r2.x1
                && r2.x0 < r1.x1
                && r1.y0 < r2.y1
                && r2.y0 < r1.y1,
        ))
    });
}

fn install_interactive(c: &mut Classes) {
    let i = define_class("flash.display", "InteractiveObject", c.display_object);
    c.interactive_object = i;
    accessor(i, "mouseEnabled", |t, _| Ok(Val::bool(dsp(t)?.mouse_enabled)), |t, a| {
        dsp(t)?.mouse_enabled = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    accessor(i, "doubleClickEnabled", |t, _| Ok(Val::bool(dsp(t)?.double_click)), |t, a| {
        dsp(t)?.double_click = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(
        i,
        "tabEnabled",
        |t, _| {
            let d = dsp(t)?;
            Ok(if d.tab_enabled.is_undef() { Val::bool(d.button_mode) } else { d.tab_enabled })
        },
        |t, a| {
            dsp(t)?.tab_enabled = Val::bool(arg_bool(a, 0, false));
            Ok(Val::UNDEF)
        },
    );
    accessor(i, "tabIndex", |t, _| Ok(Val::int(dsp(t)?.tab_index)), |t, a| {
        dsp(t)?.tab_index = arg_int(a, 0, -1)?;
        Ok(Val::UNDEF)
    });
    accessor(i, "focusRect", |t, _| Ok(dsp(t)?.focus_rect), |t, a| {
        dsp(t)?.focus_rect = arg(a, 0);
        Ok(Val::UNDEF)
    });
    accessor(i, "contextMenu", |t, _| Ok(dsp(t)?.context_menu), |t, a| {
        dsp(t)?.context_menu = arg(a, 0);
        Ok(Val::UNDEF)
    });
}

fn container_this(t: Val) -> RF<*mut Obj> {
    let o = this_obj(t)?;
    if !disp(o).is_container() {
        return Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a DisplayObjectContainer."));
    }
    Ok(o)
}

fn index_arg(a: &[Val], i: usize, max: usize) -> RF<usize> {
    let n = arg_int(a, i, 0)?;
    if n < 0 || n as usize > max {
        return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
    }
    Ok(n as usize)
}

fn install_container(c: &mut Classes) {
    let k = define_class("flash.display", "DisplayObjectContainer", c.interactive_object);
    c.container = k;
    unsafe { (*k).alloc = Some(|_| alloc_with(DKind::Container, false)) };
    getter(k, "numChildren", |t, _| Ok(Val::int(dsp(t)?.children.len() as i32)));
    accessor(k, "mouseChildren", |t, _| Ok(Val::bool(dsp(t)?.mouse_children)), |t, a| {
        dsp(t)?.mouse_children = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    accessor(k, "tabChildren", |t, _| Ok(Val::bool(dsp(t)?.tab_children)), |t, a| {
        dsp(t)?.tab_children = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    method(k, "addChild", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        let n = disp(unsafe { &*p }).children.len();
        let n = if disp(unsafe { &*ch }).parent == p { n - 1 } else { n };
        add_child_at(p, ch, n)?;
        Ok(Val::obj(ch))
    });
    method(k, "addChildAt", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        let n = disp(unsafe { &*p }).children.len();
        let i = index_arg(a, 1, n)?;
        add_child_at(p, ch, i)?;
        Ok(Val::obj(ch))
    });
    method(k, "removeChild", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        if disp(unsafe { &*ch }).parent != p {
            return Err(throw_error(ErrKind::Argument, "Error #2025: The supplied DisplayObject must be a child of the caller."));
        }
        remove_child(p, ch)?;
        Ok(Val::obj(ch))
    });
    method(k, "removeChildAt", |t, a| {
        let p = container_this(t)?;
        let n = disp(unsafe { &*p }).children.len();
        let i = arg_int(a, 0, 0)?;
        if i < 0 || i as usize >= n {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        let ch = disp(unsafe { &*p }).children[i as usize];
        remove_child(p, ch)?;
        Ok(Val::obj(ch))
    });
    method(k, "removeChildren", |t, a| {
        let p = container_this(t)?;
        let n = disp(unsafe { &*p }).children.len() as i64;
        let b = arg_int(a, 0, 0)? as i64;
        let e = if a.len() > 1 { arg_num(a, 1, 0.0)? as i64 } else { i32::MAX as i64 };
        let e = e.min(n - 1);
        if n == 0 && b == 0 {
            return Ok(Val::UNDEF);
        }
        if b < 0 || b >= n || e < b {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        let list: Vec<*mut Obj> = disp(unsafe { &*p }).children[b as usize..=e as usize].to_vec();
        for ch in list {
            remove_child(p, ch)?;
        }
        Ok(Val::UNDEF)
    });
    method(k, "getChildAt", |t, a| {
        let p = container_this(t)?;
        let d = disp(unsafe { &*p });
        let i = arg_int(a, 0, 0)?;
        if i < 0 || i as usize >= d.children.len() {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        Ok(Val::obj(d.children[i as usize]))
    });
    method(k, "getChildByName", |t, a| {
        let p = container_this(t)?;
        let n = intern_val(arg(a, 0))?;
        for &ch in &disp(unsafe { &*p }).children {
            let nm = disp(unsafe { &*ch }).name;
            if nm.is_str() && vm().intern_ptr(nm.str_ptr()) == n {
                return Ok(Val::obj(ch));
            }
        }
        Ok(Val::NULL)
    });
    method(k, "getChildIndex", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        match child_index(p, ch) {
            Some(i) => Ok(Val::int(i as i32)),
            None => Err(throw_error(ErrKind::Argument, "Error #2025: The supplied DisplayObject must be a child of the caller.")),
        }
    });
    method(k, "setChildIndex", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        let n = disp(unsafe { &*p }).children.len();
        let i = arg_int(a, 1, 0)?;
        let Some(cur) = child_index(p, ch) else {
            return Err(throw_error(ErrKind::Argument, "Error #2025: The supplied DisplayObject must be a child of the caller."));
        };
        if i < 0 || i as usize >= n {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        let d = disp(unsafe { &*p });
        d.children.remove(cur);
        d.children.insert(i as usize, ch);
        Ok(Val::UNDEF)
    });
    method(k, "swapChildren", |t, a| {
        let p = container_this(t)?;
        let c1 = display_arg(arg(a, 0), "child1")?;
        let c2 = display_arg(arg(a, 1), "child2")?;
        let (Some(i), Some(j)) = (child_index(p, c1), child_index(p, c2)) else {
            return Err(throw_error(ErrKind::Argument, "Error #2025: The supplied DisplayObject must be a child of the caller."));
        };
        disp(unsafe { &*p }).children.swap(i, j);
        Ok(Val::UNDEF)
    });
    method(k, "swapChildrenAt", |t, a| {
        let p = container_this(t)?;
        let n = disp(unsafe { &*p }).children.len();
        let (i, j) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        if i < 0 || j < 0 || i as usize >= n || j as usize >= n {
            return Err(throw_error(ErrKind::Range, "Error #2006: The supplied index is out of bounds."));
        }
        disp(unsafe { &*p }).children.swap(i as usize, j as usize);
        Ok(Val::UNDEF)
    });
    method(k, "contains", |t, a| {
        let p = container_this(t)?;
        let ch = display_arg(arg(a, 0), "child")?;
        Ok(Val::bool(is_ancestor(p, ch)))
    });
    method(k, "getObjectsUnderPoint", |t, a| {
        let p = container_this(t)?;
        let (x, y) = geom::point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        let mut all = Vec::new();
        subtree(p, &mut all);
        let hits: Vec<Val> = all
            .into_iter()
            .skip(1)
            .filter(|&o| !disp(unsafe { &*o }).is_container() && hit_shape(unsafe { &*o }, x, y))
            .map(|o| Val::obj(o))
            .collect();
        Ok(Val::obj(vm().new_array(hits)))
    });
    method(k, "areInaccessibleObjectsUnderPoint", |_, _| Ok(Val::FALSE));
}

fn graphics_of(t: Val) -> R {
    let d = dsp(t)?;
    if d.graphics.is_null() {
        d.graphics = super::graphics::new_graphics(t);
    }
    Ok(d.graphics)
}

fn install_sprite_and_clip(c: &mut Classes) {
    let s = define_class("flash.display", "Sprite", c.container);
    c.sprite = s;
    unsafe {
        (*s).native_ctor = Some(|t, a| {
            (cls().display_object_ctor())(t, a)?;
            init_symbol(t)?;
            Ok(Val::UNDEF)
        });
    }
    getter(s, "graphics", |t, _| graphics_of(t));
    accessor(s, "buttonMode", |t, _| Ok(Val::bool(dsp(t)?.button_mode)), |t, a| {
        dsp(t)?.button_mode = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(s, "useHandCursor", |t, _| Ok(Val::bool(dsp(t)?.use_hand_cursor)), |t, a| {
        dsp(t)?.use_hand_cursor = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    accessor(
        s,
        "hitArea",
        |t, _| {
            let h = dsp(t)?.hit_area;
            Ok(if h.is_null() { Val::NULL } else { Val::obj(h) })
        },
        |t, a| {
            let v = arg(a, 0);
            dsp(t)?.hit_area = if v.is_nullish() { std::ptr::null_mut() } else { display_arg(v, "hitArea")? };
            Ok(Val::UNDEF)
        },
    );
    accessor(
        s,
        "soundTransform",
        |t, _| super::media::sound_transform_copy(dsp(t)?.sound_transform),
        |t, a| {
            dsp(t)?.sound_transform = super::media::sound_transform_copy(arg(a, 0))?;
            Ok(Val::UNDEF)
        },
    );
    getter(s, "dropTarget", |_, _| Ok(Val::NULL));
    method(s, "startDrag", |_, _| {
        not_implemented("Sprite.startDrag");
        Ok(Val::UNDEF)
    });
    method(s, "stopDrag", |_, _| Ok(Val::UNDEF));

    let m = define_class("flash.display", "MovieClip", s);
    c.movie_clip = m;
    unsafe {
        (*m).sealed = false;
        (*m).alloc = Some(|_| alloc_with(DKind::Container, true));
    }
    getter(m, "currentFrame", |t, _| Ok(Val::int(clip_of(t)?.cur as i32)));
    getter(m, "totalFrames", |t, _| Ok(Val::int(clip_of(t)?.total as i32)));
    getter(m, "framesLoaded", |t, _| Ok(Val::int(clip_of(t)?.total as i32)));
    getter(m, "isPlaying", |t, _| Ok(Val::bool(clip_of(t)?.playing)));
    accessor(m, "enabled", |t, _| Ok(Val::bool(clip_of(t)?.enabled)), |t, a| {
        clip_of(t)?.enabled = arg_bool(a, 0, true);
        Ok(Val::UNDEF)
    });
    accessor(m, "trackAsMenu", |_, _| Ok(Val::FALSE), |_, _| Ok(Val::UNDEF));
    getter(m, "currentLabel", |t, _| {
        let c = clip_of(t)?;
        let l = c.timeline.and_then(|tl| tl.labels.iter().filter(|(_, f)| *f <= c.cur).last());
        Ok(match l {
            Some((n, _)) => str_val(n),
            None => Val::NULL,
        })
    });
    getter(m, "currentFrameLabel", |t, _| {
        let c = clip_of(t)?;
        let l = c.timeline.and_then(|tl| tl.labels.iter().find(|(_, f)| *f == c.cur));
        Ok(match l {
            Some((n, _)) => str_val(n),
            None => Val::NULL,
        })
    });
    getter(m, "currentLabels", |t, _| {
        let c = clip_of(t)?;
        let items: Vec<Val> = c
            .timeline
            .map(|tl| tl.labels.iter().map(|(n, f)| super::misc::new_frame_label(n, *f)).collect())
            .unwrap_or_default();
        Ok(Val::obj(vm().new_array(items)))
    });
    method(m, "play", |t, _| {
        clip_of(t)?.playing = true;
        Ok(Val::UNDEF)
    });
    method(m, "stop", |t, _| {
        clip_of(t)?.playing = false;
        Ok(Val::UNDEF)
    });
    method(m, "gotoAndStop", |t, a| {
        let f = frame_arg(t, arg(a, 0))?;
        goto(t, f, false).and_then(|_| undef(()))
    });
    method(m, "gotoAndPlay", |t, a| {
        let f = frame_arg(t, arg(a, 0))?;
        goto(t, f, true).and_then(|_| undef(()))
    });
    method(m, "nextFrame", |t, _| {
        let c = clip_of(t)?;
        let f = (c.cur + 1).min(c.total);
        goto(t, f, false).and_then(|_| undef(()))
    });
    method(m, "prevFrame", |t, _| {
        let c = clip_of(t)?;
        let f = c.cur.saturating_sub(1).max(1);
        goto(t, f, false).and_then(|_| undef(()))
    });
    method(m, "nextScene", |_, _| Ok(Val::UNDEF));
    method(m, "prevScene", |_, _| Ok(Val::UNDEF));
    method(m, "addFrameScript", |t, a| {
        let c = clip_of(t)?;
        let mut i = 0;
        while i + 1 < a.len() {
            let f = conv::to_int32(a[i])?;
            let func = a[i + 1];
            if f >= 0 {
                let f = f as usize;
                if c.scripts.len() <= f {
                    c.scripts.resize(f + 1, Val::UNDEF);
                }
                c.scripts[f] = if func.is_nullish() { Val::UNDEF } else { func };
                if c.script_pending && f + 1 == c.cur as usize && props::is_callable(c.scripts[f]) {
                    unsafe { (*std::ptr::addr_of_mut!(WAITING)).list.push(t.obj_ptr()) };
                }
            }
            i += 2;
        }
        Ok(Val::UNDEF)
    });
}

fn install_leaf_classes(c: &mut Classes) {
    let sh = define_class("flash.display", "Shape", c.display_object);
    c.shape = sh;
    unsafe { (*sh).alloc = Some(|_| alloc_with(DKind::Shape, false)) };
    getter(sh, "graphics", |t, _| graphics_of(t));

    let ms = define_class("flash.display", "MorphShape", c.display_object);
    c.morph_shape = ms;
    unsafe { (*ms).alloc = Some(|_| alloc_with(DKind::Morph, false)) };

    let st = define_class("flash.text", "StaticText", c.display_object);
    c.static_text = st;
    unsafe { (*st).alloc = Some(|_| alloc_with(DKind::StaticText, false)) };
    getter(st, "text", |t, _| {
        let id = dsp(t)?.symbol;
        ok_str(&id.map(super::text::static_text_string).unwrap_or_default())
    });

    let b = define_class("flash.display", "Bitmap", c.display_object);
    c.bitmap = b;
    unsafe {
        (*b).alloc = Some(|_| alloc_with(DKind::Bitmap { data: Val::NULL, smoothing: false, snapping: 0 }, false));
        (*b).native_ctor = Some(|t, a| {
            (cls().display_object_ctor())(t, a)?;
            let d = dsp(t)?;
            if let DKind::Bitmap { data, smoothing, snapping } = &mut d.kind {
                if !arg(a, 0).is_nullish() {
                    *data = arg(a, 0);
                }
                *snapping = super::misc::snapping_code(&arg_string(a, 1).unwrap_or_default());
                *smoothing = arg_bool(a, 2, false);
            }
            Ok(Val::UNDEF)
        });
    }
    accessor(
        b,
        "bitmapData",
        |t, _| match &dsp(t)?.kind {
            DKind::Bitmap { data, .. } => Ok(*data),
            _ => Ok(Val::NULL),
        },
        |t, a| {
            if let DKind::Bitmap { data, .. } = &mut dsp(t)?.kind {
                *data = if arg(a, 0).is_undef() { Val::NULL } else { arg(a, 0) };
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        b,
        "smoothing",
        |t, _| match &dsp(t)?.kind {
            DKind::Bitmap { smoothing, .. } => Ok(Val::bool(*smoothing)),
            _ => Ok(Val::FALSE),
        },
        |t, a| {
            if let DKind::Bitmap { smoothing, .. } = &mut dsp(t)?.kind {
                *smoothing = arg_bool(a, 0, false);
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        b,
        "pixelSnapping",
        |t, _| match &dsp(t)?.kind {
            DKind::Bitmap { snapping, .. } => ok_str(super::misc::snapping_name(*snapping)),
            _ => ok_str("auto"),
        },
        |t, a| {
            let s = arg_string(a, 0)?;
            if let DKind::Bitmap { snapping, .. } = &mut dsp(t)?.kind {
                *snapping = super::misc::snapping_code(&s);
            }
            Ok(Val::UNDEF)
        },
    );
}

fn install_stage(c: &mut Classes) {
    let s = define_class("flash.display", "Stage", c.container);
    c.stage = s;
    unsafe { (*s).alloc = Some(|_| alloc_with(DKind::Stage, false)) };
    // the stage keeps its size (the window scales it); setting a size, as
    // AIR allows, resizes the window
    accessor(s, "stageWidth", |_, _| Ok(Val::int(player().stage_w as i32)), |_, a| {
        player().window_size.0 = Some(conv::to_number(arg(a, 0))?);
        Ok(Val::UNDEF)
    });
    accessor(s, "stageHeight", |_, _| Ok(Val::int(player().stage_h as i32)), |_, a| {
        player().window_size.1 = Some(conv::to_number(arg(a, 0))?);
        Ok(Val::UNDEF)
    });
    getter(s, "fullScreenWidth", |_, _| Ok(Val::int(player().stage_w as i32)));
    getter(s, "fullScreenHeight", |_, _| Ok(Val::int(player().stage_h as i32)));
    accessor(s, "scaleMode", |_, _| Ok(player().scale_mode), |_, a| {
        player().scale_mode = conv::coerce_str(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(s, "align", |_, _| Ok(player().align), |_, a| {
        player().align = conv::coerce_str(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(s, "quality", |_, _| Ok(player().quality), |_, a| {
        let q = conv::to_rust_string(arg(a, 0))?.to_uppercase();
        player().quality = str_val(&q);
        Ok(Val::UNDEF)
    });
    accessor(s, "displayState", |_, _| Ok(player().display_state), |_, a| {
        player().display_state = conv::coerce_str(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(s, "frameRate", |_, _| Ok(Val::num(player().frame_rate)), |_, a| {
        let r = arg_num(a, 0, 30.0)?;
        player().frame_rate = r.clamp(0.01, 1000.0);
        Ok(Val::UNDEF)
    });
    accessor(s, "color", |_, _| Ok(Val::uint(player().background)), |_, a| {
        player().background = conv::to_uint32(arg(a, 0))? & 0xFFFFFF;
        Ok(Val::UNDEF)
    });
    accessor(
        s,
        "focus",
        |_, _| {
            let f = player().focus;
            Ok(if f.is_null() { Val::NULL } else { Val::obj(f) })
        },
        |_, a| {
            let v = arg(a, 0);
            player().focus = if v.is_nullish() { std::ptr::null_mut() } else { display_arg(v, "focus")? };
            Ok(Val::UNDEF)
        },
    );
    accessor(s, "stageFocusRect", |_, _| Ok(Val::TRUE), |_, _| Ok(Val::UNDEF));
    getter(s, "allowsFullScreen", |_, _| Ok(Val::TRUE));
    getter(s, "allowsFullScreenInteractive", |_, _| Ok(Val::TRUE));
    getter(s, "contentsScaleFactor", |_, _| Ok(Val::num(1.0)));
    method(s, "invalidate", |_, _| Ok(Val::UNDEF));
}

impl Classes {
    /// The DisplayObject native constructor (names unnamed instances).
    pub fn display_object_ctor(&self) -> NativeFn {
        unsafe { (*self.display_object).native_ctor.unwrap() }
    }
}

pub fn install(c: &mut Classes) {
    install_display_object(c);
    install_interactive(c);
    install_container(c);
    install_sprite_and_clip(c);
    install_leaf_classes(c);
    install_stage(c);
}
