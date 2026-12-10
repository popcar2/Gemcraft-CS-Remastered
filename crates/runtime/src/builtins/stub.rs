//! Placeholder classes for Flash/AIR APIs that are not implemented yet.
//!
//! When the game names a library class the runtime does not provide, an
//! empty dynamic class is created so execution can continue, and the class
//! is reported once. `--api-report` lists every such class.

use super::*;

fn is_library_package(uri: &str) -> bool {
    ["flash.", "air.", "adobe.", "com.amanitadesign."].iter().any(|p| uri.starts_with(p)) || uri == "flash"
}

/// Create a stub class for `name` in one of the namespaces of `ns`, if any is
/// a library package. Returns true if a stub was defined.
pub fn try_stub(name: *mut Str, ns: &NsSpec) -> bool {
    let vm_ = vm();
    let ids: Vec<NsId> = match ns {
        NsSpec::One(n) => vec![*n],
        NsSpec::Set(s) => s.to_vec(),
    };
    for id in ids {
        let info = &vm_.ns[id as usize];
        if info.class != NsClass::Public || info.uri.is_null() {
            continue;
        }
        let uri = unsafe { (*info.uri).to_string_lossy() };
        if !is_library_package(&uri) {
            continue;
        }
        let n = unsafe { (*name).to_string_lossy() };
        // only class-like names; functions and constants must be real
        if !n.starts_with(|c: char| c.is_ascii_uppercase()) {
            continue;
        }
        vm_.note_missing(format!("class {}.{}", uri, n));
        let c = define_class(&uri, &n, vm_.core.object);
        unsafe { (*c).sealed = false };
        return true;
    }
    false
}
