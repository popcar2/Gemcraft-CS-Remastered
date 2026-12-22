//! Mouse and keyboard input: finds the object under the pointer and sends
//! Flash's events in Flash's order. Input is queued as it arrives and
//! handled at the start of the next frame, before enterFrame.

use super::display::{concat_matrix, disp, is_on_stage, player, report, self_hit, DKind};
use super::events::{dispatch, new_event};
use super::*;
use crate::gc::Marker;

/// GCCS_TRACE_INPUT=1 prints every mouse event and its target, and every key.
fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("GCCS_TRACE_INPUT").is_some())
}

/// One input event, with positions in stage coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    Move(f64, f64),
    /// button 0 left, 1 right, 2 middle
    Down(f64, f64, u8),
    Up(f64, f64, u8),
    Wheel(f64, f64, i32),
    Key { down: bool, code: u32, char_code: u32 },
    /// the pointer left the window
    Leave,
    Mods { ctrl: bool, alt: bool, shift: bool },
}

/// Pointer and keyboard state between events (GC roots: see `trace`).
pub struct InputState {
    queue: Vec<Input>,
    /// the object under the pointer
    over: *mut Obj,
    /// where the left button went down
    pressed: *mut Obj,
    right_pressed: *mut Obj,
    middle_pressed: *mut Obj,
    button_down: bool,
    /// last click: its target and time, for double clicks
    last_click: (*mut Obj, f64),
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl Default for InputState {
    fn default() -> Self {
        let n = std::ptr::null_mut();
        InputState {
            queue: Vec::new(),
            over: n,
            pressed: n,
            right_pressed: n,
            middle_pressed: n,
            button_down: false,
            last_click: (n, f64::NEG_INFINITY),
            ctrl: false,
            alt: false,
            shift: false,
        }
    }
}

impl InputState {
    pub fn trace(&self, m: &mut Marker) {
        for o in [self.over, self.pressed, self.right_pressed, self.middle_pressed, self.last_click.0] {
            m.obj(o);
        }
    }
}

fn state() -> &'static mut InputState {
    &mut player().input
}

/// Queue an input event for the next frame.
pub fn push(i: Input) {
    state().queue.push(i);
}

/// Handle the queued input. Called at the start of a frame.
pub fn process() {
    let q = std::mem::take(&mut state().queue);
    for i in q {
        handle(i);
    }
}

// ------------------------------------------------------------------ picking

enum Hit {
    Miss,
    /// this interactive object takes the event
    Target(*mut Obj),
    /// something was hit that cannot take events itself (a shape, or an
    /// object with mouseEnabled = false): the nearest mouse-enabled
    /// ancestor takes it, unless another child of that ancestor is hit
    Up,
}

fn interactive(k: &DKind) -> bool {
    matches!(k, DKind::Container | DKind::Text(_) | DKind::Stage)
}

/// The timeline mask layer covering child `i`, if any.
fn clip_mask(kids: &[*mut Obj], i: usize) -> Option<*mut Obj> {
    let depth = disp(unsafe { &*kids[i] }).depth;
    kids[..i].iter().rev().copied().find(|&m| {
        let md = disp(unsafe { &*m });
        md.clip_depth > 0 && md.depth < depth && depth <= md.clip_depth as i32
    })
}

/// Picking follows Flash (as Ruffle models it): within a container the
/// interactive children are tried first, top to bottom, and only then the
/// shapes and bitmaps, so a decorative frame drawn over a list of buttons
/// does not swallow their clicks. A hit on a shape, or on an object with
/// mouseEnabled = false, counts for the container only if nothing else in
/// it is hit.
fn pick_in(o: *mut Obj, x: f64, y: f64, depth: u32) -> Hit {
    let ob = unsafe { &*o };
    let d = disp(ob);
    if !d.visible || d.is_mask || depth > 256 {
        return Hit::Miss;
    }
    let local = || concat_matrix(ob).invert().apply(x, y);
    if let Some((_, _, w, h)) = d.scroll_rect {
        let (lx, ly) = local();
        if lx < 0.0 || ly < 0.0 || lx >= w || ly >= h {
            return Hit::Miss;
        }
    }
    if !d.mask.is_null() && !super::display::hit_shape(unsafe { &*d.mask }, x, y) {
        return Hit::Miss;
    }
    let inter = interactive(&d.kind);
    // a hit on this object itself
    let me = if inter && d.mouse_enabled { Hit::Target(o) } else { Hit::Up };
    if !inter {
        let (lx, ly) = local();
        return if self_hit(ob, lx, ly) { Hit::Up } else { Hit::Miss };
    }
    if !d.hit_area.is_null() {
        return if super::display::hit_shape(unsafe { &*d.hit_area }, x, y) { me } else { Hit::Miss };
    }
    let kids = &d.children;
    let mut up = false;
    for pass_inter in [true, false] {
        for i in (0..kids.len()).rev() {
            let c = kids[i];
            let cd = disp(unsafe { &*c });
            if cd.clip_depth > 0 || interactive(&cd.kind) != pass_inter {
                continue;
            }
            if let Some(m) = clip_mask(kids, i) {
                if !super::display::hit_shape(unsafe { &*m }, x, y) {
                    continue;
                }
            }
            match pick_in(c, x, y, depth + 1) {
                Hit::Miss => {}
                Hit::Up => up = true,
                // mouseChildren = false: this object takes its children's
                // events (or passes them up when it is not mouse-enabled)
                Hit::Target(t) => return if d.mouse_children { Hit::Target(t) } else { me },
            }
        }
    }
    if up {
        return me;
    }
    let (lx, ly) = local();
    if self_hit(ob, lx, ly) {
        me
    } else {
        Hit::Miss
    }
}

/// The object that takes mouse events at a stage point: the stage itself
/// when nothing else does.
pub fn pick(x: f64, y: f64) -> *mut Obj {
    let stage = player().stage;
    match pick_in(stage, x, y, 0) {
        Hit::Target(t) => t,
        _ => stage,
    }
}

// ------------------------------------------------------------------ events

fn alive(o: *mut Obj) -> bool {
    !o.is_null() && is_on_stage(o)
}

fn mouse_event(ty: &str, target: *mut Obj, bubbles: bool, related: *mut Obj, delta: i32) {
    if trace_on() && ty != "mouseMove" {
        let path: Vec<String> = chain(target)
            .iter()
            .rev()
            .map(|&o| {
                let n = crate::conv::to_rust_string(disp(unsafe { &*o }).name).unwrap_or_default();
                format!("{n}[{}]", unsafe { &*o }.class().full_name)
            })
            .collect();
        let s = state();
        let mods = [(s.ctrl, " +ctrl"), (s.alt, " +alt"), (s.shift, " +shift")];
        let mods: String = mods.iter().filter(|m| m.0).map(|m| m.1).collect();
        eprintln!("[input] {ty}{mods} -> {}", path.join(" / "));
    }
    let s = state();
    let (x, y) = (player().mouse_x, player().mouse_y);
    let (e, d) = new_event(cls().mouse_event, ty, bubbles);
    let (lx, ly) = concat_matrix(unsafe { &*target }).invert().apply(x, y);
    d.local_x = lx;
    d.local_y = ly;
    d.related = if related.is_null() { Val::NULL } else { Val::obj(related) };
    d.button_down = s.button_down;
    d.ctrl = s.ctrl;
    d.alt = s.alt;
    d.shift = s.shift;
    d.delta = delta;
    report(dispatch(Val::obj(target), e).map(|_| ()), ty);
}

/// `o` and its ancestors, nearest first.
fn chain(o: *mut Obj) -> Vec<*mut Obj> {
    let mut v = Vec::new();
    let mut p = o;
    while !p.is_null() {
        v.push(p);
        p = disp(unsafe { &*p }).parent;
    }
    v
}

/// Move the pointer's target to `new`: mouseOut, rollOut, rollOver,
/// mouseOver, in Flash's order.
fn set_over(new: *mut Obj) {
    let old = state().over;
    if old == new {
        return;
    }
    let old_chain = if alive(old) { chain(old) } else { Vec::new() };
    let new_chain = if new.is_null() { Vec::new() } else { chain(new) };
    state().over = new;
    if !old_chain.is_empty() {
        mouse_event("mouseOut", old, true, new, 0);
        for &o in &old_chain {
            if !new_chain.contains(&o) && alive(o) {
                mouse_event("rollOut", o, false, new, 0);
            }
        }
    }
    if !new_chain.is_empty() {
        for &o in new_chain.iter().rev() {
            if !old_chain.contains(&o) && alive(o) {
                mouse_event("rollOver", o, false, old, 0);
            }
        }
        if alive(new) {
            mouse_event("mouseOver", new, true, old, 0);
        }
    }
}

fn move_to(x: f64, y: f64) -> *mut Obj {
    let p = player();
    p.mouse_x = x;
    p.mouse_y = y;
    let t = pick(x, y);
    set_over(t);
    t
}

/// Milliseconds between the clicks of a double click.
const DOUBLE_CLICK_MS: f64 = 500.0;

fn handle(i: Input) {
    match i {
        Input::Move(x, y) => {
            let moved = (x, y) != (player().mouse_x, player().mouse_y);
            let t = move_to(x, y);
            if moved {
                mouse_event("mouseMove", t, true, std::ptr::null_mut(), 0);
            }
        }
        Input::Down(x, y, b) => {
            let t = move_to(x, y);
            match b {
                0 => {
                    state().button_down = true;
                    state().pressed = t;
                    focus_on_press(t);
                    mouse_event("mouseDown", t, true, std::ptr::null_mut(), 0);
                }
                1 => {
                    state().right_pressed = t;
                    mouse_event("rightMouseDown", t, true, std::ptr::null_mut(), 0);
                }
                _ => {
                    state().middle_pressed = t;
                    mouse_event("middleMouseDown", t, true, std::ptr::null_mut(), 0);
                }
            }
        }
        Input::Up(x, y, b) => {
            let t = move_to(x, y);
            match b {
                0 => {
                    state().button_down = false;
                    let pressed = std::mem::replace(&mut state().pressed, std::ptr::null_mut());
                    mouse_event("mouseUp", t, true, std::ptr::null_mut(), 0);
                    if pressed == t {
                        let now = crate::vm::now_ms();
                        let (last, at) = state().last_click;
                        let double = last == t && now - at <= DOUBLE_CLICK_MS && disp(unsafe { &*t }).double_click;
                        if double {
                            state().last_click = (std::ptr::null_mut(), f64::NEG_INFINITY);
                            mouse_event("doubleClick", t, true, std::ptr::null_mut(), 0);
                        } else {
                            state().last_click = (t, now);
                            mouse_event("click", t, true, std::ptr::null_mut(), 0);
                        }
                    } else if alive(pressed) {
                        mouse_event("releaseOutside", pressed, true, std::ptr::null_mut(), 0);
                    }
                }
                1 => {
                    let pressed = std::mem::replace(&mut state().right_pressed, std::ptr::null_mut());
                    mouse_event("rightMouseUp", t, true, std::ptr::null_mut(), 0);
                    if pressed == t {
                        mouse_event("rightClick", t, true, std::ptr::null_mut(), 0);
                    }
                }
                _ => {
                    let pressed = std::mem::replace(&mut state().middle_pressed, std::ptr::null_mut());
                    mouse_event("middleMouseUp", t, true, std::ptr::null_mut(), 0);
                    if pressed == t {
                        mouse_event("middleClick", t, true, std::ptr::null_mut(), 0);
                    }
                }
            }
        }
        Input::Wheel(x, y, delta) => {
            let t = move_to(x, y);
            mouse_event("mouseWheel", t, true, std::ptr::null_mut(), delta);
        }
        Input::Leave => {
            set_over(std::ptr::null_mut());
            let stage = player().stage;
            let (e, _) = new_event(cls().event, "mouseLeave", false);
            report(dispatch(Val::obj(stage), e).map(|_| ()), "mouseLeave");
        }
        Input::Mods { ctrl, alt, shift } => {
            let s = state();
            (s.ctrl, s.alt, s.shift) = (ctrl, alt, shift);
        }
        Input::Key { down, code, char_code } => {
            let p = player();
            let target = if alive(p.focus) { p.focus } else { p.stage };
            let ty = if down { "keyDown" } else { "keyUp" };
            if trace_on() {
                eprintln!("[input] {ty} {code}");
            }
            let (e, d) = new_event(cls().keyboard_event, ty, true);
            d.key_code = code;
            d.char_code = char_code;
            let s = state();
            (d.ctrl, d.alt, d.shift) = (s.ctrl, s.alt, s.shift);
            report(dispatch(Val::obj(target), e).map(|_| ()), ty);
            if down {
                super::text::key_typed(target, code, char_code);
            }
        }
    }
}

/// A press on an input text field gives it the focus; a press elsewhere
/// takes the focus away from one.
fn focus_on_press(t: *mut Obj) {
    let p = player();
    let editable = |o: *mut Obj| !o.is_null() && matches!(&disp(unsafe { &*o }).kind, DKind::Text(td) if td.input);
    if editable(t) {
        p.focus = t;
    } else if editable(p.focus) {
        p.focus = std::ptr::null_mut();
    }
}
