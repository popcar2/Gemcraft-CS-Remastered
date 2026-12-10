//! Small Flash classes: string-constant enums, FrameLabel, Keyboard, Mouse,
//! MouseCursorData, ContextMenu, System, URLRequest and navigateToURL.

use rustc_hash::FxHashMap;

use super::*;
use crate::gc::Marker;

const BLEND: [&str; 14] = [
    "normal",
    "layer",
    "multiply",
    "screen",
    "lighten",
    "darken",
    "difference",
    "add",
    "subtract",
    "invert",
    "alpha",
    "erase",
    "overlay",
    "hardlight",
];

pub fn blend_name(code: u8) -> &'static str {
    BLEND.get(code as usize).copied().unwrap_or("normal")
}

pub fn blend_code(s: &str) -> Option<u8> {
    if s == "shader" {
        return Some(0);
    }
    BLEND.iter().position(|b| *b == s).map(|i| i as u8)
}

pub fn snapping_code(s: &str) -> u8 {
    match s {
        "never" => 1,
        "always" => 2,
        _ => 0,
    }
}

pub fn snapping_name(c: u8) -> &'static str {
    match c {
        1 => "never",
        2 => "always",
        _ => "auto",
    }
}

static mut FRAME_LABEL: *mut ClassRt = std::ptr::null_mut();

pub fn new_frame_label(name: &str, frame: u16) -> Val {
    let o = new_obj(unsafe { FRAME_LABEL });
    o.slots[0] = str_val(name);
    o.slots[1] = Val::int(frame as i32);
    Val::obj(o)
}

// ------------------------------------------------------------------ mouse

pub struct MouseState {
    pub hidden: bool,
    pub cursor: String,
    pub registered: FxHashMap<String, Val>,
}

static mut MOUSE: Option<MouseState> = None;

pub fn mouse() -> &'static mut MouseState {
    unsafe {
        (*std::ptr::addr_of_mut!(MOUSE)).get_or_insert_with(|| MouseState {
            hidden: false,
            cursor: "auto".into(),
            registered: FxHashMap::default(),
        })
    }
}

fn trace_mouse(m: &mut Marker) {
    for v in mouse().registered.values() {
        m.val(*v);
    }
}

const KEYS: &[(&str, i32)] = &[
    ("BACKSPACE", 8),
    ("TAB", 9),
    ("ENTER", 13),
    ("COMMAND", 15),
    ("SHIFT", 16),
    ("CONTROL", 17),
    ("ALTERNATE", 18),
    ("CAPS_LOCK", 20),
    ("ESCAPE", 27),
    ("SPACE", 32),
    ("PAGE_UP", 33),
    ("PAGE_DOWN", 34),
    ("END", 35),
    ("HOME", 36),
    ("LEFT", 37),
    ("UP", 38),
    ("RIGHT", 39),
    ("DOWN", 40),
    ("INSERT", 45),
    ("DELETE", 46),
    ("NUMPAD_MULTIPLY", 106),
    ("NUMPAD_ADD", 107),
    ("NUMPAD_ENTER", 108),
    ("NUMPAD_SUBTRACT", 109),
    ("NUMPAD_DECIMAL", 110),
    ("NUMPAD_DIVIDE", 111),
    ("SEMICOLON", 186),
    ("EQUAL", 187),
    ("COMMA", 188),
    ("MINUS", 189),
    ("PERIOD", 190),
    ("SLASH", 191),
    ("BACKQUOTE", 192),
    ("LEFTBRACKET", 219),
    ("BACKSLASH", 220),
    ("RIGHTBRACKET", 221),
    ("QUOTE", 222),
];

fn install_ui() {
    let k = define_class("flash.ui", "Keyboard", vm().core.object);
    for (n, v) in KEYS {
        sconst_int(k, n, *v);
    }
    for i in 0..10 {
        sconst_int(k, &format!("NUMBER_{i}"), 48 + i);
        sconst_int(k, &format!("NUMPAD_{i}"), 96 + i);
    }
    for (i, ch) in ('A'..='Z').enumerate() {
        sconst_int(k, &ch.to_string(), 65 + i as i32);
    }
    for i in 1..=15 {
        sconst_int(k, &format!("F{i}"), 111 + i);
    }
    sgetter(k, "capsLock", |_, _| Ok(Val::FALSE));
    sgetter(k, "numLock", |_, _| Ok(Val::FALSE));
    smethod(k, "isAccessible", |_, _| Ok(Val::FALSE));

    let m = define_class("flash.ui", "Mouse", vm().core.object);
    smethod(m, "hide", |_, _| {
        mouse().hidden = true;
        Ok(Val::UNDEF)
    });
    smethod(m, "show", |_, _| {
        mouse().hidden = false;
        Ok(Val::UNDEF)
    });
    saccessor(m, "cursor", |_, _| ok_str(&mouse().cursor.clone()), |_, a| {
        mouse().cursor = arg_string(a, 0)?;
        Ok(Val::UNDEF)
    });
    smethod(m, "registerCursor", |_, a| {
        let name = arg_string(a, 0)?;
        mouse().registered.insert(name, arg(a, 1));
        Ok(Val::UNDEF)
    });
    smethod(m, "unregisterCursor", |_, a| {
        let name = arg_string(a, 0)?;
        let ms = mouse();
        ms.registered.remove(&name);
        if ms.cursor == name {
            ms.cursor = "auto".into();
        }
        Ok(Val::UNDEF)
    });
    sgetter(m, "supportsCursor", |_, _| Ok(Val::TRUE));
    sgetter(m, "supportsNativeCursor", |_, _| Ok(Val::TRUE));
    vm().root_hooks.push(trace_mouse);

    enum_class(
        "flash.ui",
        "MouseCursor",
        &[("ARROW", "arrow"), ("AUTO", "auto"), ("BUTTON", "button"), ("HAND", "hand"), ("IBEAM", "ibeam")],
    );

    let cd = define_class("flash.ui", "MouseCursorData", vm().core.object);
    field(cd, "data", Val::NULL, abi::K_ANY);
    field(cd, "hotSpot", Val::NULL, abi::K_ANY);
    field(cd, "frameRate", Val::num(0.0), abi::K_NUMBER);
    unsafe {
        (*cd).native_ctor = Some(|t, _| {
            this_obj(t)?.slots[1] = super::geom::new_point(0.0, 0.0);
            Ok(Val::UNDEF)
        })
    };

    let cm = define_class("flash.ui", "ContextMenu", vm().core.object);
    unsafe { (*cm).sealed = false };
    method(cm, "hideBuiltInItems", |_, _| Ok(Val::UNDEF));
    getter(cm, "customItems", |_, _| Ok(Val::obj(vm().new_array(Vec::new()))));
    getter(cm, "builtInItems", |_, _| Ok(Val::obj(vm().new_object())));
    let cmi = define_class("flash.ui", "ContextMenuItem", vm().core.object);
    unsafe { (*cmi).sealed = false };
}

fn install_system() {
    let s = define_class("flash.system", "System", vm().core.object);
    let mem: NativeFn = |_, _| Ok(Val::num((vm().heap.objects.len() * 96 + vm().heap.strings.len() * 48) as f64));
    sgetter(s, "totalMemory", mem);
    sgetter(s, "totalMemoryNumber", mem);
    sgetter(s, "privateMemory", mem);
    sgetter(s, "freeMemory", |_, _| Ok(Val::num(0.0)));
    smethod(s, "gc", |_, _| Ok(Val::UNDEF));
    smethod(s, "pauseForGCIfCollectionImminent", |_, _| Ok(Val::UNDEF));
    smethod(s, "setClipboard", |_, _| {
        not_implemented("System.setClipboard");
        Ok(Val::UNDEF)
    });
    smethod(s, "exit", |_, a| {
        super::display::player().exit_requested = Some(arg_int(a, 0, 0)?);
        Ok(Val::UNDEF)
    });
    saccessor(s, "useCodePage", |_, _| Ok(Val::FALSE), |_, _| Ok(Val::UNDEF));

    let cap = define_class("flash.system", "Capabilities", vm().core.object);
    sgetter(cap, "os", |_, _| ok_str(if cfg!(windows) { "Windows 10" } else { "Linux" }));
    sgetter(cap, "version", |_, _| ok_str(if cfg!(windows) { "WIN 32,0,0,0" } else { "LNX 32,0,0,0" }));
    sgetter(cap, "playerType", |_, _| ok_str("Desktop"));
    sgetter(cap, "language", |_, _| ok_str("en"));
    sgetter(cap, "screenResolutionX", |_, _| Ok(Val::int(1920)));
    sgetter(cap, "screenResolutionY", |_, _| Ok(Val::int(1080)));
    sgetter(cap, "screenDPI", |_, _| Ok(Val::num(96.0)));
    sgetter(cap, "isDebugger", |_, _| Ok(Val::FALSE));
    sgetter(cap, "manufacturer", |_, _| ok_str("Adobe Windows"));
    sgetter(cap, "cpuArchitecture", |_, _| ok_str("x86"));
    sgetter(cap, "supports64BitProcesses", |_, _| Ok(Val::TRUE));
    sgetter(cap, "hasAudio", |_, _| Ok(Val::TRUE));
}

fn install_net() {
    let r = define_class("flash.net", "URLRequest", vm().core.object);
    field(r, "url", Val::NULL, abi::K_ANY);
    field(r, "method", Val::NULL, abi::K_ANY);
    field(r, "data", Val::NULL, abi::K_ANY);
    field(r, "contentType", Val::NULL, abi::K_ANY);
    unsafe {
        (*r).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            o.slots[0] = if arg(a, 0).is_nullish() { Val::NULL } else { conv::coerce_str(arg(a, 0))? };
            o.slots[1] = str_val("GET");
            Ok(Val::UNDEF)
        })
    };
    global_function("flash.net", "navigateToURL", |_, a| {
        let req = arg(a, 0);
        if req.is_nullish() {
            return Err(null_arg("request"));
        }
        let url = crate::props::get_public(req, vm().intern("url"))?;
        let url = conv::to_rust_string(url)?;
        super::system::open_url(&url);
        Ok(Val::UNDEF)
    });
}

pub fn install(_c: &mut Classes) {
    enum_class(
        "flash.display",
        "BlendMode",
        &[
            ("ADD", "add"),
            ("ALPHA", "alpha"),
            ("DARKEN", "darken"),
            ("DIFFERENCE", "difference"),
            ("ERASE", "erase"),
            ("HARDLIGHT", "hardlight"),
            ("INVERT", "invert"),
            ("LAYER", "layer"),
            ("LIGHTEN", "lighten"),
            ("MULTIPLY", "multiply"),
            ("NORMAL", "normal"),
            ("OVERLAY", "overlay"),
            ("SCREEN", "screen"),
            ("SHADER", "shader"),
            ("SUBTRACT", "subtract"),
        ],
    );
    enum_class("flash.display", "CapsStyle", &[("NONE", "none"), ("ROUND", "round"), ("SQUARE", "square")]);
    enum_class("flash.display", "JointStyle", &[("BEVEL", "bevel"), ("MITER", "miter"), ("ROUND", "round")]);
    enum_class(
        "flash.display",
        "LineScaleMode",
        &[("HORIZONTAL", "horizontal"), ("NONE", "none"), ("NORMAL", "normal"), ("VERTICAL", "vertical")],
    );
    enum_class("flash.display", "PixelSnapping", &[("ALWAYS", "always"), ("AUTO", "auto"), ("NEVER", "never")]);
    enum_class(
        "flash.display",
        "StageAlign",
        &[
            ("BOTTOM", "B"),
            ("BOTTOM_LEFT", "BL"),
            ("BOTTOM_RIGHT", "BR"),
            ("LEFT", "L"),
            ("RIGHT", "R"),
            ("TOP", "T"),
            ("TOP_LEFT", "TL"),
            ("TOP_RIGHT", "TR"),
        ],
    );
    enum_class(
        "flash.display",
        "StageDisplayState",
        &[("FULL_SCREEN", "fullScreen"), ("FULL_SCREEN_INTERACTIVE", "fullScreenInteractive"), ("NORMAL", "normal")],
    );
    enum_class(
        "flash.display",
        "StageQuality",
        &[
            ("BEST", "best"),
            ("HIGH", "high"),
            ("HIGH_16X16", "16x16"),
            ("HIGH_16X16_LINEAR", "16x16linear"),
            ("HIGH_8X8", "8x8"),
            ("HIGH_8X8_LINEAR", "8x8linear"),
            ("LOW", "low"),
            ("MEDIUM", "medium"),
        ],
    );
    enum_class(
        "flash.display",
        "StageScaleMode",
        &[("EXACT_FIT", "exactFit"), ("NO_BORDER", "noBorder"), ("NO_SCALE", "noScale"), ("SHOW_ALL", "showAll")],
    );
    enum_class("flash.display", "GradientType", &[("LINEAR", "linear"), ("RADIAL", "radial")]);
    enum_class("flash.display", "SpreadMethod", &[("PAD", "pad"), ("REFLECT", "reflect"), ("REPEAT", "repeat")]);
    enum_class("flash.display", "InterpolationMethod", &[("LINEAR_RGB", "linearRGB"), ("RGB", "rgb")]);

    let fl = define_class("flash.display", "FrameLabel", vm().core.object);
    field(fl, "name", Val::NULL, abi::K_ANY);
    field(fl, "frame", Val::int(0), abi::K_INT);
    unsafe { FRAME_LABEL = fl };

    install_ui();
    install_system();
    install_net();
}
