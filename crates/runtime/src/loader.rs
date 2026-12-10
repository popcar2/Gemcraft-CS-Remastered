//! Maps a compiled module into executable memory.

use crate::object::CompiledFn;

/// Copy the module's code into fresh memory, resolve its relocations and
/// make it executable. Returns the entry point of every method with a body.
pub fn map(m: &abi::Module) -> Result<Vec<Option<CompiledFn>>, String> {
    let imports = crate::imports::table();
    let len = m.code.len().max(1);
    let mut mem = region::alloc(len, region::Protection::READ_WRITE).map_err(|e| format!("code allocation: {e}"))?;
    let base = mem.as_mut_ptr::<u8>();
    unsafe {
        std::ptr::copy_nonoverlapping(m.code.as_ptr(), base, m.code.len());
        for &(off, kind, target) in &m.relocs {
            let addr = match kind {
                abi::RELOC_IMPORT => *imports.get(target as usize).ok_or("bad import relocation")? as u64,
                abi::RELOC_METHOD => {
                    let o = *m.method_offsets.get(target as usize).ok_or("bad method relocation")?;
                    base as u64 + o as u64
                }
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
    Ok(m
        .method_offsets
        .iter()
        .map(|&o| {
            if o == abi::NO_BODY {
                None
            } else {
                Some(unsafe { std::mem::transmute::<*const u8, CompiledFn>(base.add(o as usize)) })
            }
        })
        .collect())
}
