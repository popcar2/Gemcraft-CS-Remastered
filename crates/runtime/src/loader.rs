//! Maps a compiled module into executable memory.

use crate::object::CompiledFn;

/// Translated code reads objects and inline caches directly: make sure
/// they are laid out as it expects (abi::layout).
fn check_layout() -> Result<(), String> {
    use crate::gc::Val;
    use crate::object::{Obj, ObjKind, VectorData};
    use crate::vm::{ClassInfo, FindCache, PropFast};
    use abi::layout::*;
    use std::mem::offset_of;
    let word = |p: *const Obj, off: i32| unsafe { std::ptr::read((p as *const u8).add(off as usize) as *const u64) };
    let fits = |kind: ObjKind, tag: i64, elems: *const Val, n: usize| {
        let slots: Box<[Val]> = Box::new([Val::int(7), Val::int(8), Val::int(9)]);
        let o = Obj { class: 0x1230 as *mut _, slots, kind, dynp: None, mark: Default::default() };
        let p = &o as *const Obj;
        word(p, OBJ_CLASS) == 0x1230
            && word(p, OBJ_SLOTS) == o.slots.as_ptr() as u64
            && word(p, OBJ_KIND) as u32 as i64 == tag
            && word(p, OBJ_ELEMS) == elems as u64
            && word(p, OBJ_COUNT) == n as u64
    };
    let list = |n: usize| {
        let mut v = Vec::with_capacity(n + 3);
        v.resize(n, Val::NULL);
        let p = v.as_ptr();
        (v, p)
    };
    let (a, pa) = list(5);
    let (v, pv) = list(2);
    let objects = fits(ObjKind::Array(a), KIND_ARRAY, pa, 5) && fits(ObjKind::Vector(VectorData { items: v, fixed: true, kind: 3 }), KIND_ARRAY + 1, pv, 2);
    let caches = [
        (offset_of!(PropFast, get), PC_GET),
        (offset_of!(PropFast, set), PC_SET),
        (offset_of!(PropFast, call), PC_CALL),
        (offset_of!(PropFast, slot), PC_SLOT),
        (offset_of!(PropFast, lo), PC_LO),
        (offset_of!(PropFast, span), PC_SPAN),
        (offset_of!(PropFast, code), PC_CODE),
        (offset_of!(PropFast, env), PC_ENV),
        (offset_of!(FindCache, fixed), FC_VAL),
        (offset_of!(ClassInfo, class), CI_CLASS),
        (offset_of!(ClassInfo, obj), CI_OBJ),
        (offset_of!(ClassInfo, lex), CI_LEX),
        (offset_of!(ClassInfo, scope), CI_SCOPE),
        (std::mem::size_of::<ClassInfo>(), CI_SIZE),
        (std::mem::size_of::<PropFast>(), PC_SIZE),
        (std::mem::size_of::<FindCache>(), FC_SIZE),
    ]
    .iter()
    .all(|&(a, b)| a == b as usize);
    if objects && caches {
        Ok(())
    } else {
        Err("this build lays out objects differently from what the translated code expects".into())
    }
}

/// Where each method's translated code is (0: none), replaced or not
/// (abcrt::perf_map names it).
pub static TRANSLATED: std::sync::OnceLock<Vec<u64>> = std::sync::OnceLock::new();

/// Copy the module's code into fresh memory, resolve its relocations and
/// make it executable. Returns the entry point of every method with a body.
/// `overrides` gets the translated entry points and returns replacements
/// (see fast.rs): calls to a replaced method go to its replacement.
pub fn map(m: &abi::Module, overrides: impl FnOnce(&[Option<CompiledFn>]) -> Vec<Option<CompiledFn>>) -> Result<Vec<Option<CompiledFn>>, String> {
    check_layout()?;
    let imports = crate::imports::table();
    let vm = crate::vm::vm();
    let len = m.code.len().max(1);
    let mut mem = region::alloc(len, region::Protection::READ_WRITE).map_err(|e| format!("code allocation: {e}"))?;
    let base = mem.as_mut_ptr::<u8>();
    let entry = |o: u32| unsafe { std::mem::transmute::<*const u8, CompiledFn>(base.add(o as usize)) };
    let translated: Vec<Option<CompiledFn>> = m.method_offsets.iter().map(|&o| (o != abi::NO_BODY).then(|| entry(o))).collect();
    let replaced = overrides(&translated);
    let _ = TRANSLATED.set(translated.iter().map(|f| f.map_or(0, |f| f as usize as u64)).collect());
    unsafe {
        std::ptr::copy_nonoverlapping(m.code.as_ptr(), base, m.code.len());
        for &(off, kind, target) in &m.relocs {
            let addr = match kind {
                abi::RELOC_IMPORT => *imports.get(target as usize).ok_or("bad import relocation")? as u64,
                abi::RELOC_METHOD => {
                    let o = *m.method_offsets.get(target as usize).ok_or("bad method relocation")?;
                    match replaced.get(target as usize).copied().flatten() {
                        Some(f) => f as usize as u64,
                        None => base as u64 + o as u64,
                    }
                }
                abi::RELOC_PROP_CACHE => vm.prop_fast.get(target as usize).ok_or("bad cache relocation")? as *const _ as u64,
                abi::RELOC_FIND_CACHE => vm.find_caches.get(target as usize).ok_or("bad cache relocation")? as *const _ as u64,
                abi::RELOC_CLASS => vm.class_info.get(target as usize).ok_or("bad class relocation")? as *const _ as u64,
                _ => return Err(format!("unknown relocation kind {kind}")),
            };
            if off as usize + 8 > m.code.len() {
                return Err("relocation out of range".into());
            }
            std::ptr::write_unaligned(base.add(off as usize) as *mut u64, addr);
        }
        region::protect(base, len, region::Protection::READ_EXECUTE).map_err(|e| format!("code protection: {e}"))?;
    }
    // the code lives for the whole run
    std::mem::forget(mem);
    Ok(translated.iter().enumerate().map(|(i, &f)| replaced.get(i).copied().flatten().or(f)).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn layout_matches_translated_code() {
        super::check_layout().unwrap();
    }
}
