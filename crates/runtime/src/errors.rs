//! Error classes and throwing runtime errors.

use crate::builtins::{arg, define_class, getter, method, sconst};
use crate::conv;
use crate::gc::Val;
use crate::object::*;
use crate::vm::vm;

#[derive(Clone, Copy, Debug)]
pub enum ErrKind {
    Error,
    Type,
    Range,
    Reference,
    Argument,
    Verify,
    Eof,
    Io,
    Security,
    Syntax,
}

const KINDS: [(ErrKind, &str, &str); 10] = [
    (ErrKind::Error, "", "Error"),
    (ErrKind::Type, "", "TypeError"),
    (ErrKind::Range, "", "RangeError"),
    (ErrKind::Reference, "", "ReferenceError"),
    (ErrKind::Argument, "", "ArgumentError"),
    (ErrKind::Verify, "", "VerifyError"),
    (ErrKind::Eof, "flash.errors", "EOFError"),
    (ErrKind::Io, "flash.errors", "IOError"),
    (ErrKind::Security, "", "SecurityError"),
    (ErrKind::Syntax, "", "SyntaxError"),
];

pub struct ErrorClasses {
    pub classes: [*mut ClassRt; 10],
}

static mut ERRORS: ErrorClasses = ErrorClasses { classes: [std::ptr::null_mut(); 10] };

fn error_id(msg: &str) -> i32 {
    // "Error #1009: ..." -> 1009
    msg.strip_prefix("Error #")
        .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|d| d.parse().ok())
        .unwrap_or(0)
}

pub fn new_error(kind: ErrKind, msg: &str) -> Val {
    let c = unsafe { ERRORS.classes[kind as usize] };
    let vm_ = vm();
    let o = vm_.alloc(c, ObjKind::Error { stack: String::new() });
    let v = Val::obj(o);
    let m = vm_.str_val(msg);
    init_error(v, m, Val::int(error_id(msg)));
    v
}

static mut CUR_NATIVE: &str = "";

/// Remember the native method being entered (named in traced errors).
#[inline(always)]
/// The native method running last (for traces).
pub fn cur_native() -> &'static str {
    unsafe { CUR_NATIVE }
}

pub fn set_native(name: &'static str) {
    unsafe { CUR_NATIVE = name };
}

/// Raise a runtime error as an AS3 exception.
pub fn throw_error(kind: ErrKind, msg: &str) -> Thrown {
    if crate::log::env_flag!("GCCS_TRACE_ERRORS") {
        eprintln!("[throw] {:?}: {} (in native {})", kind, msg, unsafe { CUR_NATIVE });
    }
    let v = new_error(kind, msg);
    vm().throw(v)
}

fn init_error(this: Val, message: Val, id: Val) {
    if let Some(o) = this.as_obj() {
        let vm_ = vm();
        let (m, n, i) = (vm_.names.message, vm_.names.name, vm_.intern("errorID"));
        o.set_dyn(m, message);
        o.set_dyn(i, id);
        let cname = o.class().name;
        o.set_dyn(n, Val::str(cname));
    }
}

fn ctor(this: Val, args: &[Val]) -> R {
    let msg = arg(args, 0);
    let msg = if msg.is_undef() { Val::str(vm().names.empty) } else { Val::str(conv::to_str(msg)?) };
    let id = if args.len() > 1 { Val::int(conv::to_int32(args[1])?) } else { Val::int(0) };
    init_error(this, msg, id);
    Ok(Val::UNDEF)
}

fn dyn_get(this: Val, name: &str) -> Val {
    let n = vm().intern(name);
    this.as_obj().and_then(|o| o.get_dyn(n)).unwrap_or(Val::UNDEF)
}

pub fn message_of(v: Val) -> String {
    match v.as_obj() {
        Some(o) if matches!(o.kind, ObjKind::Error { .. }) => {
            let m = dyn_get(v, "message");
            format!("{}: {}", o.class().full_name, conv::to_rust_string(m).unwrap_or_default())
        }
        _ => conv::to_rust_string(v).unwrap_or_else(|_| "<exception>".into()),
    }
}

pub fn install() {
    let object = vm().core.object;
    let base = define_class("", "Error", object);
    unsafe {
        (*base).sealed = false;
        (*base).native_ctor = Some(ctor);
        (*base).call_fn = Some(|_, args| {
            let msg = conv::to_rust_string(arg(args, 0))?;
            Ok(new_error(ErrKind::Error, &msg))
        });
    }
    method(base, "toString", |this, _| {
        let n = conv::to_rust_string(dyn_get(this, "name"))?;
        let m = conv::to_rust_string(dyn_get(this, "message"))?;
        Ok(vm().str_val(&if m.is_empty() { n } else { format!("{}: {}", n, m) }))
    });
    method(base, "getStackTrace", |this, _| {
        let s = format!("{}", message_of(this));
        Ok(vm().str_val(&s))
    });
    getter(base, "errorID", |this, _| Ok(dyn_get(this, "errorID")));
    sconst(base, "length", Val::int(1));
    vm().core.error = base;
    unsafe {
        ERRORS.classes[0] = base;
        for (i, (_, pkg, name)) in KINDS.iter().enumerate().skip(1) {
            let c = define_class(pkg, name, base);
            (*c).sealed = false;
            let k = KINDS[i].0;
            (*c).call_fn = Some(match k {
                ErrKind::Type => |_, a: &[Val]| Ok(new_error(ErrKind::Type, &conv::to_rust_string(arg(a, 0))?)),
                ErrKind::Range => |_, a: &[Val]| Ok(new_error(ErrKind::Range, &conv::to_rust_string(arg(a, 0))?)),
                _ => |_, a: &[Val]| Ok(new_error(ErrKind::Error, &conv::to_rust_string(arg(a, 0))?)),
            });
            ERRORS.classes[i] = c;
        }
    }
}
