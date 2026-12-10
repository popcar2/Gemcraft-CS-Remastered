//! The contract between recompiled game code and the runtime.
//!
//! * Values are NaN-boxed into one 64-bit word.
//! * Runtime entry points are listed once in [`for_each_import!`]; the code
//!   generator declares them in this order and the runtime builds its
//!   address table from the same list, so the two cannot disagree.
//! * Exceptions never unwind through generated code: a call that throws
//!   returns [`EXC`] and the exception value is held by the runtime.

// ------------------------------------------------------------------ values
//
// Doubles are stored as their IEEE bits. Every bit pattern whose top 16 bits
// are 0xFFF9 or higher is a tagged non-double. Arithmetic on canonical inputs
// never produces such NaNs (x86 default NaN is 0xFFF8...), and the runtime
// canonicalizes NaNs read from raw bytes.

pub const TAG_SHIFT: u32 = 48;
pub const TAG_INT: u64 = 0xFFF9;
pub const TAG_BOOL: u64 = 0xFFFA;
pub const TAG_UNDEF: u64 = 0xFFFB;
pub const TAG_NULL: u64 = 0xFFFC;
pub const TAG_STR: u64 = 0xFFFD;
pub const TAG_OBJ: u64 = 0xFFFE;
pub const TAG_SPECIAL: u64 = 0xFFFF;

/// Smallest tagged bit pattern: `v < FIRST_TAGGED` means `v` is a double.
pub const FIRST_TAGGED: u64 = TAG_INT << TAG_SHIFT;
pub const PAYLOAD_MASK: u64 = (1 << TAG_SHIFT) - 1;

pub const UNDEFINED: u64 = TAG_UNDEF << TAG_SHIFT;
pub const NULL: u64 = TAG_NULL << TAG_SHIFT;
pub const FALSE: u64 = TAG_BOOL << TAG_SHIFT;
pub const TRUE: u64 = (TAG_BOOL << TAG_SHIFT) | 1;
pub const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

/// Returned by any runtime call that raised an AS3 exception.
pub const EXC: u64 = (TAG_SPECIAL << TAG_SHIFT) | 0xE;

#[inline(always)]
pub const fn int(i: i32) -> u64 {
    (TAG_INT << TAG_SHIFT) | (i as u32 as u64)
}

#[inline(always)]
pub const fn boolean(b: bool) -> u64 {
    if b {
        TRUE
    } else {
        FALSE
    }
}

#[inline(always)]
pub fn double(d: f64) -> u64 {
    let b = d.to_bits();
    if b >= FIRST_TAGGED {
        CANONICAL_NAN
    } else {
        b
    }
}

#[inline(always)]
pub const fn tag(v: u64) -> u64 {
    v >> TAG_SHIFT
}

#[inline(always)]
pub const fn is_double(v: u64) -> bool {
    v < FIRST_TAGGED
}

// ------------------------------------------------------------------ coercion kinds
// Used for typed slots, parameters and return values.

pub const K_ANY: u8 = 0;
pub const K_INT: u8 = 1;
pub const K_UINT: u8 = 2;
pub const K_NUMBER: u8 = 3;
pub const K_BOOLEAN: u8 = 4;
pub const K_STRING: u8 = 5;
pub const K_OBJECT: u8 = 6;

// ------------------------------------------------------------------ method ABI
//
// Every translated method has the signature
//     extern "C" fn(env: *mut Scope, this: u64, argc: u64, argv: *const u64) -> u64
// and returns EXC if it threw.

// ------------------------------------------------------------------ imports
//
// `$name: ($($param),*)` — every parameter and the return value is a 64-bit
// integer. Names are what the runtime implements as `rt_<name>`.
// Parameters named `*_ptr` are pointers into the caller's frame.
//
// Conventions:
//   mn      = multiname index into the ABC pool
//   cache   = inline cache index (allocated by the code generator)
//   sc_ptr  = pointer to the method's local scope stack, n = its depth
//   env     = the method's outer scope (Scope*)
//   cls     = ABC class index

#[macro_export]
macro_rules! for_each_import {
    ($m:ident) => {
        $m! {
            get_prop(obj, mn, cache);
            get_prop_rt(obj, mn, name);
            set_prop(obj, mn, val, cache);
            set_prop_rt(obj, mn, name, val);
            init_prop(obj, mn, val, cache);
            init_prop_rt(obj, mn, name, val);
            delete_prop(obj, mn);
            delete_prop_rt(obj, mn, name);
            call_prop(obj, mn, argc, argv_ptr, cache);
            call_prop_rt(obj, mn, name, argc, argv_ptr);
            construct_prop(obj, mn, argc, argv_ptr, cache);
            construct_prop_rt(obj, mn, name, argc, argv_ptr);
            find_prop(sc_ptr, n, env, mn, strict, cache);
            find_prop_rt(sc_ptr, n, env, mn, name, strict);
            get_lex(sc_ptr, n, env, mn, cache);
            get_super(obj, cls, mn);
            set_super(obj, cls, mn, val);
            call_super(obj, cls, mn, argc, argv_ptr);
            construct_super(obj, cls, argc, argv_ptr);
            call(func, this, argc, argv_ptr);
            construct(ctor, argc, argv_ptr);
            get_slot(obj, slot);
            set_slot(obj, slot, val);
            global_scope(sc_ptr, n, env);
            outer_scope(env, index);
            new_object(kv_ptr, pairs);
            new_array(vals_ptr, count);
            new_activation(method);
            new_catch(method, exc_index);
            new_function(method, sc_ptr, n, env);
            new_class(cls, base, sc_ptr, n, env);
            apply_type(base, argc, argv_ptr);
            add(a, b);
            to_number(v);
            to_int(v);
            to_bool(v);
            to_string(v);
            coerce_string(v);
            coerce_kind(v, kind);
            convert_o(v);
            fmod(a_bits, b_bits);
            equals(a, b);
            strict_equals(a, b);
            less_than(a, b);
            type_of(v);
            instance_of(v, ctor);
            is_type(v, mn);
            is_type_late(v, ctor);
            as_type(v, mn);
            as_type_late(v, ctor);
            in_(name, obj);
            has_next(obj, index);
            has_next2(obj_ptr, index_ptr);
            next_name(obj, index);
            next_value(obj, index);
            throw_value(v);
            take_exception();
            exc_matches(mn);
            make_arguments(argc, argv_ptr, from);
            unsupported(method, pos);
            string_const(index);
        }
    };
}

/// Import indices, in declaration order.
pub mod imp {
    macro_rules! decl {
        ($($name:ident ( $($p:ident),* );)*) => {
            #[allow(non_camel_case_types, dead_code)]
            #[repr(u32)]
            #[derive(Clone, Copy, Debug)]
            pub enum Import { $($name),* }
            pub const NAMES: &[&str] = &[$(stringify!($name)),*];
            pub const ARITY: &[usize] = &[$( 0 $(+ { let _ = stringify!($p); 1 })* ),*];
        };
    }
    crate::for_each_import!(decl);
}

pub use imp::Import;

// ------------------------------------------------------------------ module format
//
// A compiled module is appended to a copy of the runtime executable, followed
// by the user's SWF (for assets) and a fixed-size trailer:
//
//   [runtime exe][module][swf][trailer]
//   trailer = module_off u64, module_len u64, swf_off u64, swf_len u64, MAGIC
//
// module = MODULE_MAGIC, version u32, abc_hash u64,
//          method_count u32, [code offset u32 or NO_BODY] * method_count,
//          prop_caches u32, find_caches u32,
//          code_len u32, code bytes,
//          reloc_count u32, [offset u32, target_kind u8, target u32] * n
// All relocations are absolute 64-bit addresses.

pub const PACK_MAGIC: &[u8; 8] = b"GCCSPAK1";
pub const MODULE_MAGIC: &[u8; 8] = b"GCCSMOD1";
pub const MODULE_VERSION: u32 = 1;
pub const NO_BODY: u32 = u32::MAX;
pub const TRAILER_LEN: usize = 8 * 4 + 8;

pub const RELOC_IMPORT: u8 = 0;
pub const RELOC_METHOD: u8 = 1;

#[derive(Clone, Debug, Default)]
pub struct Module {
    pub abc_hash: u64,
    pub method_offsets: Vec<u32>,
    pub prop_caches: u32,
    pub find_caches: u32,
    pub code: Vec<u8>,
    pub relocs: Vec<(u32, u8, u32)>,
}

impl Module {
    pub fn serialize(&self) -> Vec<u8> {
        let mut o = Vec::with_capacity(self.code.len() + self.relocs.len() * 9 + 64);
        o.extend_from_slice(MODULE_MAGIC);
        o.extend_from_slice(&MODULE_VERSION.to_le_bytes());
        o.extend_from_slice(&self.abc_hash.to_le_bytes());
        o.extend_from_slice(&(self.method_offsets.len() as u32).to_le_bytes());
        for off in &self.method_offsets {
            o.extend_from_slice(&off.to_le_bytes());
        }
        o.extend_from_slice(&self.prop_caches.to_le_bytes());
        o.extend_from_slice(&self.find_caches.to_le_bytes());
        o.extend_from_slice(&(self.code.len() as u32).to_le_bytes());
        o.extend_from_slice(&self.code);
        o.extend_from_slice(&(self.relocs.len() as u32).to_le_bytes());
        for &(off, kind, target) in &self.relocs {
            o.extend_from_slice(&off.to_le_bytes());
            o.push(kind);
            o.extend_from_slice(&target.to_le_bytes());
        }
        o
    }

    pub fn deserialize(d: &[u8]) -> Result<Module, String> {
        let mut p = 0usize;
        let mut take = |n: usize| -> Result<&[u8], String> {
            if p + n > d.len() {
                return Err("module truncated".into());
            }
            let s = &d[p..p + n];
            p += n;
            Ok(s)
        };
        if take(8)? != MODULE_MAGIC {
            return Err("bad module magic".into());
        }
        let u32_ = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
        let ver = u32_(take(4)?);
        if ver != MODULE_VERSION {
            return Err(format!("module version {} (runtime expects {})", ver, MODULE_VERSION));
        }
        let abc_hash = u64::from_le_bytes(take(8)?.try_into().unwrap());
        let n = u32_(take(4)?) as usize;
        let mut method_offsets = Vec::with_capacity(n);
        for _ in 0..n {
            method_offsets.push(u32_(take(4)?));
        }
        let prop_caches = u32_(take(4)?);
        let find_caches = u32_(take(4)?);
        let code_len = u32_(take(4)?) as usize;
        let code = take(code_len)?.to_vec();
        let rn = u32_(take(4)?) as usize;
        let mut relocs = Vec::with_capacity(rn);
        for _ in 0..rn {
            let off = u32_(take(4)?);
            let kind = take(1)?[0];
            let target = u32_(take(4)?);
            relocs.push((off, kind, target));
        }
        Ok(Module { abc_hash, method_offsets, prop_caches, find_caches, code, relocs })
    }
}

pub fn write_trailer(out: &mut Vec<u8>, module_off: u64, module_len: u64, swf_off: u64, swf_len: u64) {
    out.extend_from_slice(&module_off.to_le_bytes());
    out.extend_from_slice(&module_len.to_le_bytes());
    out.extend_from_slice(&swf_off.to_le_bytes());
    out.extend_from_slice(&swf_len.to_le_bytes());
    out.extend_from_slice(PACK_MAGIC);
}

/// Returns (module range, swf range) if `file` ends with a pack trailer.
pub fn read_trailer(file: &[u8]) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    if file.len() < TRAILER_LEN || &file[file.len() - 8..] != PACK_MAGIC {
        return None;
    }
    let t = &file[file.len() - TRAILER_LEN..];
    let r = |i: usize| u64::from_le_bytes(t[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
    let (mo, ml, so, sl) = (r(0), r(1), r(2), r(3));
    if mo + ml > file.len() || so + sl > file.len() {
        return None;
    }
    Some((mo..mo + ml, so..so + sl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding() {
        assert!(is_double(double(1.5)));
        assert!(is_double(double(f64::NAN)));
        assert!(is_double(double(-f64::INFINITY)));
        assert!(is_double((0.0f64 / 0.0).to_bits()));
        assert!(!is_double(int(-1)));
        assert_eq!(tag(int(-1)), TAG_INT);
        assert_eq!((int(-1) & 0xFFFF_FFFF) as u32 as i32, -1);
        assert!(!is_double(EXC) && !is_double(UNDEFINED));
        assert_eq!(imp::NAMES.len(), imp::ARITY.len());
    }

    #[test]
    fn module_roundtrip() {
        let m = Module {
            abc_hash: 7,
            method_offsets: vec![0, NO_BODY, 16],
            prop_caches: 3,
            find_caches: 2,
            code: vec![1, 2, 3],
            relocs: vec![(1, RELOC_IMPORT, 4)],
        };
        let d = m.serialize();
        let m2 = Module::deserialize(&d).unwrap();
        assert_eq!(m2.method_offsets, m.method_offsets);
        assert_eq!(m2.relocs, m.relocs);
    }
}
