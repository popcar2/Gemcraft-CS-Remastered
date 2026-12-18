//! Math. Uses `libm` so results are bit-identical on every platform.

use super::*;

static mut RNG: [u64; 2] = [0x9E37_79B9_7F4A_7C15, 0xBF58_476D_1CE4_E5B9];

/// Seed `Math.random` (tests and input replays use a fixed seed).
pub fn seed(s: u64) {
    let mut z = s;
    let mut next = || {
        z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^ (x >> 31)
    };
    unsafe { RNG = [next(), next()] };
}

/// The random generator's state (to check hand-written methods: see fast.rs).
pub fn rng_state() -> [u64; 2] {
    unsafe { RNG }
}
pub fn set_rng_state(s: [u64; 2]) {
    unsafe { RNG = s }
}

pub fn random() -> f64 {
    // xorshift128+
    unsafe {
        let mut s1 = RNG[0];
        let s0 = RNG[1];
        RNG[0] = s0;
        s1 ^= s1 << 23;
        RNG[1] = s1 ^ s0 ^ (s1 >> 17) ^ (s0 >> 26);
        (RNG[1].wrapping_add(s0) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// random() until `buf` holds `to` numbers (the same numbers, in order).
pub fn fill_random(buf: &mut Vec<f64>, to: usize) {
    let n = to.saturating_sub(buf.len());
    if n == 0 {
        return;
    }
    buf.reserve(n);
    unsafe {
        let [mut a, mut b] = RNG;
        let p = buf.as_mut_ptr().add(buf.len());
        for k in 0..n {
            let mut s1 = a;
            let s0 = b;
            a = s0;
            s1 ^= s1 << 23;
            b = s1 ^ s0 ^ (s1 >> 17) ^ (s0 >> 26);
            p.add(k).write((b.wrapping_add(s0) >> 11) as f64 / (1u64 << 53) as f64);
        }
        RNG = [a, b];
        buf.set_len(to);
    }
}

/// Flash computes Math.round as floor(x + 0.5), including its edge cases.
pub fn round(x: f64) -> f64 {
    libm::floor(x + 0.5)
}

pub fn pow(x: f64, y: f64) -> f64 {
    if y.is_nan() || (x.abs() == 1.0 && y.is_infinite()) {
        return f64::NAN;
    }
    libm::pow(x, y)
}

fn f1(a: &[Val], g: fn(f64) -> f64) -> R {
    Ok(Val::num(g(arg_num(a, 0, f64::NAN)?)))
}

fn minmax(a: &[Val], max: bool) -> R {
    let mut r = if max { f64::NEG_INFINITY } else { f64::INFINITY };
    for v in a {
        let x = conv::to_number(*v)?;
        if x.is_nan() {
            r = f64::NAN;
        } else if !r.is_nan() {
            // -0 < +0 for min/max purposes
            let better = if max {
                x > r || (x == 0.0 && r == 0.0 && r.is_sign_negative())
            } else {
                x < r || (x == 0.0 && r == 0.0 && x.is_sign_negative())
            };
            if better {
                r = x;
            }
        }
    }
    Ok(Val::num(r))
}

pub fn install() {
    if let Ok(s) = std::env::var("GCCS_SEED") {
        seed(s.parse().unwrap_or(0));
    } else {
        seed(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1));
    }
    let m = define_class("", "Math", vm().core.object);
    for (n, v) in [
        ("E", std::f64::consts::E),
        ("LN10", std::f64::consts::LN_10),
        ("LN2", std::f64::consts::LN_2),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("PI", std::f64::consts::PI),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
        ("SQRT2", std::f64::consts::SQRT_2),
    ] {
        sconst(m, n, Val::num(v));
    }
    smethod(m, "abs", |_, a| f1(a, libm::fabs));
    smethod(m, "acos", |_, a| f1(a, libm::acos));
    smethod(m, "asin", |_, a| f1(a, libm::asin));
    smethod(m, "atan", |_, a| f1(a, libm::atan));
    smethod(m, "atan2", |_, a| Ok(Val::num(libm::atan2(arg_num(a, 0, f64::NAN)?, arg_num(a, 1, f64::NAN)?))));
    smethod(m, "ceil", |_, a| f1(a, libm::ceil));
    smethod(m, "cos", |_, a| f1(a, libm::cos));
    smethod(m, "exp", |_, a| f1(a, libm::exp));
    smethod(m, "floor", |_, a| f1(a, libm::floor));
    smethod(m, "log", |_, a| f1(a, libm::log));
    smethod(m, "round", |_, a| f1(a, round));
    smethod(m, "sin", |_, a| f1(a, libm::sin));
    smethod(m, "sqrt", |_, a| f1(a, libm::sqrt));
    smethod(m, "tan", |_, a| f1(a, libm::tan));
    smethod(m, "pow", |_, a| Ok(Val::num(pow(arg_num(a, 0, f64::NAN)?, arg_num(a, 1, f64::NAN)?))));
    smethod(m, "max", |_, a| minmax(a, true));
    smethod(m, "min", |_, a| minmax(a, false));
    smethod(m, "random", |_, _| Ok(Val::num(random())));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding() {
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -2.0);
        assert_eq!(round(-0.4), 0.0);
    }

    #[test]
    fn random_range() {
        seed(42);
        for _ in 0..1000 {
            let r = random();
            assert!((0.0..1.0).contains(&r));
        }
    }
}

#[cfg(test)]
mod fill_tests {
    #[test]
    fn fill_random_is_random() {
        super::set_rng_state([0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321]);
        let a: Vec<f64> = (0..1000).map(|_| super::random()).collect();
        let after = super::rng_state();
        super::set_rng_state([0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321]);
        let mut b = vec![super::random()];
        super::fill_random(&mut b, 600);
        super::fill_random(&mut b, 600);
        super::fill_random(&mut b, 1000);
        assert_eq!(a.iter().map(|x| x.to_bits()).collect::<Vec<_>>(), b.iter().map(|x| x.to_bits()).collect::<Vec<_>>());
        assert_eq!(after, super::rng_state());
    }
}
