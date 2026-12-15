//! Pixel loops compiled twice: for the build's baseline CPU and for AVX2,
//! the better one picked at run time. The loops are plain Rust the compiler
//! vectorizes; there is no fused arithmetic, so both give the same results.

/// Does this CPU have AVX2? GCCS_NO_AVX2 says no (for checks).
#[inline]
pub fn avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::arch::is_x86_feature_detected!("avx2") && std::env::var_os("GCCS_NO_AVX2").is_none())
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// `wide! { fn name(args) -> R { body } }`: see the module.
macro_rules! wide {
    ($($(#[$m:meta])* $v:vis fn $name:ident($($a:ident: $t:ty),* $(,)?) $(-> $r:ty)? $b:block)*) => {$(
        $(#[$m])*
        #[allow(clippy::too_many_arguments)]
        $v fn $name($($a: $t),*) $(-> $r)? {
            #[allow(clippy::too_many_arguments)]
            #[inline(always)]
            fn body($($a: $t),*) $(-> $r)? $b
            #[cfg(target_arch = "x86_64")]
            {
                #[allow(clippy::too_many_arguments)]
                #[target_feature(enable = "avx2")]
                unsafe fn avx2($($a: $t),*) $(-> $r)? {
                    body($($a),*)
                }
                if crate::simd::avx2() {
                    // SAFETY: the CPU has AVX2
                    return unsafe { avx2($($a),*) };
                }
            }
            body($($a),*)
        }
    )*};
}
pub(crate) use wide;
