//! Output from the game (`trace`) and from the runtime.

use std::io::Write;

pub fn trace(s: &str) {
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "[trace] {}", s);
}
