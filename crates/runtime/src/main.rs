//! gccs-native: a native player for GemCraft: Chasing Shadows.
//!
//! Put this executable in the game's folder and run it. It translates the
//! game's ActionScript into native code on first launch (cached afterwards)
//! and runs the game without Flash or AIR.

mod launch;

fn main() {
    let opts = match launch::parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let game = match launch::prepare(&opts) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    if opts.compile_only {
        return;
    }
    eprintln!(
        "loaded {} ({} KiB code); the game runtime is not finished yet",
        game.swf_path.display(),
        game.module.code.len() / 1024
    );
    let _ = (&game.swf_bytes, &game.abc);
}
