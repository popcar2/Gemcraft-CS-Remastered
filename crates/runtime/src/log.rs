//! Output from the game (`trace`) and from the runtime.

use std::io::Write;

pub fn trace(s: &str) {
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "[trace] {}", s);
}

/// Whether an environment switch (such as GCCS_TRACE_HI) is set, read once.
macro_rules! env_flag {
    ($name:literal) => {{
        static F: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *F.get_or_init(|| std::env::var_os($name).is_some())
    }};
}
pub(crate) use env_flag;
