//! The Flash Player and AIR API (flash.*, air.*), and the Steam extension.
//!
//! Small value classes (Point, Rectangle, Matrix, TextFormat, filters...) keep
//! their fields in instance slots, so translated code reads them directly.
//! Event dispatchers and display objects carry a [`FlashData`] payload.

pub mod air;
pub mod bitmapdata;
pub mod bitmapops;
pub mod display;
pub mod events;
pub mod filters;
pub mod geom;
pub mod graphics;
pub mod input;
pub mod media;
pub mod misc;
pub mod steam;
pub mod system;
pub mod text;

use crate::builtins::*;
use crate::conv;
use crate::errors::{throw_error, ErrKind};
use crate::gc::{Str, Val};
use crate::object::*;
use crate::vm::vm;

pub use crate::conv::RF;

// ------------------------------------------------------------------ classes

/// Every Flash class the runtime refers to from native code.
#[derive(Clone, Copy)]
pub struct Classes {
    pub point: *mut ClassRt,
    pub rectangle: *mut ClassRt,
    pub matrix: *mut ClassRt,
    pub color_transform: *mut ClassRt,
    pub transform: *mut ClassRt,
    pub event: *mut ClassRt,
    pub mouse_event: *mut ClassRt,
    pub keyboard_event: *mut ClassRt,
    pub event_dispatcher: *mut ClassRt,
    pub display_object: *mut ClassRt,
    pub interactive_object: *mut ClassRt,
    pub container: *mut ClassRt,
    pub sprite: *mut ClassRt,
    pub movie_clip: *mut ClassRt,
    pub shape: *mut ClassRt,
    pub morph_shape: *mut ClassRt,
    pub bitmap: *mut ClassRt,
    pub stage: *mut ClassRt,
    pub graphics: *mut ClassRt,
    pub bitmap_data: *mut ClassRt,
    pub text_field: *mut ClassRt,
    pub static_text: *mut ClassRt,
    pub text_format: *mut ClassRt,
    pub sound: *mut ClassRt,
    pub sound_channel: *mut ClassRt,
    pub sound_transform: *mut ClassRt,
    pub file: *mut ClassRt,
    pub native_application: *mut ClassRt,
}

static mut CLASSES: Option<Classes> = None;

pub fn cls() -> &'static Classes {
    unsafe { (*std::ptr::addr_of!(CLASSES)).as_ref().expect("flash classes not installed") }
}

pub fn install() {
    let null = std::ptr::null_mut();
    let mut c = Classes {
        point: null,
        rectangle: null,
        matrix: null,
        color_transform: null,
        transform: null,
        event: null,
        mouse_event: null,
        keyboard_event: null,
        event_dispatcher: null,
        display_object: null,
        interactive_object: null,
        container: null,
        sprite: null,
        movie_clip: null,
        shape: null,
        morph_shape: null,
        bitmap: null,
        stage: null,
        graphics: null,
        bitmap_data: null,
        text_field: null,
        static_text: null,
        text_format: null,
        sound: null,
        sound_channel: null,
        sound_transform: null,
        file: null,
        native_application: null,
    };
    geom::install(&mut c);
    events::install(&mut c);
    filters::install(&mut c);
    bitmapdata::install(&mut c);
    graphics::install(&mut c);
    text::install_format(&mut c);
    display::install(&mut c);
    text::install(&mut c);
    media::install(&mut c);
    air::install(&mut c);
    steam::install(&mut c);
    misc::install(&mut c);
    unsafe { *std::ptr::addr_of_mut!(CLASSES) = Some(c) };
    vm().root_hooks.push(display::trace_roots);
}

// ------------------------------------------------------------------ helpers

/// Declare a public instance variable stored in a slot; returns its index.
pub fn field(c: *mut ClassRt, name: &str, default: Val, kind: u8) -> u32 {
    let n = vm().intern(name);
    unsafe {
        let idx = (*c).itraits.add_slot(default, kind);
        (*c).itraits.set(n, NS_PUBLIC, Binding::Slot { idx, kind, cnst: false });
        idx
    }
}

pub fn sconst_num(c: *mut ClassRt, name: &str, v: f64) {
    sconst(c, name, Val::num(v));
}

pub fn sconst_int(c: *mut ClassRt, name: &str, v: i32) {
    sconst(c, name, Val::int(v));
}

/// Many static string constants at once.
pub fn sconsts(c: *mut ClassRt, list: &[(&str, &str)]) {
    for (n, v) in list {
        sconst_str(c, n, v);
    }
}

/// A class holding only string constants (BlendMode, StageAlign...).
pub fn enum_class(pkg: &str, name: &str, list: &[(&str, &str)]) -> *mut ClassRt {
    let c = define_class(pkg, name, vm().core.object);
    sconsts(c, list);
    c
}

pub fn new_obj(c: *mut ClassRt) -> &'static mut Obj {
    let kind = match unsafe { (*c).alloc } {
        Some(a) => a(c),
        None => ObjKind::Plain,
    };
    unsafe { &mut *vm().alloc(c, kind) }
}

pub fn this_obj(this: Val) -> RF<&'static mut Obj> {
    this.as_obj().ok_or_else(|| throw_error(ErrKind::Type, "Error #1009: Cannot access a property or method of a null object reference."))
}

/// Number in slot `i` (slots typed Number always hold doubles).
#[inline]
pub fn snum(o: &Obj, i: u32) -> f64 {
    o.slots[i as usize].numv()
}

#[inline]
pub fn set_snum(o: &mut Obj, i: u32, v: f64) {
    o.slots[i as usize] = Val::num(v);
}

pub fn null_arg(name: &str) -> Thrown {
    throw_error(ErrKind::Type, &format!("Error #2007: Parameter {name} must be non-null."))
}

pub fn not_implemented(what: &str) {
    vm().note_missing(what.to_string());
}

/// Interned string for a value (event types, names compared by pointer).
pub fn intern_val(v: Val) -> RF<*mut Str> {
    let s = conv::to_str(v)?;
    Ok(vm().intern_ptr(s))
}

pub fn str_val(s: &str) -> Val {
    vm().str_val(s)
}
