//! flash.events: Event, MouseEvent, KeyboardEvent and EventDispatcher.

use super::*;
use crate::gc::Marker;
use crate::native_any;
use crate::props;

// ------------------------------------------------------------------ dispatcher payload

#[derive(Clone, Copy)]
pub struct Listener {
    pub ty: *mut Str,
    pub f: Val,
    pub capture: bool,
    pub priority: i32,
}

/// Payload of every EventDispatcher: listeners, and for display objects the
/// display state; `ext` holds class-specific data (sound channel, file...).
pub struct FlashData {
    pub listeners: Vec<Listener>,
    pub disp: Option<Box<super::display::Disp>>,
    pub ext: Option<Box<dyn NativeData>>,
}

impl NativeData for FlashData {
    fn trace(&self, m: &mut Marker) {
        for l in &self.listeners {
            m.str(l.ty);
            m.val(l.f);
        }
        if let Some(d) = &self.disp {
            d.trace(m);
        }
        if let Some(e) = &self.ext {
            e.trace(m);
        }
    }
    native_any!();
}

impl FlashData {
    pub fn new() -> FlashData {
        FlashData { listeners: Vec::new(), disp: None, ext: None }
    }
}

/// The dispatcher payload of an object. Objects live in the GC heap and are
/// reached through raw pointers everywhere in the runtime; this follows suit.
pub fn flash_data(o: &Obj) -> Option<&'static mut FlashData> {
    let o = o as *const Obj as *mut Obj;
    match unsafe { &mut (*o).kind } {
        ObjKind::Native(n) => {
            let p: *mut FlashData = n.as_any_mut().downcast_mut::<FlashData>()?;
            Some(unsafe { &mut *p })
        }
        _ => None,
    }
}

pub fn fd(this: Val) -> RF<&'static mut FlashData> {
    let o = this_obj(this)?;
    flash_data(o).ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not an EventDispatcher."))
}

pub fn ext<T: 'static>(this: Val) -> Option<&'static mut T> {
    let f = fd(this).ok()?;
    let e = f.ext.as_mut()?;
    let p = e.as_any_mut().downcast_mut::<T>()? as *mut T;
    Some(unsafe { &mut *p })
}

pub fn alloc_dispatcher(_: *mut ClassRt) -> ObjKind {
    ObjKind::Native(Box::new(FlashData::new()))
}

// ------------------------------------------------------------------ event payload

pub struct EventData {
    pub ty: *mut Str,
    pub bubbles: bool,
    pub cancelable: bool,
    pub target: Val,
    pub current_target: Val,
    pub phase: u8,
    pub stop: bool,
    pub stop_now: bool,
    pub prevented: bool,
    // MouseEvent / KeyboardEvent fields
    pub local_x: f64,
    pub local_y: f64,
    pub related: Val,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub button_down: bool,
    pub delta: i32,
    pub char_code: u32,
    pub key_code: u32,
    pub key_location: u32,
}

impl NativeData for EventData {
    fn trace(&self, m: &mut Marker) {
        m.str(self.ty);
        m.val(self.target);
        m.val(self.current_target);
        m.val(self.related);
    }
    native_any!();
}

impl EventData {
    pub fn new(ty: *mut Str) -> EventData {
        EventData {
            ty,
            bubbles: false,
            cancelable: false,
            target: Val::NULL,
            current_target: Val::NULL,
            phase: 2,
            stop: false,
            stop_now: false,
            prevented: false,
            local_x: 0.0,
            local_y: 0.0,
            related: Val::NULL,
            ctrl: false,
            alt: false,
            shift: false,
            button_down: false,
            delta: 0,
            char_code: 0,
            key_code: 0,
            key_location: 0,
        }
    }
}

pub fn ev(this: Val) -> RF<&'static mut EventData> {
    let o = this_obj(this)?;
    let p = o
        .native_mut::<EventData>()
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not an Event."))?
        as *mut EventData;
    Ok(unsafe { &mut *p })
}

fn alloc_event(_: *mut ClassRt) -> ObjKind {
    ObjKind::Native(Box::new(EventData::new(vm().names.empty)))
}

/// Create an event of class `c` (Event, MouseEvent...) without running AS code.
pub fn new_event(c: *mut ClassRt, ty: &str, bubbles: bool) -> (Val, &'static mut EventData) {
    let o = vm().alloc(c, alloc_event(c));
    let v = Val::obj(o);
    let e = ev(v).unwrap();
    e.ty = vm().intern(ty);
    e.bubbles = bubbles;
    (v, e)
}

// ------------------------------------------------------------------ dispatch

pub fn add_listener(target: Val, ty: *mut Str, f: Val, capture: bool, priority: i32) -> RF<()> {
    let d = fd(target)?;
    if d.listeners.iter().any(|l| l.ty == ty && l.capture == capture && crate::conv::strict_equals(l.f, f)) {
        return Ok(());
    }
    // sorted by priority (descending), then insertion order
    let pos = d.listeners.iter().position(|l| l.priority < priority).unwrap_or(d.listeners.len());
    d.listeners.insert(pos, Listener { ty, f, capture, priority });
    super::display::listener_added(target, ty);
    Ok(())
}

pub fn remove_listener(target: Val, ty: *mut Str, f: Val, capture: bool) -> RF<()> {
    let d = fd(target)?;
    if let Some(i) =
        d.listeners.iter().position(|l| l.ty == ty && l.capture == capture && crate::conv::strict_equals(l.f, f))
    {
        d.listeners.remove(i);
    }
    if !d.listeners.iter().any(|l| l.ty == ty) {
        super::display::listener_removed(target, ty);
    }
    Ok(())
}

pub fn has_listener(target: Val, ty: *mut Str) -> bool {
    fd(target).map(|d| d.listeners.iter().any(|l| l.ty == ty)).unwrap_or(false)
}

/// Run the listeners of one object for one phase.
fn invoke(obj: Val, evv: Val, capture_phase: bool) -> RF<()> {
    let e = ev(evv)?;
    let ty = e.ty;
    let list: Vec<Listener> = match fd(obj) {
        Ok(d) => d.listeners.iter().filter(|l| l.ty == ty && l.capture == capture_phase).copied().collect(),
        Err(_) => return Ok(()),
    };
    if list.is_empty() {
        return Ok(());
    }
    e.current_target = obj;
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *TRACE.get_or_init(|| std::env::var_os("GCCS_TRACE_EVENTS").is_some()) {
        let name = unsafe { (*ty).to_string_lossy() };
        if name != "enterFrame" && name != "exitFrame" && name != "frameConstructed" {
            let o = obj.as_obj().map(|o| o.class().full_name.to_string()).unwrap_or_default();
            eprintln!("[event] {name} on {o}: {} listener(s){}", list.len(), if capture_phase { " (capture)" } else { "" });
        }
    }
    for l in list {
        // removed during dispatch: Flash still skips it
        let still = fd(obj).map(|d| d.listeners.iter().any(|x| x.ty == ty && x.capture == l.capture && x.f.0 == l.f.0));
        if !still.unwrap_or(false) {
            continue;
        }
        props::call_value(l.f, Val::NULL, &[evv])?;
        if ev(evv)?.stop_now {
            break;
        }
    }
    Ok(())
}

/// Dispatch `evv` to `target`, through the display list when it is a
/// display object. Returns false if the default action was prevented.
pub fn dispatch(target: Val, mut evv: Val) -> RF<bool> {
    if !ev(evv)?.target.is_null() {
        evv = props::call_public(evv, "clone", &[])?;
    }
    let e = ev(evv)?;
    e.target = target;
    e.stop = false;
    e.stop_now = false;
    // ancestors, nearest first
    let mut path = Vec::new();
    if let Some(o) = target.as_obj() {
        if let Some(d) = flash_data(o).and_then(|f| f.disp.as_ref()) {
            let mut p = d.parent;
            while !p.is_null() {
                path.push(Val::obj(p));
                p = super::display::disp(unsafe { &mut *p }).parent;
            }
        }
    }
    // capture
    for &a in path.iter().rev() {
        ev(evv)?.phase = 1;
        invoke(a, evv, true)?;
        if ev(evv)?.stop {
            return finish(evv);
        }
    }
    ev(evv)?.phase = 2;
    invoke(target, evv, false)?;
    if ev(evv)?.stop {
        return finish(evv);
    }
    if ev(evv)?.bubbles {
        for &a in path.iter() {
            ev(evv)?.phase = 3;
            invoke(a, evv, false)?;
            if ev(evv)?.stop {
                break;
            }
        }
    }
    finish(evv)
}

fn finish(evv: Val) -> RF<bool> {
    let e = ev(evv)?;
    e.current_target = Val::NULL;
    Ok(!e.prevented)
}

/// Dispatch a plain, non-bubbling event of type `ty` to `target` if anything listens.
pub fn fire(target: Val, ty: &str) -> RF<()> {
    let t = vm().intern(ty);
    if !has_listener(target, t) {
        return Ok(());
    }
    let (v, _) = new_event(cls().event, ty, false);
    dispatch(target, v).map(|_| ())
}

// ------------------------------------------------------------------ classes

const EVENT_TYPES: &[(&str, &str)] = &[
    ("ACTIVATE", "activate"),
    ("ADDED", "added"),
    ("ADDED_TO_STAGE", "addedToStage"),
    ("CANCEL", "cancel"),
    ("CHANGE", "change"),
    ("CLOSE", "close"),
    ("COMPLETE", "complete"),
    ("DEACTIVATE", "deactivate"),
    ("ENTER_FRAME", "enterFrame"),
    ("EXIT_FRAME", "exitFrame"),
    ("EXITING", "exiting"),
    ("FRAME_CONSTRUCTED", "frameConstructed"),
    ("FULLSCREEN", "fullScreen"),
    ("ID3", "id3"),
    ("INIT", "init"),
    ("MOUSE_LEAVE", "mouseLeave"),
    ("OPEN", "open"),
    ("REMOVED", "removed"),
    ("REMOVED_FROM_STAGE", "removedFromStage"),
    ("RENDER", "render"),
    ("RESIZE", "resize"),
    ("SCROLL", "scroll"),
    ("SELECT", "select"),
    ("SOUND_COMPLETE", "soundComplete"),
    ("TAB_CHILDREN_CHANGE", "tabChildrenChange"),
    ("TAB_ENABLED_CHANGE", "tabEnabledChange"),
    ("TAB_INDEX_CHANGE", "tabIndexChange"),
    ("UNLOAD", "unload"),
];

const MOUSE_TYPES: &[(&str, &str)] = &[
    ("CLICK", "click"),
    ("CONTEXT_MENU", "contextMenu"),
    ("DOUBLE_CLICK", "doubleClick"),
    ("MIDDLE_CLICK", "middleClick"),
    ("MIDDLE_MOUSE_DOWN", "middleMouseDown"),
    ("MIDDLE_MOUSE_UP", "middleMouseUp"),
    ("MOUSE_DOWN", "mouseDown"),
    ("MOUSE_MOVE", "mouseMove"),
    ("MOUSE_OUT", "mouseOut"),
    ("MOUSE_OVER", "mouseOver"),
    ("MOUSE_UP", "mouseUp"),
    ("MOUSE_WHEEL", "mouseWheel"),
    ("RIGHT_CLICK", "rightClick"),
    ("RIGHT_MOUSE_DOWN", "rightMouseDown"),
    ("RIGHT_MOUSE_UP", "rightMouseUp"),
    ("ROLL_OUT", "rollOut"),
    ("ROLL_OVER", "rollOver"),
    ("RELEASE_OUTSIDE", "releaseOutside"),
];

fn type_name(e: &EventData) -> String {
    unsafe { (*e.ty).to_string_lossy() }
}

fn event_ctor(t: Val, a: &[Val]) -> R {
    let e = ev(t)?;
    e.ty = intern_val(arg(a, 0))?;
    e.bubbles = arg_bool(a, 1, false);
    e.cancelable = arg_bool(a, 2, false);
    Ok(Val::UNDEF)
}

fn class_short_name(v: Val) -> String {
    let o = v.as_obj().map(|o| o.class().full_name.clone()).unwrap_or_default();
    o.rsplit("::").next().unwrap_or("Event").to_string()
}

fn install_event(c: &mut Classes) {
    let e = define_class("flash.events", "Event", vm().core.object);
    c.event = e;
    unsafe {
        (*e).alloc = Some(alloc_event);
        (*e).native_ctor = Some(event_ctor);
    }
    sconsts(e, EVENT_TYPES);
    getter(e, "type", |t, _| Ok(Val::str(ev(t)?.ty)));
    getter(e, "bubbles", |t, _| Ok(Val::bool(ev(t)?.bubbles)));
    getter(e, "cancelable", |t, _| Ok(Val::bool(ev(t)?.cancelable)));
    getter(e, "target", |t, _| Ok(ev(t)?.target));
    getter(e, "currentTarget", |t, _| Ok(ev(t)?.current_target));
    getter(e, "eventPhase", |t, _| Ok(Val::uint(ev(t)?.phase as u32)));
    method(e, "stopPropagation", |t, _| {
        ev(t)?.stop = true;
        Ok(Val::UNDEF)
    });
    method(e, "stopImmediatePropagation", |t, _| {
        let e = ev(t)?;
        e.stop = true;
        e.stop_now = true;
        Ok(Val::UNDEF)
    });
    method(e, "preventDefault", |t, _| {
        let e = ev(t)?;
        if e.cancelable {
            e.prevented = true;
        }
        Ok(Val::UNDEF)
    });
    method(e, "isDefaultPrevented", |t, _| Ok(Val::bool(ev(t)?.prevented)));
    method(e, "clone", |t, _| {
        let src = ev(t)?;
        let c = this_obj(t)?.class;
        let o = vm().alloc(c, alloc_event(c));
        let v = Val::obj(o);
        let d = ev(v)?;
        d.ty = src.ty;
        d.bubbles = src.bubbles;
        d.cancelable = src.cancelable;
        d.local_x = src.local_x;
        d.local_y = src.local_y;
        d.related = src.related;
        d.ctrl = src.ctrl;
        d.alt = src.alt;
        d.shift = src.shift;
        d.button_down = src.button_down;
        d.delta = src.delta;
        d.char_code = src.char_code;
        d.key_code = src.key_code;
        d.key_location = src.key_location;
        Ok(v)
    });
    method(e, "toString", |t, _| {
        let e = ev(t)?;
        ok_str(&format!(
            "[{} type=\"{}\" bubbles={} cancelable={} eventPhase={}]",
            class_short_name(t),
            type_name(e),
            e.bubbles,
            e.cancelable,
            e.phase
        ))
    });
    method(e, "formatToString", |t, a| {
        let mut s = format!("[{}", arg_string(a, 0)?);
        for i in 1..a.len() {
            let n = arg_string(a, i)?;
            let v = props::get_public(t, vm().intern(&n))?;
            let vs = crate::conv::to_rust_string(v)?;
            if v.is_str() {
                s.push_str(&format!(" {n}=\"{vs}\""));
            } else {
                s.push_str(&format!(" {n}={vs}"));
            }
        }
        s.push(']');
        ok_str(&s)
    });

    // MouseEvent
    let m = define_class("flash.events", "MouseEvent", e);
    c.mouse_event = m;
    sconsts(m, MOUSE_TYPES);
    unsafe {
        (*m).native_ctor = Some(|t, a| {
            // type, bubbles=true, cancelable=false, localX, localY, relatedObject, ctrl, alt, shift, buttonDown, delta
            let e = ev(t)?;
            e.ty = intern_val(arg(a, 0))?;
            e.bubbles = arg_bool(a, 1, true);
            e.cancelable = arg_bool(a, 2, false);
            e.local_x = arg_num(a, 3, f64::NAN)?;
            e.local_y = arg_num(a, 4, f64::NAN)?;
            e.related = if a.len() > 5 { arg(a, 5) } else { Val::NULL };
            e.ctrl = arg_bool(a, 6, false);
            e.alt = arg_bool(a, 7, false);
            e.shift = arg_bool(a, 8, false);
            e.button_down = arg_bool(a, 9, false);
            e.delta = arg_int(a, 10, 0)?;
            Ok(Val::UNDEF)
        })
    };
    accessor(m, "localX", |t, _| Ok(Val::num(ev(t)?.local_x)), |t, a| {
        ev(t)?.local_x = arg_num(a, 0, 0.0)?;
        Ok(Val::UNDEF)
    });
    accessor(m, "localY", |t, _| Ok(Val::num(ev(t)?.local_y)), |t, a| {
        ev(t)?.local_y = arg_num(a, 0, 0.0)?;
        Ok(Val::UNDEF)
    });
    getter(m, "stageX", |t, _| {
        let e = ev(t)?;
        Ok(Val::num(super::display::local_to_stage(e.target, e.local_x, e.local_y).0))
    });
    getter(m, "stageY", |t, _| {
        let e = ev(t)?;
        Ok(Val::num(super::display::local_to_stage(e.target, e.local_x, e.local_y).1))
    });
    accessor(m, "relatedObject", |t, _| Ok(ev(t)?.related), |t, a| {
        ev(t)?.related = arg(a, 0);
        Ok(Val::UNDEF)
    });
    accessor(m, "ctrlKey", |t, _| Ok(Val::bool(ev(t)?.ctrl)), |t, a| {
        ev(t)?.ctrl = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(m, "altKey", |t, _| Ok(Val::bool(ev(t)?.alt)), |t, a| {
        ev(t)?.alt = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(m, "shiftKey", |t, _| Ok(Val::bool(ev(t)?.shift)), |t, a| {
        ev(t)?.shift = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(m, "buttonDown", |t, _| Ok(Val::bool(ev(t)?.button_down)), |t, a| {
        ev(t)?.button_down = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(m, "delta", |t, _| Ok(Val::int(ev(t)?.delta)), |t, a| {
        ev(t)?.delta = arg_int(a, 0, 0)?;
        Ok(Val::UNDEF)
    });
    method(m, "updateAfterEvent", |_, _| Ok(Val::UNDEF));
    method(m, "toString", |t, _| {
        let e = ev(t)?;
        ok_str(&format!(
            "[MouseEvent type=\"{}\" bubbles={} cancelable={} eventPhase={} localX={} localY={} ctrlKey={} altKey={} shiftKey={} buttonDown={} delta={}]",
            type_name(e), e.bubbles, e.cancelable, e.phase,
            crate::conv::number_to_string(e.local_x), crate::conv::number_to_string(e.local_y),
            e.ctrl, e.alt, e.shift, e.button_down, e.delta
        ))
    });

    // KeyboardEvent
    let k = define_class("flash.events", "KeyboardEvent", e);
    c.keyboard_event = k;
    sconsts(k, &[("KEY_DOWN", "keyDown"), ("KEY_UP", "keyUp")]);
    unsafe {
        (*k).native_ctor = Some(|t, a| {
            // type, bubbles=true, cancelable=false, charCode, keyCode, keyLocation, ctrl, alt, shift
            let e = ev(t)?;
            e.ty = intern_val(arg(a, 0))?;
            e.bubbles = arg_bool(a, 1, true);
            e.cancelable = arg_bool(a, 2, false);
            e.char_code = crate::conv::to_uint32(if a.len() > 3 { a[3] } else { Val::int(0) })?;
            e.key_code = crate::conv::to_uint32(if a.len() > 4 { a[4] } else { Val::int(0) })?;
            e.key_location = crate::conv::to_uint32(if a.len() > 5 { a[5] } else { Val::int(0) })?;
            e.ctrl = arg_bool(a, 6, false);
            e.alt = arg_bool(a, 7, false);
            e.shift = arg_bool(a, 8, false);
            Ok(Val::UNDEF)
        })
    };
    accessor(k, "charCode", |t, _| Ok(Val::uint(ev(t)?.char_code)), |t, a| {
        ev(t)?.char_code = crate::conv::to_uint32(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(k, "keyCode", |t, _| Ok(Val::uint(ev(t)?.key_code)), |t, a| {
        ev(t)?.key_code = crate::conv::to_uint32(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(k, "keyLocation", |t, _| Ok(Val::uint(ev(t)?.key_location)), |t, a| {
        ev(t)?.key_location = crate::conv::to_uint32(arg(a, 0))?;
        Ok(Val::UNDEF)
    });
    accessor(k, "ctrlKey", |t, _| Ok(Val::bool(ev(t)?.ctrl)), |t, a| {
        ev(t)?.ctrl = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(k, "altKey", |t, _| Ok(Val::bool(ev(t)?.alt)), |t, a| {
        ev(t)?.alt = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    accessor(k, "shiftKey", |t, _| Ok(Val::bool(ev(t)?.shift)), |t, a| {
        ev(t)?.shift = arg_bool(a, 0, false);
        Ok(Val::UNDEF)
    });
    method(k, "updateAfterEvent", |_, _| Ok(Val::UNDEF));

    // TimerEvent and other simple event classes the game might name
    let te = define_class("flash.events", "TimerEvent", e);
    sconsts(te, &[("TIMER", "timer"), ("TIMER_COMPLETE", "timerComplete")]);
    method(te, "updateAfterEvent", |_, _| Ok(Val::UNDEF));
    let fe = define_class("flash.events", "FocusEvent", e);
    sconsts(
        fe,
        &[
            ("FOCUS_IN", "focusIn"),
            ("FOCUS_OUT", "focusOut"),
            ("KEY_FOCUS_CHANGE", "keyFocusChange"),
            ("MOUSE_FOCUS_CHANGE", "mouseFocusChange"),
        ],
    );
    let ie = define_class("flash.events", "IOErrorEvent", e);
    sconsts(ie, &[("IO_ERROR", "ioError")]);
}

fn listener_args(a: &[Val]) -> RF<(*mut Str, Val, bool)> {
    let ty = intern_val(arg(a, 0))?;
    let f = arg(a, 1);
    if !props::is_callable(f) {
        return Err(throw_error(ErrKind::Type, "Error #2007: Parameter listener must be non-null."));
    }
    Ok((ty, f, arg_bool(a, 2, false)))
}

fn install_dispatcher(c: &mut Classes) {
    let d = define_class("flash.events", "EventDispatcher", vm().core.object);
    c.event_dispatcher = d;
    unsafe { (*d).alloc = Some(alloc_dispatcher) };
    method(d, "addEventListener", |t, a| {
        let (ty, f, cap) = listener_args(a)?;
        add_listener(t, ty, f, cap, arg_int(a, 3, 0)?)?;
        Ok(Val::UNDEF)
    });
    method(d, "removeEventListener", |t, a| {
        let (ty, f, cap) = listener_args(a)?;
        remove_listener(t, ty, f, cap)?;
        Ok(Val::UNDEF)
    });
    method(d, "hasEventListener", |t, a| Ok(Val::bool(has_listener(t, intern_val(arg(a, 0))?))));
    method(d, "willTrigger", |t, a| {
        let ty = intern_val(arg(a, 0))?;
        let mut v = t;
        loop {
            if has_listener(v, ty) {
                return Ok(Val::TRUE);
            }
            let p = v
                .as_obj()
                .and_then(|o| flash_data(o))
                .and_then(|f| f.disp.as_ref())
                .map(|d| d.parent)
                .unwrap_or(std::ptr::null_mut());
            if p.is_null() {
                return Ok(Val::FALSE);
            }
            v = Val::obj(p);
        }
    });
    method(d, "dispatchEvent", |t, a| {
        let e = arg(a, 0);
        if e.is_nullish() {
            return Err(null_arg("event"));
        }
        Ok(Val::bool(dispatch(t, e)?))
    });
    method(d, "toString", |t, _| ok_str(&format!("[object {}]", class_short_name(t))));
}

pub fn install(c: &mut Classes) {
    install_event(c);
    install_dispatcher(c);
}
