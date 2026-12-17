//! Hand-written versions of some of the game's hottest methods.
//!
//! Each one does exactly what the translated method does, value for value
//! (the same IEEE operations in the same order, the same library functions,
//! the same boxing of results), but reads the fields straight from the
//! object. Before it changes anything it checks that the object and its
//! arrays are what it expects; when they are not, the translated method
//! runs instead, so unusual cases behave as they always did.
//!
//! GCCS_NO_FAST=1: use the translated methods only.
//! GCCS_FAST_VERIFY=1: run both versions on every call (the translated one
//! first, then, from the same state, this one) and compare the result, every
//! slot of `this`, every array it holds and the random generator, bit for bit.

use std::sync::atomic::{AtomicU64, Ordering};

use swf::avm2::types::AbcFile;

use crate::gc::Val;
use crate::object::{Binding, ClassRt, CompiledFn, Obj, ObjKind};

type Imp = unsafe extern "C" fn(u64, u64, u64, *const u64) -> u64;

struct Entry {
    name: &'static str,
    fast: Imp,
    /// GCCS_FAST_VERIFY: the checking version (methods that change other
    /// objects than `this` are checked by GCCS_STATE_LOG runs instead)
    check: Imp,
}

macro_rules! entries {
    ($($k:expr, $name:expr, $fast:ident, $check:ident;)*) => {
        $(unsafe extern "C" fn $check(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
            verify($k, $fast, env, this, argc, argv)
        })*
        const ENTRIES: &[Entry] = &[$(Entry { name: $name, fast: $fast, check: $check }),*];
    };
}

entries! {
    0, "com.giab.games.gccs.steam.entity:Monster/adjustLegFrames", adjust_leg_frames, check_0;
    1, "com.giab.games.gccs.steam.entity:Monster/adjustArmFrames", adjust_arm_frames, check_1;
    2, "com.giab.games.gccs.steam.entity:Monster/moveLeg", move_leg, check_2;
    3, "com.giab.games.gccs.steam.entity:Monster/selectLegToMove", select_leg_to_move, check_3;
    4, "com.giab.common.data:ENumber/g", enumber_g, check_4;
    5, "com.giab.common.data:ENumber/s", enumber_s, check_5;
    6, "com.giab.games.gccs.steam.entity:Monster/doEnterFrame", monster_do_enter_frame, check_6;
    7, "com.giab.games.gccs.steam.ingame:IngameRenderer/renderMonsters", render_monsters, check_7;
    8, "com.giab.games.gccs.steam.entity:Monster/Monster", monster_ctor, check_8;
    9, "com.giab.games.gccs.steam.ingame:IngameCreator/spawnMonster", spawn_monster, check_9;
}

/// entries not checked call by call
const UNCHECKED: &[usize] = &[6, 7, 8, 9];

const N: usize = 10;
/// the translated methods
static mut ORIG: [Option<CompiledFn>; N] = [None; N];

#[inline(always)]
fn orig(k: usize) -> CompiledFn {
    unsafe { ORIG[k].unwrap_unchecked() }
}

/// The replacements for methods of `abc`, by method index; `code` holds the
/// translated methods.
pub fn overrides(abc: &AbcFile, code: &[Option<CompiledFn>]) -> Vec<Option<CompiledFn>> {
    let mut out = vec![None; abc.methods.len()];
    if crate::log::env_flag!("GCCS_NO_FAST") {
        return out;
    }
    let verify = crate::log::env_flag!("GCCS_FAST_VERIFY");
    for (k, e) in ENTRIES.iter().enumerate() {
        let found: Vec<usize> = abc
            .methods
            .iter()
            .enumerate()
            .filter(|(_, m)| abc.constant_pool.strings.get((m.name.0 as usize).wrapping_sub(1)).is_some_and(|s| &s[..] == e.name.as_bytes()))
            .map(|(i, _)| i)
            .collect();
        // exactly one method of that name, with code
        let [mi] = found[..] else { continue };
        let Some(f) = code.get(mi).copied().flatten() else { continue };
        unsafe { ORIG[k] = Some(f) };
        out[mi] = Some(if verify && !UNCHECKED.contains(&k) { e.check } else { e.fast });
        VERIFYING.store(verify, Ordering::Relaxed);
    }
    out
}

// ------------------------------------------------------------------ values

const FIRST_TAGGED: u64 = abi::FIRST_TAGGED;
const PI: f64 = std::f64::consts::PI;

/// A number as the translated code reads it (double, or int converted).
#[inline(always)]
fn num(v: Val) -> Option<f64> {
    if v.0 < FIRST_TAGGED {
        Some(f64::from_bits(v.0))
    } else if v.is_int() {
        Some(v.as_i32() as f64)
    } else {
        None
    }
}

/// A Number slot: always a double.
#[inline(always)]
fn dbl(v: Val) -> Option<f64> {
    (v.0 < FIRST_TAGGED).then(|| f64::from_bits(v.0))
}

/// The result of arithmetic, boxed as the translated code does (no
/// canonicalization).
#[inline(always)]
fn raw(d: f64) -> Val {
    Val(d.to_bits())
}

/// A runtime function's result read back as a double (Val::num).
#[inline(always)]
fn via_val(d: f64) -> f64 {
    f64::from_bits(abi::double(d))
}

#[inline(always)]
fn cos(x: f64) -> f64 {
    via_val(libm::cos(x))
}
#[inline(always)]
fn sin(x: f64) -> f64 {
    via_val(libm::sin(x))
}
#[inline(always)]
fn atan2(y: f64, x: f64) -> f64 {
    via_val(libm::atan2(y, x))
}

/// MathToolbox.convertCoord(l1, l2, l3, l4, l5) = l4 + (l3-l1)/(l2-l1)*(l5-l4)
#[inline(always)]
fn convert_coord(l1: f64, l2: f64, l3: f64, l4: f64, l5: f64) -> f64 {
    l4 + (l3 - l1) / (l2 - l1) * (l5 - l4)
}

/// The frame of angle `a` in a 32-frame sheet: 1 + floor(convertCoord(-PI, PI, a, 0, 31.99)).
#[inline(always)]
fn angle_frame(a: f64) -> f64 {
    1.0 + libm::floor(convertCoord_angle(a))
}

#[allow(non_snake_case)]
#[inline(always)]
fn convertCoord_angle(a: f64) -> f64 {
    convert_coord(-PI, PI, a, 0.0, 31.99)
}

/// The translated `%` of two doubles.
#[inline(always)]
fn modulo(a: f64, b: f64) -> Val {
    let ia = sat_i32(a);
    let ib = sat_i32(b);
    if (ia as f64).to_bits() == a.to_bits() && (ib as f64).to_bits() == b.to_bits() && ia >= 0 && ib > 0 {
        raw(((ia as u32) % (ib as u32)) as i32 as f64)
    } else {
        Val(abi::double(a % b))
    }
}

/// fcvt_to_sint_sat
#[inline(always)]
fn sat_i32(f: f64) -> i32 {
    // Rust's `as` saturates and maps NaN to 0, as Cranelift's does
    f as i32
}

// ------------------------------------------------------------------ objects

#[inline(always)]
unsafe fn obj<'a>(v: u64) -> Option<&'a mut Obj> {
    Val(v).as_obj()
}

/// The elements of the Array in `v`, if it is one with at least `n` of them.
#[inline(always)]
unsafe fn array<'a>(v: Val, n: usize) -> Option<&'a mut Vec<Val>> {
    match &mut v.as_obj()?.kind {
        ObjKind::Array(a) if a.len() >= n => Some(&mut *(a as *mut Vec<Val>)),
        _ => None,
    }
}

/// Slot index of field `name` in `t` (a single slot of that name of `kind`).
fn slot_of(t: &crate::object::Traits, name: &str, kind: u8) -> Option<usize> {
    let n = crate::vm::vm().intern(name);
    let list = t.by_name.get(&n)?;
    let mut found = None;
    for (_, b) in list.iter() {
        match b {
            Binding::Slot { idx, kind: k, .. } if *k == kind && found.is_none() => found = Some(*idx as usize),
            _ => return None,
        }
    }
    found
}

macro_rules! layout {
    ($ty:ident { $($f:ident: $name:expr, $kind:expr;)* } statics { $($s:ident: $sname:expr, $skind:expr;)* }) => {
        struct $ty {
            class: *mut ClassRt,
            $($f: usize,)*
            $($s: usize,)*
        }
        impl $ty {
            fn resolve(c: *mut ClassRt) -> Option<$ty> {
                let it = unsafe { &(*c).itraits };
                let ct = unsafe { &(*c).ctraits };
                Some($ty { class: c, $($f: slot_of(it, $name, $kind)?,)* $($s: slot_of(ct, $sname, $skind)?,)* })
            }
            /// bit k: slots 8k..8k+7 hold some of the fields
            #[allow(dead_code)]
            fn lines(&self) -> u64 {
                0 $(| 1u64 << (self.$f / 8).min(63))*
            }
        }
    };
}

layout! {
    Monster {
        is_giant: "isGiant", abi::K_BOOLEAN;
        x: "x", abi::K_NUMBER;
        y: "y", abi::K_NUMBER;
        leg_blit_frames: "legBlitFrames", abi::K_OBJECT;
        leg_blit_sheets: "legBlitSheets", abi::K_OBJECT;
        leg_xs: "legXs", abi::K_OBJECT;
        leg_ys: "legYs", abi::K_OBJECT;
        leg_optimal_xs: "legOptimalXs", abi::K_OBJECT;
        leg_optimal_ys: "legOptimalYs", abi::K_OBJECT;
        foot_blit_frames: "footBlitFrames", abi::K_OBJECT;
        id_giant_leg: "idMbpGiantLeg", abi::K_INT;
        id_reaver_leg: "idMbpReaverLeg", abi::K_INT;
        elbow_rot_xs: "elbowRotatedBasePosXs", abi::K_OBJECT;
        elbow_rot_ys: "elbowRotatedBasePosYs", abi::K_OBJECT;
        elbow_xs: "elbowActualPosXs", abi::K_OBJECT;
        elbow_ys: "elbowActualPosYs", abi::K_OBJECT;
        elbow_motion_angle: "elbowMotionAngle", abi::K_NUMBER;
        motion_angle: "motionAngle", abi::K_NUMBER;
        arm_blit_frames: "armBlitFrames", abi::K_OBJECT;
        lower_arm_blit_frames: "lowerArmBlitFrames", abi::K_OBJECT;
        lower_arm_motion_steps: "lowerArmMotionSteps", abi::K_OBJECT;
        speed_cos: "speedCos", abi::K_NUMBER;
        speed_sin: "speedSin", abi::K_NUMBER;
        speed_current: "speedCurrent", abi::K_NUMBER;
        time_since_last_leg_pull: "timeSinceLastLegPull", abi::K_NUMBER;
        next_leg_to_adjust: "nextLegToAdjust", abi::K_INT;
        is_killed: "isKilled", abi::K_BOOLEAN;
        is_killing_shot: "isKillingShotOnTheWay", abi::K_BOOLEAN;
        killing_shot_timer: "killingShotTimer", abi::K_INT;
        is_healing_stopped: "isHealingStopped", abi::K_BOOLEAN;
        healing_stop_time_left: "healingStopTimeLeft", abi::K_INT;
        hp: "hp", abi::K_OBJECT;
        hp_max: "hpMax", abi::K_OBJECT;
        hp_regen: "hpRegenPerMin", abi::K_OBJECT;
        armor_level: "armorLevel", abi::K_OBJECT;
        is_poisoned: "isPoisoned", abi::K_BOOLEAN;
        is_cursed: "isCursed", abi::K_BOOLEAN;
        is_frozen: "isFrozen", abi::K_BOOLEAN;
        is_slowed: "isSlowed", abi::K_BOOLEAN;
        is_stunned: "isStunned", abi::K_BOOLEAN;
        health_bar_time_left: "healthBarTimeLeft", abi::K_NUMBER;
        poison_damage_per_frame: "poisonDamagePerFrame", abi::K_NUMBER;
        poison_damage_suffered: "poisonDamageSuffered", abi::K_NUMBER;
        is_achi414: "isAchi414Triggered", abi::K_BOOLEAN;
        poison_time_left: "poisonTimeLeft", abi::K_NUMBER;
        is_poisoned_by_shrine: "isPoisonedByShrine", abi::K_BOOLEAN;
        poison_by_shrine_per_frame: "poisonDamageByShrinePerFrame", abi::K_NUMBER;
        poison_by_shrine_time_left: "poisonByShrineTimeLeft", abi::K_INT;
        curse_time_left: "curseTimeLeft", abi::K_NUMBER;
        freeze_time_left: "freezeTimeLeft", abi::K_NUMBER;
        stun_time_left: "stunTimeLeft", abi::K_NUMBER;
        slow_time_left: "slowTimeLeft", abi::K_NUMBER;
        is_slowed_by_shrine: "isSlowedByShrine", abi::K_BOOLEAN;
        slow_by_shrine_time_left: "slowByShrineTimeLeft", abi::K_INT;
        speed_max: "speedMax", abi::K_NUMBER;
        slow_ratio: "slowRatio", abi::K_NUMBER;
        is_swarmling: "isSwarmling", abi::K_BOOLEAN;
        swarm_timer: "swarmlingBodyDiffChangeTimer", abi::K_NUMBER;
        swarm_diff_x: "swarmlingBodyDiffX", abi::K_NUMBER;
        swarm_diff_y: "swarmlingBodyDiffY", abi::K_NUMBER;
        swarm_legs_frame: "swarmlingLegsFrame", abi::K_NUMBER;
        lower_arm_motion_speeds: "lowerArmMotionSpeeds", abi::K_OBJECT;
        distance_from_orb: "distanceFromOrb", abi::K_NUMBER;
        current_sector: "currentSector", abi::K_NUMBER;
        next_sector: "nextSector", abi::K_NUMBER;
        target_node: "targetNode", abi::K_OBJECT;
        carried_orblet: "carriedOrblet", abi::K_OBJECT;
        hp_for_sorting: "hpForSorting", abi::K_NUMBER;
        armor_for_sorting: "armorLevelForSorting", abi::K_NUMBER;
    }
    statics {
        giant_leg_ids: "giantLegIds", abi::K_OBJECT;
        reaver_leg_ids: "reaverLegIds", abi::K_OBJECT;
    }
}

layout! {
    ENumber {
        a: "a", abi::K_NUMBER;
        b: "b", abi::K_INT;
        c: "c", abi::K_NUMBER;
        d: "d", abi::K_NUMBER;
        e: "e", abi::K_NUMBER;
        f: "f", abi::K_NUMBER;
        h: "h", abi::K_NUMBER;
        i: "i", abi::K_NUMBER;
    }
    statics {}
}

/// 0: not looked up yet, 1: not usable, else a leaked ENumber
static mut ENUMBER: usize = 0;

/// The ENumber layout, if `o` is one (exactly).
#[inline(always)]
fn enumber(o: &Obj) -> Option<&'static ENumber> {
    unsafe {
        if ENUMBER > 1 {
            let m = &*(ENUMBER as *const ENumber);
            return (m.class == o.class).then_some(m);
        }
        if ENUMBER == 1 {
            return None;
        }
        let c = o.class;
        if c.is_null() || (*c).full_name != "com.giab.common.data::ENumber" {
            // something else: look again when an ENumber comes
            return None;
        }
        ENUMBER = match ENumber::resolve(c) {
            Some(m) => Box::into_raw(Box::new(m)) as usize,
            None => {
                eprintln!("[fast] ENumber is not laid out as expected: using the translated methods");
                1
            }
        };
        enumber(o)
    }
}

/// 0: not looked up yet, 1: not usable, else a leaked Monster
static mut MONSTER: usize = 0;

/// The Monster layout, if `o` is a Monster (exactly: no subclass).
#[inline(always)]
fn monster(o: &Obj) -> Option<&'static Monster> {
    unsafe {
        if MONSTER > 1 {
            let m = &*(MONSTER as *const Monster);
            return (m.class == o.class).then_some(m);
        }
        if MONSTER == 1 {
            return None;
        }
        let c = o.class;
        let ok = !c.is_null() && (*c).full_name == "com.giab.games.gccs.steam.entity::Monster";
        MONSTER = match ok.then(|| Monster::resolve(c)).flatten() {
            Some(m) => Box::into_raw(Box::new(m)) as usize,
            None => {
                eprintln!("[fast] Monster is not laid out as expected (class {}): using the translated methods", if c.is_null() { "?".into() } else { (*c).full_name.clone() });
                1
            }
        };
        monster(o)
    }
}

#[inline(always)]
fn boolean(v: Val) -> Option<bool> {
    v.is_bool().then(|| v.as_bool())
}

/// Pointers all different (arrays that must not be the same object).
#[inline(always)]
fn distinct(p: &[*const Vec<Val>]) -> bool {
    for i in 0..p.len() {
        for j in i + 1..p.len() {
            if p[i] == p[j] {
                return false;
            }
        }
    }
    true
}

// ------------------------------------------------------------------ Monster

/// Monster.adjustLegFrames(): the leg frames and sheets from the legs'
/// angles and distances to the body.
unsafe extern "C" fn adjust_leg_frames(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if let Some(job) = leg_job(this) {
        anim::run(Job::Leg(job), this);
        return abi::UNDEFINED;
    }
    note_fallback(0);
    anim::flush();
    orig(0)(env, this, argc, argv)
}

/// What adjustLegFrames reads, read now, and where it writes.
struct LegJob {
    frames: *mut Val,
    sheets: *mut Val,
    n: usize,
    x: f64,
    y: f64,
    lx: [f64; 6],
    ly: [f64; 6],
    id: Val,
    near2: f64,
}

#[inline(always)]
unsafe fn leg_job(this: u64) -> Option<LegJob> {
    let o = obj(this)?;
    let m = monster(o)?;
    let s = &o.slots;
    let giant = boolean(s[m.is_giant])?;
    let n = if giant { 6 } else { 4 };
    let x = dbl(s[m.x])?;
    let y = dbl(s[m.y])?;
    let frames = array(s[m.leg_blit_frames], n)?;
    let sheets = array(s[m.leg_blit_sheets], n)?;
    let xs = array(s[m.leg_xs], n)?;
    let ys = array(s[m.leg_ys], n)?;
    if !distinct(&[frames, sheets, xs, ys]) {
        return None;
    }
    let id = s[if giant { m.id_giant_leg } else { m.id_reaver_leg }];
    if !id.is_int() {
        return None;
    }
    let (mut lx, mut ly) = ([0.0; 6], [0.0; 6]);
    for i in 0..n {
        lx[i] = num(xs[i])?;
        ly[i] = num(ys[i])?;
    }
    let near2 = if giant { 26.0 * 26.0 } else { 24.0 * 24.0 };
    Some(LegJob { frames: frames.as_mut_ptr(), sheets: sheets.as_mut_ptr(), n, x, y, lx, ly, id, near2 })
}

/// adjustLegFrames: leg frames and sheets from where the legs are.
unsafe fn leg_run(j: &LegJob) {
    let (x, y) = (j.x, j.y);
    let id_plus = raw(j.id.as_i32() as f64 + 1000.0);
    for i in 0..j.n {
        let (lx, ly) = (j.lx[i], j.ly[i]);
        let mut f = angle_frame(atan2(ly - y, lx - x));
        if f > 31.0 {
            f -= 32.0;
        }
        *j.frames.add(i) = raw(f);
        let dy = ly - y;
        let dx = lx - x;
        *j.sheets.add(i) = if dy * dy + dx * dx < j.near2 { id_plus } else { j.id };
    }
}

/// Monster.adjustArmFrames(): elbow positions and arm frames.
unsafe extern "C" fn adjust_arm_frames(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if let Some(job) = arm_job(this) {
        anim::run(Job::Arm(job), this);
        return abi::UNDEFINED;
    }
    note_fallback(1);
    anim::flush();
    orig(1)(env, this, argc, argv)
}

/// What adjustArmFrames reads, read now, and where it writes.
struct ArmJob {
    ex: *mut Val,
    ey: *mut Val,
    arm: *mut Val,
    lower: *mut Val,
    giant: bool,
    x: f64,
    y: f64,
    ema: f64,
    ma: f64,
    rx: [f64; 4],
    ry: [f64; 4],
    steps: [f64; 4],
}

#[inline(always)]
unsafe fn arm_job(this: u64) -> Option<ArmJob> {
    let o = obj(this)?;
    let m = monster(o)?;
    let s = &o.slots;
    let giant = boolean(s[m.is_giant])?;
    let n = if giant { 4 } else { 2 };
    let x = dbl(s[m.x])?;
    let y = dbl(s[m.y])?;
    let ema = dbl(s[m.elbow_motion_angle])?;
    let ma = dbl(s[m.motion_angle])?;
    let ex = array(s[m.elbow_xs], n)?;
    let ey = array(s[m.elbow_ys], n)?;
    let rx = array(s[m.elbow_rot_xs], n)?;
    let ry = array(s[m.elbow_rot_ys], n)?;
    let arm = array(s[m.arm_blit_frames], n)?;
    let lower = array(s[m.lower_arm_blit_frames], n)?;
    let steps = array(s[m.lower_arm_motion_steps], n)?;
    if !distinct(&[ex, ey, rx, ry, arm, lower, steps]) {
        return None;
    }
    let mut j = ArmJob {
        ex: ex.as_mut_ptr(),
        ey: ey.as_mut_ptr(),
        arm: arm.as_mut_ptr(),
        lower: lower.as_mut_ptr(),
        giant,
        x,
        y,
        ema,
        ma,
        rx: [0.0; 4],
        ry: [0.0; 4],
        steps: [0.0; 4],
    };
    for i in 0..n {
        j.rx[i] = num(rx[i])?;
        j.ry[i] = num(ry[i])?;
        j.steps[i] = num(steps[i])?;
    }
    Some(j)
}

/// adjustArmFrames: elbows from the motion angles, arm frames from the elbows.
unsafe fn arm_run(j: &ArmJob) {
    let (x, y, ma) = (j.x, j.y, j.ma);
    let back = PI - j.ema + ma;
    let fwd = j.ema + ma;
    let elbow = |i: usize, ex: f64, ey: f64| {
        *j.ex.add(i) = raw(ex);
        *j.ey.add(i) = raw(ey);
        let mut f = angle_frame(atan2(ey - y, ex - x));
        if f > 31.0 {
            f -= 32.0;
        }
        *j.arm.add(i) = raw(f);
    };
    let lower_frame = |a: f64| modulo(49.0 + libm::floor(convertCoord_angle(a)), 32.0);
    let step = |i: usize| PI / 12.0 * sin(j.steps[i]);
    let e0 = (x + j.rx[0] + 2.0 * cos(back), y + j.ry[0] - 2.0 * sin(back));
    let e1 = (x + j.rx[1] + 2.0 * cos(fwd), y + j.ry[1] - 2.0 * sin(fwd));
    elbow(0, e0.0, e0.1);
    elbow(1, e1.0, e1.1);
    *j.lower.add(0) = lower_frame(ma + PI / 12.0 + step(0));
    *j.lower.add(1) = lower_frame(ma - PI / 12.0 + step(1));
    if j.giant {
        let e2 = (x + j.rx[2] + 4.0 * cos(back), y + j.ry[2] + 4.0 * sin(back));
        let e3 = (x + j.rx[3] + 4.0 * cos(fwd), y + j.ry[3] + 4.0 * sin(fwd));
        elbow(2, e2.0, e2.1);
        elbow(3, e3.0, e3.1);
        *j.lower.add(2) = lower_frame(ma + PI / 12.0 + step(2));
        *j.lower.add(3) = lower_frame(ma - PI / 12.0 + step(3));
    }
}

enum Job {
    Leg(LegJob),
    Arm(ArmJob),
}

impl Job {
    unsafe fn run(&self) {
        match self {
            Job::Leg(j) => leg_run(j),
            Job::Arm(j) => arm_run(j),
        }
    }
}

/// Deferred limb animation. adjustLegFrames and adjustArmFrames read only
/// the monster's own fields and write only its leg/arm frame arrays, which
/// nothing but IngameRenderer.renderMonsters reads (and the constructor,
/// of a monster not yet made). Their inputs are read when they are called;
/// the computing waits for flush(), which runs the jobs on several threads
/// and is called before renderMonsters, at the end of every game frame,
/// before a collection (no array may be freed while a job writes it) and
/// before any translated version of the two runs. Jobs of one monster go
/// to the same list, in the order made, so the last one wins as it would.
/// GCCS_SYNC_ANIM=1: compute at once.
mod anim {
    use super::Job;
    use std::sync::atomic::{AtomicBool, Ordering};

    const LISTS: usize = 32;
    static mut JOBS: [Vec<Job>; LISTS] = [const { Vec::new() }; LISTS];
    static PENDING: AtomicBool = AtomicBool::new(false);

    fn deferring() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| !crate::log::env_flag!("GCCS_SYNC_ANIM") && !crate::log::env_flag!("GCCS_FAST_VERIFY"))
    }

    #[inline]
    pub unsafe fn run(job: Job, this: u64) {
        if !deferring() {
            job.run();
            return;
        }
        let k = ((this >> 4) ^ (this >> 12)) as usize % LISTS;
        (*std::ptr::addr_of_mut!(JOBS))[k].push(job);
        PENDING.store(true, Ordering::Relaxed);
    }

    /// Run every job made so far.
    pub fn flush() {
        if !PENDING.swap(false, Ordering::Relaxed) {
            return;
        }
        let lists = crate::render::pool::SharedMut(unsafe { std::ptr::addr_of_mut!(JOBS) as *mut Vec<Job> });
        let total: usize = unsafe { lists.slice(0, LISTS) }.iter().map(|l| l.len()).sum();
        // (the jobs of one monster are in one list, in order)
        let work = |r: std::ops::Range<usize>| {
            for l in unsafe { lists.slice(r.start, r.len()) } {
                for j in l.iter() {
                    unsafe { j.run() };
                }
                l.clear();
            }
        };
        if total < 2000 {
            work(0..LISTS);
        } else {
            crate::render::pool::par_for(LISTS, 1, &work);
        }
    }
}

/// Before code that may read the monsters' limb frames (see anim).
pub fn flush_anim() {
    anim::flush();
}

/// The Monster class, once a monster was made (vm::alloc puts its object
/// in a slab: region.rs).
pub static MONSTER_CLASS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Monster's constructor: what it makes goes to the monster slabs.
unsafe extern "C" fn monster_ctor(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if let Some(o) = obj(this) {
        MONSTER_CLASS.store(o.class as usize, Ordering::Relaxed);
    }
    crate::region::enter();
    let r = orig(8)(env, this, argc, argv);
    crate::region::leave();
    r
}

/// IngameCreator.spawnMonster(monster): what it makes for the monster goes
/// to the monster slabs too.
unsafe extern "C" fn spawn_monster(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    crate::region::enter();
    let r = orig(9)(env, this, argc, argv);
    crate::region::leave();
    r
}

/// IngameRenderer.renderMonsters(): the limb frames are complete first.
unsafe extern "C" fn render_monsters(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    anim::flush();
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| !crate::log::env_flag!("GCCS_NO_FAST_RM")) {
        if let Some(r) = render_monsters_fast(Val(this)) {
            if std::env::var_os("GCCS_RM_CHECK").is_some() {
                rm_check(env, this, argc, argv);
            }
            return ret(r);
        }
        note_fallback(7);
    }
    orig(7)(env, this, argc, argv)
}

/// Monster.moveLeg(i): a new resting place for leg i.
unsafe extern "C" fn move_leg(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if argc >= 1 {
        let i = Val(*argv);
        if i.is_int() {
            if let Some(r) = move_leg_fast(this, i.as_i32()) {
                return r;
            }
        }
    }
    note_fallback(2);
    orig(2)(env, this, argc, argv)
}

#[inline(always)]
unsafe fn move_leg_fast(this: u64, i: i32) -> Option<u64> {
    if i < 0 {
        return None;
    }
    let k = i as usize;
    let o = obj(this)?;
    let m = monster(o)?;
    let giant = boolean(o.slots[m.is_giant])?;
    let s = &mut o.slots;
    let x = dbl(s[m.x])?;
    let y = dbl(s[m.y])?;
    let cs = dbl(s[m.speed_cos])?;
    let sn = dbl(s[m.speed_sin])?;
    let xs = array(s[m.leg_xs], k + 1)?;
    let ys = array(s[m.leg_ys], k + 1)?;
    let oxs = array(s[m.leg_optimal_xs], k + 1)?;
    let oys = array(s[m.leg_optimal_ys], k + 1)?;
    let ox = num(oxs[k])?;
    let oy = num(oys[k])?;
    let rnd = crate::builtins::math::random;
    if giant {
        let feet = array(s[m.foot_blit_frames], k + 1)?;
        if !distinct(&[xs, ys, oxs, oys, feet]) {
            return None;
        }
        xs[k] = raw(x + ox + 3.0 * cs + rnd() * 12.0 - 6.0);
        ys[k] = raw(y + oy + 3.0 * sn + rnd() * 12.0 - 6.0);
        feet[k] = raw(libm::floor(rnd() * 31.99));
    } else {
        if !distinct(&[xs, ys, oxs, oys]) {
            return None;
        }
        let cur = dbl(s[m.speed_current])?;
        let (c, r, h) = if i == 1 || i == 2 { (1.8, 8.0, 4.0) } else { (2.7, 6.0, 3.0) };
        xs[k] = raw(x + ox + c * cs / cur + rnd() * r - h);
        ys[k] = raw(y + oy + c * sn / cur + rnd() * r - h);
    }
    s[m.time_since_last_leg_pull] = raw(0.0);
    Some(abi::UNDEFINED)
}

/// Monster.selectLegToMove(): move the next leg in the cycle.
unsafe extern "C" fn select_leg_to_move(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if let Some(r) = select_leg_to_move_fast(env, this) {
        return r;
    }
    note_fallback(3);
    orig(3)(env, this, argc, argv)
}

#[inline(always)]
unsafe fn select_leg_to_move_fast(env: u64, this: u64) -> Option<u64> {
    let o = obj(this)?;
    let m = monster(o)?;
    let giant = boolean(o.slots[m.is_giant])?;
    let next = o.slots[m.next_leg_to_adjust];
    if !next.is_int() || next.as_i32() < 0 {
        return None;
    }
    let statics = &(*(*m.class).class_obj).slots;
    let ids = array(statics[if giant { m.giant_leg_ids } else { m.reaver_leg_ids }], next.as_i32() as usize + 1)?;
    let leg = ids[next.as_i32() as usize];
    if !leg.is_int() {
        return None;
    }
    // moveLeg itself (it can fall back to the translated one: the state
    // checked above is not changed by it). Methods of a class share its
    // scope, the `env` of both.
    let arg = [leg.0];
    let r = move_leg(env, this, 1, arg.as_ptr());
    if r == abi::EXC {
        return Some(r);
    }
    let o = obj(this)?;
    let n = o.slots[m.next_leg_to_adjust].as_i32().wrapping_add(1);
    o.slots[m.next_leg_to_adjust] = Val::int(n);
    if n > if giant { 5 } else { 3 } {
        o.slots[m.next_leg_to_adjust] = Val::int(0);
    }
    Some(abi::UNDEFINED)
}

// ------------------------------------------------------------------ verification

static CALLS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
/// calls that ran the translated method (checked runs only)
static FELL_BACK: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
/// calls on giants (checked runs only)
static GIANT: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

#[inline(always)]
fn note_fallback(k: usize) {
    if VERIFYING.load(Ordering::Relaxed) {
        FELL_BACK[k].fetch_add(1, Ordering::Relaxed);
    }
}
static VERIFYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static WRONG: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

struct Snap {
    slots: Vec<Val>,
    arrays: Vec<(*mut Obj, Vec<Val>)>,
    statics: Vec<Val>,
    rng: [u64; 2],
}

unsafe fn snap(this: u64) -> Option<Snap> {
    let o = obj(this)?;
    let mut arrays = vec![];
    let mut seen = vec![];
    let mut add = |v: Val| {
        if let Some(p) = v.as_obj() {
            let pp = p as *mut Obj;
            if let ObjKind::Array(a) = &(*pp).kind {
                if !seen.contains(&pp) {
                    seen.push(pp);
                    arrays.push((pp, a.clone()));
                }
            }
        }
    };
    for v in o.slots.iter() {
        add(*v);
    }
    let c = o.class;
    let statics: Vec<Val> = if c.is_null() || (*c).class_obj.is_null() { vec![] } else { (*(*c).class_obj).slots.to_vec() };
    for v in statics.iter() {
        add(*v);
    }
    Some(Snap { slots: o.slots.to_vec(), arrays, statics, rng: crate::builtins::math::rng_state() })
}

unsafe fn restore(this: u64, s: &Snap) {
    let o = obj(this).unwrap();
    o.slots.copy_from_slice(&s.slots);
    for (p, a) in &s.arrays {
        if let ObjKind::Array(x) = &mut (**p).kind {
            x.clear();
            x.extend_from_slice(a);
        }
    }
    let c = o.class;
    if !c.is_null() && !(*c).class_obj.is_null() {
        (*(*c).class_obj).slots.copy_from_slice(&s.statics);
    }
    crate::builtins::math::set_rng_state(s.rng);
}

fn differences(a: &Snap, b: &Snap) -> Vec<String> {
    let mut d = vec![];
    for (i, (x, y)) in a.slots.iter().zip(&b.slots).enumerate() {
        if x.0 != y.0 {
            d.push(format!("slot {i}: {:#x} vs {:#x}", x.0, y.0));
        }
    }
    for ((p, x), (_, y)) in a.arrays.iter().zip(&b.arrays) {
        if x.len() != y.len() {
            d.push(format!("array {:?}: length {} vs {}", p, x.len(), y.len()));
        }
        for (i, (u, v)) in x.iter().zip(y).enumerate() {
            if u.0 != v.0 {
                d.push(format!("array {:?}[{i}]: {:#x} vs {:#x}", p, u.0, v.0));
            }
        }
    }
    for (i, (x, y)) in a.statics.iter().zip(&b.statics).enumerate() {
        if x.0 != y.0 {
            d.push(format!("static {i}: {:#x} vs {:#x}", x.0, y.0));
        }
    }
    if a.rng != b.rng {
        d.push("random generator state".into());
    }
    d
}

unsafe fn verify(k: usize, fast: Imp, env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let Some(before) = snap(this) else { return orig(k)(env, this, argc, argv) };
    let args: Vec<u64> = (0..argc as usize).map(|i| *argv.add(i)).collect();
    let r1 = orig(k)(env, this, argc, args.as_ptr());
    let after1 = snap(this).unwrap();
    restore(this, &before);
    let r2 = fast(env, this, argc, args.as_ptr());
    let after2 = snap(this).unwrap();
    let n = CALLS[k].fetch_add(1, Ordering::Relaxed) + 1;
    if let (Some(o), Some(m)) = (obj(this), obj(this).and_then(|o| monster(o))) {
        if o.slots[m.is_giant].0 == abi::TRUE {
            GIANT[k].fetch_add(1, Ordering::Relaxed);
        }
    }
    let mut d = differences(&after1, &after2);
    if r1 != r2 {
        d.insert(0, format!("result {r1:#x} vs {r2:#x}"));
    }
    if after1.arrays.len() != after2.arrays.len() {
        d.push("different arrays".into());
    }
    if !d.is_empty() {
        let w = WRONG[k].fetch_add(1, Ordering::Relaxed) + 1;
        if w <= 20 {
            eprintln!("[fast] {} differs (call {n}): {}", ENTRIES[k].name, d.join("; "));
        }
    }
    if n.is_power_of_two() && n >= 1024 {
        eprintln!(
            "[fast] {}: {n} calls checked, {} differ ({} on giants, {} ran the translated method)",
            ENTRIES[k].name,
            WRONG[k].load(Ordering::Relaxed),
            GIANT[k].load(Ordering::Relaxed),
            FELL_BACK[k].load(Ordering::Relaxed)
        );
    }
    r2
}

// ------------------------------------------------------------------ whole-game check

/// GCCS_STATE_LOG=1: after every game frame, print a hash of the random
/// generator and of every value (numbers, booleans, strings, arrays, and
/// the fields of objects they hold, one level down) of every monster on
/// the field. Two runs that behave the same print the same lines; object
/// addresses are left out, so runs of different builds can be compared.
pub fn state_log(frame: u32) {
    flush_anim();
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| crate::log::env_flag!("GCCS_STATE_LOG")) {
        return;
    }
    let v = crate::vm::vm();
    let mut get = || -> Option<(Val, Val, Val)> {
        let ns = v.ns_public_uri("com.giab.games.gccs.steam");
        let gv = crate::props::get_global(v.intern("GV"), &crate::object::NsSpec::One(ns)).ok()??;
        let core = crate::props::get_public(gv, v.intern("ingameCore")).ok()?;
        let stats = crate::props::get_public(gv, v.intern("ingameStats")).ok()?;
        Some((crate::props::get_public(core, v.intern("monstersOnScene")).ok()?, stats, core))
    };
    let mut h = Hash(0xcbf29ce484222325);
    let rng = crate::builtins::math::rng_state();
    h.u64(rng[0]);
    h.u64(rng[1]);
    let mut n = 0;
    if let Some((list, stats, core)) = get() {
        // the battle's statistics, and the plain values the battle holds
        h.val(stats, 1);
        if let Some(c) = core.as_obj() {
            for x in c.slots.iter() {
                if !x.is_obj() {
                    h.val(*x, 0);
                }
            }
        }
        if let Some(ObjKind::Array(a)) = list.as_obj().map(|o| &o.kind) {
            n = a.len();
            for m in a.iter() {
                h.val(*m, 2);
            }
        }
    }
    eprintln!("[state] {frame} {n} {:016x}", h.0);
}

struct Hash(u64);

impl Hash {
    fn u64(&mut self, x: u64) {
        for b in x.to_le_bytes() {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
    fn val(&mut self, v: Val, depth: u32) {
        if let Some(s) = v.as_str() {
            self.u64(0x5354);
            for c in s.to_string_lossy().bytes() {
                self.u64(c as u64);
            }
            return;
        }
        let Some(o) = v.as_obj() else {
            self.u64(v.0);
            return;
        };
        // an object: its class and, if not too deep, what it holds
        let name = if o.class.is_null() { "" } else { unsafe { (*o.class).full_name.as_str() } };
        self.u64(name.len() as u64);
        for c in name.bytes() {
            self.u64(c as u64);
        }
        if depth == 0 {
            return;
        }
        if let ObjKind::Array(a) = &o.kind {
            self.u64(a.len() as u64);
            for x in a.iter() {
                self.val(*x, depth - 1);
            }
        }
        // monsters hold the field's nodes, other monsters etc.: one level
        // below a monster only plain values and arrays are followed
        let next = if depth >= 2 { 1 } else { 0 };
        // (in the ABC's order of the slots, whatever their layout)
        for i in 0..o.slots.len() {
            let k = if o.class.is_null() || matches!(o.kind, ObjKind::Class(_)) { i } else { o.class().itraits.place(i) };
            self.val(o.slots[k], next);
        }
    }
}

// ------------------------------------------------------------------ calls into the game

use crate::object::{NsSpec, Thrown, NS_PUBLIC};
use crate::props;

type RF<T> = Result<T, Thrown>;

/// The single binding called `name` of the class of `o` (instance traits).
fn binding_of(o: Val, name: &str) -> Option<(*mut Obj, Binding)> {
    let p = o.as_obj()? as *mut Obj;
    let c = unsafe { (*p).class };
    if c.is_null() {
        return None;
    }
    let n = crate::vm::vm().intern(name);
    let list = unsafe { (*c).itraits.by_name.get(&n)? };
    match &list[..] {
        [(_, b)] => Some((p, *b)),
        _ => None,
    }
}

/// o.name, as the runtime reads it.
fn get_field(o: Val, name: &str) -> RF<Val> {
    match binding_of(o, name) {
        Some((p, b)) => props::read_binding(o, p, &b),
        None => props::get_public(o, crate::vm::vm().intern(name)),
    }
}

/// o.name = x, as the runtime writes it.
fn set_field(o: Val, name: &str, x: Val) -> RF<()> {
    match binding_of(o, name) {
        Some((p, b)) => props::write_binding(o, p, &b, x, false),
        None => props::set_named(o, crate::vm::vm().intern(name), &NsSpec::One(NS_PUBLIC), x, None, false),
    }
}

/// o.name(args...)
fn call_on(o: Val, name: &str, args: &[Val]) -> RF<Val> {
    match binding_of(o, name) {
        Some((_, Binding::Method(m))) => props::call_method(&m, o, args),
        _ => props::call_public(o, name, args),
    }
}

/// A static member of the game's GV class.
fn gv(name: &str) -> RF<Val> {
    static mut GV: u64 = 0;
    let v = crate::vm::vm();
    unsafe {
        if GV == 0 {
            let ns = v.ns_public_uri("com.giab.games.gccs.steam");
            match props::get_global(v.intern("GV"), &NsSpec::One(ns))? {
                Some(g) => GV = g.0,
                None => return Err(crate::errors::throw_error(crate::errors::ErrKind::Reference, "Error #1065: Variable GV is not defined.")),
            }
        }
        props::get_public(Val(GV), v.intern(name))
    }
}

/// A value as a double, as the translated code converts an untyped one.
#[inline(always)]
fn to_f64(v: Val) -> RF<f64> {
    match num(v) {
        Some(d) => Ok(d),
        None => crate::conv::to_number(v),
    }
}

/// a[i] (an Array element, or what the runtime reads)
#[inline(always)]
fn elem_get(a: Val, i: i32) -> RF<Val> {
    if let Some(ObjKind::Array(x)) = a.as_obj().map(|o| &o.kind) {
        if i >= 0 && (i as usize) < x.len() {
            return Ok(x[i as usize]);
        }
    }
    props::get_rt(a, &NsSpec::One(NS_PUBLIC), Val::int(i))
}

/// a[i] = v
#[inline(always)]
fn elem_set(a: Val, i: i32, v: Val) -> RF<()> {
    if let Some(o) = a.as_obj() {
        if let ObjKind::Array(x) = &mut o.kind {
            if i >= 0 && (i as usize) < x.len() {
                x[i as usize] = v;
                return Ok(());
            }
        }
    }
    props::set_rt(a, &NsSpec::One(NS_PUBLIC), Val::int(i), v, false)
}

/// Cranelift's fmin (the translated Math.min of two numbers).
#[inline(always)]
fn clif_fmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a == b {
        f64::from_bits(a.to_bits() | b.to_bits())
    } else if a < b {
        a
    } else {
        b
    }
}

#[inline(always)]
fn ret(r: RF<Val>) -> u64 {
    match r {
        Ok(v) => v.0,
        Err(_) => abi::EXC,
    }
}

// ------------------------------------------------------------------ ENumber

/// ENumber.g(): the value.
unsafe extern "C" fn enumber_g(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    match obj(this).and_then(|o| enumber(o).map(|m| (o, m))) {
        Some((o, m)) => raw(enumber_value(o, m)).0,
        None => {
            note_fallback(4);
            orig(4)(env, this, argc, argv)
        }
    }
}

#[inline(always)]
fn enumber_value(o: &Obj, m: &ENumber) -> f64 {
    let s = &o.slots;
    let d = |i: usize| f64::from_bits(s[i].0);
    match s[m.b].as_i32() {
        0 => d(m.a) + d(m.c) - d(m.d),
        1 => d(m.a) + d(m.e) - d(m.f),
        _ => d(m.a) + d(m.h) - d(m.i),
    }
}

/// ENumber.s(v): store v under a fresh pair of random masks.
unsafe extern "C" fn enumber_s(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if argc >= 1 {
        let v = Val(*argv);
        if let (Some(o), Some(x)) = (obj(this), dbl(v)) {
            if let Some(m) = enumber(o) {
                if !x.is_nan() {
                    enumber_store(o, m, x);
                    return abi::UNDEFINED;
                }
            }
        }
    }
    note_fallback(5);
    orig(5)(env, this, argc, argv)
}

#[inline(always)]
fn enumber_store(o: &mut Obj, m: &ENumber, x: f64) {
    let s = &mut o.slots;
    let mut b = s[m.b].as_i32().wrapping_add(1);
    s[m.b] = Val::int(b);
    if b > 2 {
        b = 0;
        s[m.b] = Val::int(0);
    }
    let mask = || libm::floor(crate::builtins::math::random() * 100000.0) - 50000.0;
    let (p, q) = match b {
        0 => (m.c, m.d),
        1 => (m.e, m.f),
        _ => (m.h, m.i),
    };
    let u = mask();
    s[p] = raw(u);
    let w = mask();
    s[q] = raw(w);
    s[m.a] = raw(x - u + w);
}

/// en.g() for any value (the translated method when not an ENumber).
#[inline(always)]
fn en_get(v: Val) -> RF<f64> {
    if let Some(o) = v.as_obj() {
        if let Some(m) = enumber(o) {
            return Ok(enumber_value(o, m));
        }
    }
    to_f64(call_on(v, "g", &[])?)
}

/// en.s(x) for any value.
#[inline(always)]
fn en_set(v: Val, x: f64) -> RF<()> {
    if let Some(o) = v.as_obj() {
        if let Some(m) = enumber(o) {
            if !x.is_nan() {
                enumber_store(o, m, x);
                return Ok(());
            }
        }
    }
    call_on(v, "s", &[raw(x)]).map(|_| ())
}

// ------------------------------------------------------------------ Monster.doEnterFrame

/// Monster.doEnterFrame(frames): status effects, animation and movement
/// for `frames` game steps. Returns whether the monster is to be removed.
unsafe extern "C" fn monster_do_enter_frame(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    // the parameter is an int: the game passes a Number (1.0), which the
    // translated method converts (ToInt32); a whole number in range
    // converts to itself, anything else goes to the translated method
    let frames = if argc >= 1 { frames_arg(Val(*argv)) } else { None };
    if let Some(n) = frames {
        if let Some(o) = obj(this) {
            if let Some(m) = monster(o) {
                prefetch_monsters(this, m);
                return ret(do_enter_frame(env, Val(this), o as *mut Obj, m, n));
            }
        }
    }
    note_fallback(6);
    orig(6)(env, this, argc, argv)
}

#[inline(always)]
fn frames_arg(v: Val) -> Option<i32> {
    if v.is_int() {
        return Some(v.as_i32());
    }
    let d = dbl(v)?;
    let i = d as i32;
    (i as f64 == d).then_some(i)
}

unsafe fn do_enter_frame(env: u64, this: Val, p: *mut Obj, m: &Monster, n: i32) -> RF<Val> {
    // the slots are read afresh after every call into the game
    macro_rules! s {
        ($f:ident) => {
            (*p).slots[m.$f]
        };
    }
    macro_rules! d {
        ($f:ident) => {
            f64::from_bits((*p).slots[m.$f].0)
        };
    }
    macro_rules! i {
        ($f:ident) => {
            (*p).slots[m.$f].as_i32()
        };
    }
    macro_rules! b {
        ($f:ident) => {
            (*p).slots[m.$f].0 == abi::TRUE
        };
    }
    // methods of `this` (an exact Monster): their bindings, looked up once
    static mut CALLS: Vec<(&'static str, crate::object::MethodRef)> = Vec::new();
    macro_rules! call {
        ($name:expr) => {{
            let calls = &mut *std::ptr::addr_of_mut!(CALLS);
            match calls.iter().find(|(n, _)| *n == $name) {
                Some((_, mr)) => props::call_method(mr, this, &[])?,
                None => match binding_of(this, $name) {
                    Some((_, Binding::Method(mr))) => {
                        calls.push(($name, mr));
                        props::call_method(&mr, this, &[])?
                    }
                    _ => call_on(this, $name, &[])?,
                },
            }
        }};
    }
    let nf = n as f64;
    let two_pi = 2.0 * PI;

    if b!(is_killed) {
        call_on(gv("ingameDestroyer")?, "destroyMonsterEntity", &[this])?;
        return Ok(Val::TRUE);
    }
    'end: {
        if !(n > 0) {
            break 'end;
        }
        if b!(is_killing_shot) {
            s!(killing_shot_timer) = Val::int(i!(killing_shot_timer).wrapping_sub(n));
            if i!(killing_shot_timer) < 1 {
                s!(is_killing_shot) = Val::FALSE;
            }
        } else if b!(is_healing_stopped) {
            s!(healing_stop_time_left) = Val::int(i!(healing_stop_time_left).wrapping_sub(n));
            if i!(healing_stop_time_left) < 1 {
                s!(is_healing_stopped) = Val::FALSE;
            }
        } else if en_get(s!(hp_regen))? > 0.0 {
            let hp = s!(hp);
            let max = en_get(s!(hp_max))?;
            let now = en_get(s!(hp))?;
            let regen = en_get(s!(hp_regen))?;
            en_set(hp, clif_fmin(max, now + nf * regen / (30.0 * 60.0)))?;
        }
        if !(b!(is_poisoned) || b!(is_cursed) || b!(is_frozen) || b!(is_slowed)) {
            s!(health_bar_time_left) = raw(d!(health_bar_time_left) - 1.0);
        }
        if b!(is_poisoned) {
            let dmg = nf * d!(poison_damage_per_frame);
            s!(poison_damage_suffered) = raw(d!(poison_damage_suffered) + dmg);
            if d!(poison_damage_suffered) >= 10000.0 && !b!(is_achi414) {
                s!(is_achi414) = Val::TRUE;
                call_on(gv("ingameAchiCtrl")?, "checkAchi", &[Val::int(414), Val::TRUE, Val::TRUE])?;
            }
            let st = gv("ingameStats")?;
            let dd = to_f64(get_field(st, "damageDealt")?)?;
            set_field(gv("ingameStats")?, "damageDealt", raw(dd + dmg))?;
            let hp = s!(hp);
            en_set(hp, en_get(s!(hp))? - dmg)?;
            if en_get(s!(hp))? < 1.0 && !b!(is_killed) {
                let st = gv("ingameStats")?;
                let k = to_f64(get_field(st, "killsByPoison")?)?;
                set_field(st, "killsByPoison", raw(k + 1.0))?;
                call_on(gv("ingameDestroyer")?, "killMonster", &[this])?;
                return Ok(Val::TRUE);
            }
            s!(poison_time_left) = raw(d!(poison_time_left) - nf);
            if d!(poison_time_left) < 1.0 {
                s!(is_poisoned) = Val::FALSE;
                let st = gv("ingameStats")?;
                let k = to_f64(get_field(st, "poisonedMonstersOnTheField")?)?;
                set_field(st, "poisonedMonstersOnTheField", raw(k - 1.0))?;
                call!("setHealthBarStatus");
            }
        }
        if b!(is_poisoned_by_shrine) {
            let dmg = nf * d!(poison_by_shrine_per_frame);
            let hp = s!(hp);
            en_set(hp, en_get(s!(hp))? - dmg)?;
            if en_get(s!(hp))? < 1.0 && !b!(is_killed) {
                let st = gv("ingameStats")?;
                let k = to_f64(get_field(st, "killsByShrineVenom")?)?;
                set_field(st, "killsByShrineVenom", raw(k + 1.0))?;
                call_on(gv("ingameDestroyer")?, "killMonster", &[this])?;
                return Ok(Val::TRUE);
            }
            s!(poison_by_shrine_time_left) = Val::int(i!(poison_by_shrine_time_left).wrapping_sub(n));
            if i!(poison_by_shrine_time_left) < 1 {
                s!(is_poisoned_by_shrine) = Val::FALSE;
                call!("setHealthBarStatus");
            }
        }
        if b!(is_cursed) {
            s!(curse_time_left) = raw(d!(curse_time_left) - nf);
            if d!(curse_time_left) < 1.0 {
                s!(is_cursed) = Val::FALSE;
                call!("setHealthBarStatus");
            }
        }
        if b!(is_frozen) {
            s!(freeze_time_left) = raw(d!(freeze_time_left) - nf);
            if d!(freeze_time_left) < 1.0 {
                s!(is_frozen) = Val::FALSE;
                call_on(gv("vfxEngine")?, "createMonsterThawing", &[this])?;
                call!("setHealthBarStatus");
            }
            break 'end;
        }
        if b!(is_stunned) {
            s!(stun_time_left) = raw(d!(stun_time_left) - nf);
            if d!(stun_time_left) < 1.0 {
                s!(is_stunned) = Val::FALSE;
            }
            break 'end;
        }
        if b!(is_slowed) {
            s!(slow_time_left) = raw(d!(slow_time_left) - nf);
            if d!(slow_time_left) < 1.0 {
                s!(is_slowed) = Val::FALSE;
                let st = gv("ingameStats")?;
                let k = to_f64(get_field(st, "slowedMonstersOnTheField")?)?;
                set_field(st, "slowedMonstersOnTheField", raw(k - 1.0))?;
                let f = if b!(is_slowed_by_shrine) { 0.5 } else { 1.0 };
                s!(speed_current) = raw(d!(speed_max) * f);
                call!("adjustSpeedCosSin");
                call!("setHealthBarStatus");
            }
        }
        if b!(is_slowed_by_shrine) {
            s!(slow_by_shrine_time_left) = Val::int(i!(slow_by_shrine_time_left).wrapping_sub(n));
            if i!(slow_by_shrine_time_left) < 1 {
                s!(is_slowed_by_shrine) = Val::FALSE;
                let f = if b!(is_slowed) { d!(slow_ratio) } else { 1.0 };
                s!(speed_current) = raw(d!(speed_max) * f);
                call!("adjustSpeedCosSin");
                call!("setHealthBarStatus");
            }
        }
        let rnd = crate::builtins::math::random;
        if b!(is_swarmling) {
            if n > 0 {
                let t = d!(swarm_timer);
                s!(swarm_timer) = raw(t + 1.0);
                if t > 1.0 + rnd() * 2.0 {
                    s!(swarm_diff_x) = raw(rnd() * 1.0 - 0.5);
                    s!(swarm_diff_y) = raw(rnd() * 1.0 - 0.5);
                    s!(swarm_legs_frame) = raw(libm::floor(rnd() * 31.99));
                }
            }
        } else {
            let step = if b!(is_giant) { 0.035 } else { 0.18 };
            s!(elbow_motion_angle) = raw(d!(elbow_motion_angle) + step * nf);
            if d!(elbow_motion_angle) > two_pi {
                s!(elbow_motion_angle) = raw(d!(elbow_motion_angle) - two_pi);
            }
            let arms = if b!(is_giant) { 4 } else { 2 };
            for k in 0..arms {
                let steps = s!(lower_arm_motion_steps);
                let now = to_f64(elem_get(steps, k)?)?;
                let speed = to_f64(elem_get(s!(lower_arm_motion_speeds), k)?)?;
                elem_set(steps, k, raw(now + speed * nf))?;
                let steps = s!(lower_arm_motion_steps);
                if to_f64(elem_get(steps, k)?)? > two_pi {
                    let now = to_f64(elem_get(s!(lower_arm_motion_steps), k)?)?;
                    elem_set(steps, k, raw(now - two_pi))?;
                }
            }
        }
        let mut j = 0;
        while j < n {
            if !b!(is_swarmling) {
                s!(time_since_last_leg_pull) = raw(d!(time_since_last_leg_pull) + d!(speed_current));
                if d!(time_since_last_leg_pull) > 2.0 {
                    call!("selectLegToMove");
                }
            }
            let speed = d!(speed_current);
            s!(x) = raw(d!(x) + d!(speed_cos));
            s!(y) = raw(d!(y) + d!(speed_sin));
            s!(distance_from_orb) = raw(d!(distance_from_orb) - speed);
            s!(current_sector) = raw(libm::floor(d!(x) / 17.0) + libm::floor(d!(y) / 17.0) * 54.0);
            if d!(current_sector) == d!(next_sector) {
                let field = get_field(s!(target_node), "fieldId")?;
                if crate::conv::equals(s!(current_sector), field)? {
                    call_on(gv("ingameController")?, "monsterReachesTargetNode", &[this])?;
                } else {
                    call!("getNextPatrolSector");
                }
            }
            let orb = s!(carried_orblet);
            if !(orb.is_null() || orb.is_undef()) {
                set_field(s!(carried_orblet), "x", s!(x))?;
                set_field(s!(carried_orblet), "y", s!(y))?;
            }
            j += 1;
        }
        if !b!(is_swarmling) {
            call!("adjustLegFrames");
            call!("adjustArmFrames");
        }
        if b!(is_killed) {
            return Ok(Val::TRUE);
        }
    }
    s!(hp_for_sorting) = raw(en_get(s!(hp))?);
    s!(armor_for_sorting) = raw(en_get(s!(armor_level))?);
    let gone = en_get(s!(hp))? < 1.0 || d!(x).is_nan() || d!(y).is_nan();
    let _ = env;
    Ok(Val::bool(gone))
}

// ------------------------------------------------------------------ prefetching

/// The battle loop calls doEnterFrame on GV.ingameCore.monstersOnScene in
/// order. The monsters and what they hold are spread over far more memory
/// than the caches hold, so the ones a little further on are fetched while
/// this one runs: their objects 24 ahead, their slots 12 ahead, the
/// objects in their slots 6 ahead and those objects' contents 3 ahead
/// (each stage reads only what an earlier one fetched). Hints only: they
/// change no value.
unsafe fn prefetch_monsters(this: u64, m: &Monster) {
    static mut LIST: u64 = 0;
    static mut AT: usize = usize::MAX;
    static mut MISSES: u32 = 0;
    let list = |l: u64| -> Option<&'static Vec<Val>> {
        match &Val(l).as_obj()?.kind {
            ObjKind::Array(a) => Some(&*(a as *const Vec<Val>)),
            _ => None,
        }
    };
    let mut a = list(LIST);
    let next = AT.wrapping_add(1);
    let at = match a {
        Some(x) if x.get(next).is_some_and(|v| v.0 == this) => next,
        Some(x) if x.first().is_some_and(|v| v.0 == this) => 0,
        _ => {
            // look the list up again now and then (it may have been replaced)
            MISSES = MISSES.wrapping_add(1);
            if MISSES % 256 != 1 {
                return;
            }
            let core = gv("ingameCore").ok();
            LIST = core.and_then(|c| props::get_public(c, crate::vm::vm().intern("monstersOnScene")).ok()).map_or(0, |v| v.0);
            a = list(LIST);
            match a {
                Some(x) if x.first().is_some_and(|v| v.0 == this) => 0,
                _ => return,
            }
        }
    };
    AT = at;
    let a = a.unwrap_unchecked();
    if at == 0 {
        warm::start(a, m);
    }
    warm::progress(at);
    if warm::on() && crate::log::env_flag!("GCCS_WARM_ONLY") {
        return;
    }
    let obj_at = |k: usize| -> Option<*mut Obj> { a.get(at + k)?.as_obj().map(|o| o as *mut Obj) };
    #[inline(always)]
    unsafe fn pf<T>(p: *const T) {
        #[cfg(target_arch = "x86_64")]
        std::arch::x86_64::_mm_prefetch(p as *const i8, std::arch::x86_64::_MM_HINT_T0);
    }
    if let Some(o) = obj_at(24) {
        pf(o);
    }
    if let Some(o) = obj_at(12) {
        // the lines of the slots read (abi::HOT_SLOTS puts them together)
        static mut LINES: (usize, u64) = (0, 0);
        if LINES.0 != m.class as usize {
            LINES = (m.class as usize, m.lines());
        }
        if (*o).class == m.class {
            let s = (&(*o).slots).as_ptr() as *const u8;
            let mut b = LINES.1;
            while b != 0 {
                let k = b.trailing_zeros() as usize;
                b &= b - 1;
                pf(s.add(k * 64));
                pf(s.add(k * 64 + 63));
            }
        }
    }
    let held = [
        m.leg_xs, m.leg_ys, m.leg_blit_frames, m.leg_blit_sheets, m.leg_optimal_xs, m.leg_optimal_ys, m.elbow_xs, m.elbow_ys,
        m.elbow_rot_xs, m.elbow_rot_ys, m.arm_blit_frames, m.lower_arm_blit_frames, m.lower_arm_motion_steps,
        m.lower_arm_motion_speeds, m.hp, m.hp_max, m.hp_regen, m.armor_level,
    ];
    if let Some(o) = obj_at(6) {
        if (*o).class == m.class {
            for &i in &held {
                if let Some(x) = (*o).slots[i].as_obj() {
                    // (all of an object that is read is in its first line)
                    pf(x as *const Obj);
                }
            }
        }
    }
    if let Some(o) = obj_at(3) {
        if (*o).class == m.class {
            for &i in &held {
                if let Some(x) = (*o).slots[i].as_obj() {
                    match &x.kind {
                        ObjKind::Array(v) => pf(v.as_ptr()),
                        _ => pf(x.slots.as_ptr()),
                    }
                }
            }
        }
    }
}

/// Stop the warming threads (before a collection: what they read must stay
/// allocated while they read it).
pub fn stop_warm() {
    warm::stop();
}

/// Warming: the monster loop is one thread waiting on memory. A few helper
/// threads walk the list a little ahead of it and read what each monster's
/// doEnterFrame will read, so it is in the shared cache when the game gets
/// there. They only read, and read only objects the collector keeps (it
/// stops them first); anything derived from a value that may change under
/// them is only prefetched, which cannot fault. Values are never used:
/// the game computes exactly as before. GCCS_NO_WARM=1 turns it off.
mod warm {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
    use std::sync::{Condvar, Mutex, RwLock};

    /// monsters a helper may be ahead of the game (a few MB of data)
    fn window() -> usize {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| std::env::var("GCCS_WARM_WINDOW").ok().and_then(|s| s.parse().ok()).unwrap_or(1024))
    }
    static BEHIND: AtomicUsize = AtomicUsize::new(0);
    static DONE: AtomicUsize = AtomicUsize::new(0);
    /// monsters a helper takes at a time
    const CHUNK: usize = 16;

    struct Shared {
        /// the list as it stood when the loop started
        list: RwLock<Vec<u64>>,
        gen: Mutex<u64>,
        cv: Condvar,
        next: AtomicUsize,
        progress: AtomicUsize,
        len: AtomicUsize,
        stop: AtomicBool,
        active: AtomicUsize,
        /// Monster layout pointer and its line mask
        layout: AtomicUsize,
        lines: AtomicU64,
    }

    static S: Shared = Shared {
        list: RwLock::new(Vec::new()),
        gen: Mutex::new(0),
        cv: Condvar::new(),
        next: AtomicUsize::new(0),
        progress: AtomicUsize::new(0),
        len: AtomicUsize::new(0),
        stop: AtomicBool::new(true),
        active: AtomicUsize::new(0),
        layout: AtomicUsize::new(0),
        lines: AtomicU64::new(0),
    };

    fn helpers() -> usize {
        static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *N.get_or_init(|| {
            if crate::log::env_flag!("GCCS_NO_WARM") {
                return 0;
            }
            let n = std::env::var("GCCS_WARM_THREADS").ok().and_then(|s| s.parse().ok());
            // a quarter of the hardware threads, leaving the rest to the
            // game, the window and the renderer
            let n = n.unwrap_or_else(|| (std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4) / 4).min(4));
            for k in 0..n {
                let _ = std::thread::Builder::new().name(format!("warm-{k}")).spawn(helper);
            }
            n
        })
    }

    /// The loop starts: hand the helpers its list.
    pub fn start(list: &[Val], m: &Monster) {
        if helpers() == 0 || list.len() < 2 * window() {
            return;
        }
        stop();
        if crate::log::env_flag!("GCCS_WARM_STATS") {
            eprintln!("[warm] {} chunks, {} started behind the game", DONE.swap(0, Relaxed), BEHIND.swap(0, Relaxed));
        }
        {
            let mut l = S.list.write().unwrap();
            l.clear();
            l.extend(list.iter().map(|v| v.0));
        }
        S.layout.store(m as *const Monster as usize, Relaxed);
        S.lines.store(m.lines(), Relaxed);
        S.len.store(list.len(), Relaxed);
        S.progress.store(0, Relaxed);
        S.next.store(0, Relaxed);
        S.stop.store(false, Release);
        *S.gen.lock().unwrap() += 1;
        S.cv.notify_all();
    }

    pub fn on() -> bool {
        helpers() > 0
    }

    /// Where the game is (told every 16 monsters: the helpers read it
    /// all the time, and every store takes the line away from them).
    #[inline(always)]
    pub fn progress(at: usize) {
        if at % 16 == 0 {
            S.progress.store(at, Relaxed);
        }
    }

    /// Wait until no helper reads anything.
    pub fn stop() {
        // (the generation lock: a helper is counted active before it
        // looks at `stop`, see helper)
        drop(S.gen.lock().unwrap());
        S.stop.store(true, SeqCst);
        while S.active.load(SeqCst) != 0 {
            std::hint::spin_loop();
        }
    }

    fn helper() {
        let mut seen = 0u64;
        loop {
            {
                let mut g = S.gen.lock().unwrap();
                while *g == seen {
                    g = S.cv.wait(g).unwrap();
                }
                seen = *g;
                S.active.fetch_add(1, SeqCst);
            }
            if !S.stop.load(SeqCst) {
                let list = S.list.read().unwrap();
                unsafe { walk(&list) };
            }
            S.active.fetch_sub(1, SeqCst);
        }
    }

    #[inline(always)]
    unsafe fn pf<T>(p: *const T) {
        #[cfg(target_arch = "x86_64")]
        std::arch::x86_64::_mm_prefetch(p as *const i8, std::arch::x86_64::_MM_HINT_T0);
        #[cfg(not(target_arch = "x86_64"))]
        let _ = p;
    }

    #[inline(always)]
    unsafe fn load(p: *const u64) -> u64 {
        (*(p as *const AtomicU64)).load(Relaxed)
    }

    unsafe fn walk(list: &[u64]) {
        let len = S.len.load(Relaxed).min(list.len());
        let m = &*(S.layout.load(Relaxed) as *const Monster);
        let lines = S.lines.load(Relaxed);
        let held = [
            m.leg_xs, m.leg_ys, m.leg_blit_frames, m.leg_blit_sheets, m.leg_optimal_xs, m.leg_optimal_ys, m.elbow_xs, m.elbow_ys,
            m.elbow_rot_xs, m.elbow_rot_ys, m.arm_blit_frames, m.lower_arm_blit_frames, m.lower_arm_motion_steps,
            m.lower_arm_motion_speeds, m.hp, m.hp_max, m.hp_regen, m.armor_level,
        ];
        let mut sink = 0u64;
        loop {
            let i0 = S.next.fetch_add(CHUNK, Relaxed);
            if i0 >= len {
                break;
            }
            let mut spins = 0u32;
            DONE.fetch_add(1, Relaxed);
            if i0 < S.progress.load(Relaxed) {
                BEHIND.fetch_add(1, Relaxed);
            }
            while i0 > S.progress.load(Relaxed) + window() {
                if S.stop.load(Relaxed) {
                    return;
                }
                spins += 1;
                if spins % 64 == 0 {
                    std::thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
            if S.stop.load(Relaxed) {
                return;
            }
            for &v in &list[i0..(i0 + CHUNK).min(len)] {
                let Some(o) = Val(v).as_obj() else { continue };
                let o = o as *const Obj;
                if (*o).class != m.class {
                    continue;
                }
                let s = (*o).slots.as_ptr() as *const u64;
                let mut b = lines;
                while b != 0 {
                    let k = b.trailing_zeros() as usize;
                    b &= b - 1;
                    sink = sink.wrapping_add(load(s.add(k * 8)));
                }
                for &i in &held {
                    let x = Val(load(s.add(i)));
                    let Some(x) = x.as_obj() else { continue };
                    let x = x as *const Obj;
                    // the object (its first line holds what is read), then
                    // what it holds: only prefetched (it may be replaced)
                    sink = sink.wrapping_add((*x).class as u64);
                    match &(*x).kind {
                        ObjKind::Array(a) => {
                            let p = a.as_ptr();
                            pf(p);
                            pf((p as *const u8).wrapping_add(63));
                        }
                        _ => pf((*x).slots.as_ptr()),
                    }
                }
            }
        }
        std::hint::black_box(sink);
    }
}

// ------------------------------------------------------------------ IngameRenderer.renderMonsters
//
// The method draws every monster with copyPixels in a dozen passes over the
// lists of monsters, each pass testing every monster's _canRender. Here the
// passes are the same, in the same order, with the same arithmetic and the
// same copyPixels calls (the native function, with the same argument
// objects), but they go only through the monsters that are drawn.
//
// The method starts by clearing the two bitmaps it draws monsters into and
// computing every _canRender and monsterRenderFields again: until it draws
// into the third one (weather and health bars, not cleared), anything
// unexpected leaves it to the translated method, which then does all of it
// again from the start. Everything the last part needs is checked before
// it draws.

layout! {
    Rm {
        can_render: "_canRender", abi::K_BOOLEAN;
        x: "x", abi::K_NUMBER;
        y: "y", abi::K_NUMBER;
        current_sector: "currentSector", abi::K_NUMBER;
        sw_body: "idMbpSwarmlingBody", abi::K_INT;
        body_frame: "bodyBlittingFrame", abi::K_INT;
        sw_dx: "swarmlingBodyDiffX", abi::K_NUMBER;
        sw_dy: "swarmlingBodyDiffY", abi::K_NUMBER;
        sw_legs_frame: "swarmlingLegsFrame", abi::K_NUMBER;
        is_dark: "isDark", abi::K_BOOLEAN;
        is_frozen: "isFrozen", abi::K_BOOLEAN;
        is_cursed: "isCursed", abi::K_BOOLEAN;
        buff0: "extraRegenPerMinBuffAmount", abi::K_NUMBER;
        buff1: "banishmentManaBurnRatio", abi::K_NUMBER;
        buff2: "whenKilledResocketTowersRange", abi::K_INT;
        buff3: "whenKilledHealOthersHp", abi::K_NUMBER;
        buff4: "whenKilledSpawnHp", abi::K_NUMBER;
        buff5: "whenKilledBeaconSummonHp", abi::K_NUMBER;
        shield: "shield", abi::K_INT;
        g_foot: "idMbpGiantFoot", abi::K_INT;
        foot_frames: "footBlitFrames", abi::K_OBJECT;
        leg_xs: "legXs", abi::K_OBJECT;
        leg_ys: "legYs", abi::K_OBJECT;
        leg_sheets: "legBlitSheets", abi::K_OBJECT;
        leg_frames: "legBlitFrames", abi::K_OBJECT;
        r_body: "idMbpReaverBody", abi::K_INT;
        long_body: "longBodyDist", abi::K_NUMBER;
        motion_angle: "motionAngle", abi::K_NUMBER;
        r_arm_lower: "idMbpReaverArmLower", abi::K_INT;
        r_arm_upper: "idMbpReaverArmUpper", abi::K_INT;
        lower_arm_frames: "lowerArmBlitFrames", abi::K_OBJECT;
        arm_frames: "armBlitFrames", abi::K_OBJECT;
        elbow_xs: "elbowActualPosXs", abi::K_OBJECT;
        elbow_ys: "elbowActualPosYs", abi::K_OBJECT;
        r_head: "idMbpReaverHead", abi::K_INT;
        head_frame: "headBlittingFrame", abi::K_INT;
        head_x: "headPosX", abi::K_NUMBER;
        head_y: "headPosY", abi::K_NUMBER;
        g_body_lower: "idMbpGiantBodyLower", abi::K_INT;
        g_body_upper: "idMbpGiantBodyUpper", abi::K_INT;
        g_arm_lower1: "idMbpGiantArmLower1", abi::K_INT;
        g_arm_lower2: "idMbpGiantArmLower2", abi::K_INT;
        g_arm_upper1: "idMbpGiantArmUpper1", abi::K_INT;
        g_arm_upper2: "idMbpGiantArmUpper2", abi::K_INT;
        g_head: "idMbpGiantHead", abi::K_INT;
    }
    statics {}
}

layout! {
    Mc {
        can_render: "_canRender", abi::K_BOOLEAN;
        x: "x", abi::K_NUMBER;
        y: "y", abi::K_NUMBER;
        sheet: "sheetId", abi::K_INT;
        frame: "blitFrame", abi::K_INT;
        is_frozen: "isFrozen", abi::K_BOOLEAN;
    }
    statics {}
}

layout! {
    Sp {
        x: "x", abi::K_NUMBER;
        y: "y", abi::K_NUMBER;
        sheet: "sheetId", abi::K_INT;
        frame: "rotaFrame", abi::K_INT;
    }
    statics {}
}

layout! {
    Sh {
        particles: "particles", abi::K_OBJECT;
        cloud: "isInCloudForm", abi::K_BOOLEAN;
    }
    statics {}
}

pub static RM_DRAWS: AtomicU64 = AtomicU64::new(0);
pub static mut RM_COPY_MS: f64 = 0.0;

mod rm {
    use super::*;

    /// None: leave it to the translated method.
    pub type O<T> = Option<T>;

    /// A layout resolved once (the game thread only reads it).
    pub struct Cell<T>(pub std::sync::OnceLock<Option<(usize, T)>>);
    unsafe impl<T> Sync for Cell<T> {}
    unsafe impl<T> Send for Cell<T> {}

    /// A layout, resolved once for the class `c` (by its full name).
    pub fn layout<T>(cell: &'static Cell<T>, c: *mut ClassRt, name: &str, resolve: fn(*mut ClassRt) -> Option<T>) -> O<&'static T> {
        let (k, t) = cell
            .0
            .get_or_init(|| {
                if c.is_null() || unsafe { (*c).full_name != name } {
                    return None;
                }
                resolve(c).map(|t| (c as usize, t))
            })
            .as_ref()?;
        (*k == c as usize).then_some(t)
    }

    /// An object of exactly class `cls` (resolved from the first one met).
    pub fn of<T>(v: Val, cell: &'static Cell<T>, name: &str, resolve: fn(*mut ClassRt) -> Option<T>) -> O<(&'static mut Obj, &'static T)> {
        let o = v.as_obj()?;
        let l = layout(cell, o.class, name, resolve)?;
        Some((o, l))
    }

    /// An array index, as the runtime turns a value into one.
    #[inline(always)]
    pub fn idx(v: Val) -> O<usize> {
        if v.is_int() {
            let i = v.as_i32();
            return (i >= 0).then_some(i as usize);
        }
        let d = dbl(v)?;
        (d >= 0.0 && d < 4294967295.0 && d == d.trunc()).then_some(d as usize)
    }

    /// a[i] of an Array (not past its end).
    #[inline(always)]
    pub fn at(a: Val, i: usize) -> O<Val> {
        match &a.as_obj()?.kind {
            ObjKind::Array(x) => x.get(i).copied(),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn int(v: Val) -> O<i32> {
        v.is_int().then(|| v.as_i32())
    }

    /// The elements of an Array.
    pub fn items(a: Val) -> O<&'static [Val]> {
        match &a.as_obj()?.kind {
            ObjKind::Array(x) => Some(unsafe { &*(x.as_slice() as *const [Val]) }),
            _ => None,
        }
    }

    /// A Point's (x, y) (Coerce Point, then reading x and y).
    #[inline(always)]
    pub fn point(v: Val) -> O<(f64, f64)> {
        let o = v.as_obj()?;
        if o.class != crate::flash::cls().point {
            return None;
        }
        Some((dbl(*o.slots.first()?)?, dbl(*o.slots.get(1)?)?))
    }

    /// A Rectangle (Coerce Rectangle) and its (x, y).
    #[inline(always)]
    pub fn rect(v: Val) -> O<(Val, f64, f64)> {
        let o = v.as_obj()?;
        if o.class != crate::flash::cls().rectangle {
            return None;
        }
        Some((v, dbl(*o.slots.first()?)?, dbl(*o.slots.get(1)?)?))
    }

    /// A BitmapData.
    #[inline(always)]
    pub fn bitmap(v: Val) -> O<Val> {
        crate::flash::bitmapdata::bmp_q(v).ok().map(|_| v)
    }

    /// Statics and tables the method reads.
    pub struct Env {
        pub r6: Val,
        pub r19: Val,
        pub r7: Val,
        pub r8: Val,
        pub tomb: Val,
        pub freeze: Val,
        pub curse: Val,
        pub shields: bool,
        pub b7: std::cell::Cell<Option<*mut crate::flash::bitmapdata::BmpData>>,
        pub b8: std::cell::Cell<Option<*mut crate::flash::bitmapdata::BmpData>>,
    }

    impl Env {
        /// p.x = x; p.y = y (Number slots)
        #[inline(always)]
        pub fn set(p: Val, x: f64, y: f64) {
            let o = p.as_obj().unwrap();
            o.slots[0] = raw(x);
            o.slots[1] = raw(y);
        }

        /// dst.copyPixels(src, rect, r6, alpha, r19, true)
        #[inline(always)]
        pub fn copy(&self, dst: Val, src: Val, rect: Val, alpha: Val) -> O<()> {
            super::RM_DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let apt = if alpha.is_nullish() { Val::NULL } else { self.r19 };
            crate::flash::bitmapdata::copy_pixels(dst, &[src, rect, self.r6, alpha, apt, Val::TRUE]).ok().map(|_| ())
        }

        /// A sprite at (x, y) of sheet s frame f, as a monster's flags
        /// show it: tomb-plated (dark) or as it is, then frozen or cursed.
        pub fn part(&self, dst: Val, t: &Tables, s: usize, f: usize, x: f64, y: f64, dark: bool, frozen: bool, cursed: bool) -> O<()> {
            self.base(dst, t, s, f, x, y, dark)?;
            self.over(dst, t, s, f, x, y, frozen, cursed)
        }

        pub fn base(&self, dst: Val, t: &Tables, s: usize, f: usize, x: f64, y: f64, dark: bool) -> O<()> {
            let (r, rx, ry) = rect(at(at(t.r4, s)?, f)?)?;
            if dark {
                Env::set(self.r6, x, y);
                Env::set(self.r19, rx, ry);
                self.copy(dst, self.tomb, r, bitmap(at(t.r3, s)?)?)
            } else {
                self.copy_at(dst, bitmap(at(t.r3, s)?)?, r, x, y)
            }
        }

        /// dst.copyPixels(src, rect, r6, null, null, true) with r6 = (x, y),
        /// without going through r6: copyPixels reads back from a Point
        /// what was stored in it, the numbers as Number slots give them.
        /// (r6 is the method's own Point, which nothing else reads before
        /// it is set again.)
        #[inline(always)]
        pub fn copy_at(&self, dst: Val, src: Val, rect: Val, x: f64, y: f64) -> O<()> {
            let r = crate::flash::geom::rect_of(rect).ok()??;
            let dstb = self.dst_bmp(dst)?;
            crate::flash::bitmapdata::copy_pixels_merge(dst, dstb, src, r, (raw(x).numv(), raw(y).numv())).ok().map(|_| ())
        }

        /// The BitmapData of r7 or r8 (looked up once).
        #[inline(always)]
        fn dst_bmp(&self, dst: Val) -> O<&'static mut crate::flash::bitmapdata::BmpData> {
            let c = if dst == self.r7 { &self.b7 } else if dst == self.r8 { &self.b8 } else { return crate::flash::bitmapdata::bmp_q(dst).ok() };
            let p = match c.get() {
                Some(p) => p,
                None => {
                    let p = crate::flash::bitmapdata::bmp_q(dst).ok()? as *mut _;
                    c.set(Some(p));
                    p
                }
            };
            // (copyPixels fails on a disposed bitmap: bmp_q again then)
            if unsafe { (*p).disposed } {
                return crate::flash::bitmapdata::bmp_q(dst).ok();
            }
            Some(unsafe { &mut *p })
        }

        #[allow(clippy::too_many_arguments)]
        pub fn over(&self, dst: Val, t: &Tables, s: usize, f: usize, x: f64, y: f64, frozen: bool, cursed: bool) -> O<()> {
            let plate = if frozen {
                self.freeze
            } else if cursed {
                self.curse
            } else {
                return Some(());
            };
            let (r, rx, ry) = rect(at(at(t.r4, s)?, f)?)?;
            Env::set(self.r6, x, y);
            Env::set(self.r19, rx, ry);
            self.copy(dst, plate, r, bitmap(at(t.r3, s)?)?)
        }
    }

    /// r3, r4, r5: bitmaps, rectangles and base points of the sheets.
    #[derive(Clone, Copy)]
    pub struct Tables {
        pub r3: Val,
        pub r4: Val,
        pub r5: Val,
    }

    impl Tables {
        /// r5[s][f]: the frame's base point
        #[inline(always)]
        pub fn base(&self, s: usize, f: usize) -> O<(f64, f64)> {
            point(at(at(self.r5, s)?, f)?)
        }
    }
}

/// The six aura sprites of a monster's buffs (Prefs._drawMonsterSpecialAuras).
unsafe fn rm_buffs(e: &rm::Env, dst: Val, b: &rm::Tables, o: &Obj, l: &Rm, r21: f64) -> Option<()> {
    use rm::*;
    let s = &o.slots;
    let x = dbl(s[l.x])?;
    let y = dbl(s[l.y])?;
    let f = int(s[l.body_frame])?;
    let on = [
        dbl(s[l.buff0])? > 0.0,
        dbl(s[l.buff1])? > r21,
        int(s[l.buff2])? > 0,
        dbl(s[l.buff3])? > 0.0,
        dbl(s[l.buff4])? > 0.0,
        dbl(s[l.buff5])? > 0.0,
    ];
    for (k, on) in on.into_iter().enumerate() {
        if on {
            let f = idx(Val::int(f))?;
            let (px, py) = b.base(k, f)?;
            Env::set(e.r6, x - px, y - py);
            let (r, _, _) = rect(at(at(b.r4, k)?, f)?)?;
            e.copy(dst, bitmap(at(b.r3, k)?)?, r, Val::NULL)?;
        }
    }
    Some(())
}

/// rm_buffs with the monster's values read already (`on`: bit k = aura k).
unsafe fn rm_buffs_at(e: &rm::Env, dst: Val, b: &rm::Tables, x: f64, y: f64, f: i32, on: u8) -> Option<()> {
    use rm::*;
    for k in 0..6 {
        if on & (1 << k) != 0 {
            let f = idx(Val::int(f))?;
            let (px, py) = b.base(k, f)?;
            Env::set(e.r6, x - px, y - py);
            let (r, _, _) = rect(at(at(b.r4, k)?, f)?)?;
            e.copy(dst, bitmap(at(b.r3, k)?)?, r, Val::NULL)?;
        }
    }
    Some(())
}

/// One sprite of a drawn monster: sheet, frame and where it goes.
#[derive(Clone, Copy, Default)]
struct Part {
    s: u32,
    f: u32,
    x: f64,
    y: f64,
}

const RV_DARK: u8 = 1;
const RV_FROZEN: u8 = 2;
const RV_CURSED: u8 = 4;
/// a second body sprite (long body)
const RV_LONG: u8 = 8;
/// a shield to draw (shield > 0)
const RV_SHIELD: u8 = 16;

/// What renderMonsters' reaver passes read of a drawn reaver.
#[derive(Clone, Copy, Default)]
struct Rv {
    legs: [Part; 4],
    body: Part,
    long: Part,
    arms: [Part; 4],
    head: Part,
    x: f64,
    y: f64,
    /// bodyBlittingFrame as the aura pass reads it (an int)
    buff_f: i32,
    bits: u8,
    buffs: u8,
}

impl Rv {
    #[inline(always)]
    fn flags(&self) -> (bool, bool, bool) {
        (self.bits & RV_DARK != 0, self.bits & RV_FROZEN != 0, self.bits & RV_CURSED != 0)
    }
}

/// A sheet or frame number kept in a record (u32: what the tables can index).
#[inline(always)]
fn small(i: usize) -> Option<u32> {
    u32::try_from(i).ok()
}

/// The reavers' records: the same reads, checks and arithmetic as the
/// passes made of them (legs only when they are drawn, auras only when
/// they are), None where a pass would give up.
unsafe fn rv_one(o: &Obj, mbp: &rm::Tables, legs: bool, auras: bool, r21: f64) -> Option<Rv> {
    use rm::*;
    let l = rm::layout(&RM, o.class, MONSTER_NAME, Rm::resolve)?;
    let s = &o.slots;
    let mut r = Rv::default();
    let (dark, frozen, cursed) = (boolean(s[l.is_dark])?, boolean(s[l.is_frozen])?, boolean(s[l.is_cursed])?);
    r.bits = (dark as u8) * RV_DARK | (frozen as u8) * RV_FROZEN | (cursed as u8) * RV_CURSED;
    let elem_n = |a: Val, i: usize| -> Option<f64> { num(at(a, i)?) };
    let part = |sh: usize, f: usize, x: f64, y: f64| -> Option<Part> { Some(Part { s: small(sh)?, f: small(f)?, x, y }) };
    if legs {
        for j in 0..4 {
            let sh = idx(at(s[l.leg_sheets], j)?)?;
            let f = idx(at(s[l.leg_frames], j)?)?;
            let (bx, by) = mbp.base(sh, f)?;
            let px = elem_n(s[l.leg_xs], j)? - bx;
            let py = elem_n(s[l.leg_ys], j)? - by;
            r.legs[j] = part(sh, f, px, py)?;
        }
    }
    // body
    let (x, y) = (dbl(s[l.x])?, dbl(s[l.y])?);
    let (b, f) = (idx(s[l.r_body])?, idx(s[l.body_frame])?);
    let (bx, by) = mbp.base(b, f)?;
    r.body = part(b, f, x - bx, y - by)?;
    let d = dbl(s[l.long_body])?;
    if d > 1.0 {
        let a = dbl(s[l.motion_angle])?;
        r.long = part(b, f, (x - d * cos(a)) - bx, (y - d * sin(a)) - by)?;
        r.bits |= RV_LONG;
    }
    r.x = x;
    r.y = y;
    if auras {
        r.buff_f = int(s[l.body_frame])?;
        let on = [
            dbl(s[l.buff0])? > 0.0,
            dbl(s[l.buff1])? > r21,
            int(s[l.buff2])? > 0,
            dbl(s[l.buff3])? > 0.0,
            dbl(s[l.buff4])? > 0.0,
            dbl(s[l.buff5])? > 0.0,
        ];
        for (k, on) in on.into_iter().enumerate() {
            r.buffs |= (on as u8) << k;
        }
    }
    // arms
    let (lo, up) = (int(s[l.r_arm_lower])?, int(s[l.r_arm_upper])?);
    let parts = [(lo, l.lower_arm_frames, 0usize), (lo + 1000, l.lower_arm_frames, 1), (up, l.arm_frames, 0), (up + 1000, l.arm_frames, 1)];
    for (k, &(sheet, frames, i)) in parts.iter().enumerate() {
        let sh = idx(Val::int(sheet))?;
        let f = idx(at(s[frames], i)?)?;
        let (bx, by) = mbp.base(sh, f)?;
        r.arms[k] = part(sh, f, elem_n(s[l.elbow_xs], i)? - bx, elem_n(s[l.elbow_ys], i)? - by)?;
    }
    // head and shield
    let (h, f) = (idx(s[l.r_head])?, idx(s[l.head_frame])?);
    let (bx, by) = mbp.base(h, f)?;
    let px = (dbl(s[l.x])? + dbl(s[l.head_x])?) - bx;
    let py = (dbl(s[l.y])? + dbl(s[l.head_y])?) - by;
    r.head = part(h, f, px, py)?;
    if int(s[l.shield])? > 0 {
        r.bits |= RV_SHIELD;
    }
    Some(r)
}

/// rv_one for every drawn reaver, on the render pool.
unsafe fn rv_gather(reavers: &[*mut Obj], mbp: &rm::Tables, legs: bool, auras: bool, r21: f64) -> Option<Vec<Rv>> {
    let n = reavers.len();
    let mut out: Vec<Rv> = vec![Rv::default(); n];
    let failed = std::sync::atomic::AtomicBool::new(false);
    let to = crate::render::pool::SharedMut(out.as_mut_ptr());
    let from = crate::render::pool::SharedMut(reavers.as_ptr() as *mut *mut Obj);
    let mbp = *mbp;
    let work = |range: std::ops::Range<usize>| {
        let (to, from) = (&to, &from);
        for i in range {
            match rv_one(&**from.0.add(i), &mbp, legs, auras, r21) {
                Some(r) => *to.0.add(i) = r,
                None => failed.store(true, Ordering::Relaxed),
            }
        }
    };
    if std::env::var_os("GCCS_RM_SERIAL").is_some() {
        work(0..n);
    } else {
        crate::render::pool::par_for(n, 256, &work);
    }
    (!failed.load(Ordering::Relaxed)).then_some(out)
}

static RM: rm::Cell<Rm> = rm::Cell(std::sync::OnceLock::new());
static MC: rm::Cell<Mc> = rm::Cell(std::sync::OnceLock::new());
static SP: rm::Cell<Sp> = rm::Cell(std::sync::OnceLock::new());
static SH: rm::Cell<Sh> = rm::Cell(std::sync::OnceLock::new());

const MONSTER_NAME: &str = "com.giab.games.gccs.steam.entity::Monster";

/// The monsters of a list, each of exactly the Monster class.
fn rm_list(l: Val) -> Option<Vec<&'static mut Obj>> {
    let a = rm::items(l)?;
    let mut out = Vec::with_capacity(a.len());
    for &v in a {
        let (o, _) = rm::of(v, &RM, MONSTER_NAME, Rm::resolve)?;
        out.push(o);
    }
    Some(out)
}

/// IngameRenderer.renderMonsters(), or None (nothing drawn into the
/// third bitmap yet) to leave it to the translated method.
unsafe fn render_monsters_fast(this: Val) -> Option<RF<Val>> {
    use rm::*;
    let vm = crate::vm::vm();
    let get = |o: Val, n: &str| get_field(o, n).ok();
    // the class objects, by name (one class of that name)
    let class = |n: &str| -> Option<Val> {
        let suffix = format!("::{n}");
        let mut it = vm.classes_by_name.iter().filter(|(k, _)| k.ends_with(&suffix) || k.as_str() == n);
        let (_, &c) = it.next()?;
        if it.next().is_some() || (*c).class_obj.is_null() {
            return None;
        }
        Some(Val::obj((*c).class_obj))
    };
    let bank = class("SpriteSheetBank")?;
    let prefs = class("Prefs")?;
    let cls_this = Val::obj((*this.as_obj()?.class).class_obj);
    let tables = |a: &str, b: &str, c: &str| -> Option<Tables> { Some(Tables { r3: get(bank, a)?, r4: get(bank, b)?, r5: get(bank, c)? }) };
    let mbp = tables("mbpBmpds", "mbpRects", "mbpBasePts")?;
    let r6 = props::construct(crate::flash::cls().point, &[Val::int(0), Val::int(0)]).ok()?;
    let cnt = get(this, "cnt")?;
    let r7 = bitmap(get(cnt, "bmpdMonsters1AndVfxLow")?)?;
    let r8 = bitmap(get(cnt, "bmpdMonsters2")?)?;
    let r9 = bitmap(get(cnt, "bmpdWeatherAndHealthBars")?)?;
    let scene = get(cls_this, "rectScene")?;
    call_on(r7, "fillRect", &[scene, Val::int(0)]).ok()?;
    call_on(r8, "fillRect", &[scene, Val::int(0)]).ok()?;
    // monsterRenderFields[0 .. 36*58] = 0
    let fields_v = get(cls_this, "monsterRenderFields")?;
    let fields = match &mut fields_v.as_obj()?.kind {
        ObjKind::Array(a) if a.len() >= 36 * 58 => a,
        _ => return None,
    };
    for v in fields[..36 * 58].iter_mut() {
        *v = Val::int(0);
    }
    let core = get(this, "core")?;
    // _canRender: on the field, as many per tile as Prefs allow
    let mut visible = |list: &str, limit: &str| -> Option<(Val, Vec<&'static mut Obj>, Vec<*mut Obj>)> {
        let lv = get(core, list)?;
        let mut all = rm_list(lv)?;
        let limit = num(get(prefs, limit)?)?;
        let mut shown = vec![];
        for o in all.iter_mut() {
            let l = rm::layout(&RM, o.class, MONSTER_NAME, Rm::resolve)?;
            let x = dbl(o.slots[l.x])?;
            let y = dbl(o.slots[l.y])?;
            // monsterRenderFields[currentSector]++ < limit
            let on = if x > 0.0 && y > 0.0 && y < 610.0 && x < (17 * 54 + 17) as f64 {
                let cs = idx(o.slots[l.current_sector])?;
                let old = num(*fields.get(cs)?)?;
                fields[cs] = raw(old + 1.0);
                old < limit
            } else {
                true
            };
            o.slots[l.can_render] = Val::bool(on);
            if on {
                shown.push(&**o as *const Obj as *mut Obj);
            }
        }
        Some((lv, all, shown))
    };
    let t_vis = crate::clock::now_ms();
    let (giants_v, _, giants) = visible("monstersOnSceneGiant", "_giantRenderLimitPerTile")?;
    let (reavers_v, _, reavers) = visible("monstersOnSceneReaver", "_reaverRenderLimitPerTile")?;
    let (_, swarm_all, _) = visible("monstersOnSceneSwarmling", "_swarmlingRenderLimitPerTile")?;
    let t_vis_end = crate::clock::now_ms();
    let buff_sw = tables("buffSwBmpds", "buffSwRects", "buffSwBasePts")?;
    let shadow_t = tables("shadowParticeBmpds", "shadowParticeRects", "shadowParticeBasePts")?;
    let r19 = props::construct(crate::flash::cls().point, &[Val::int(0), Val::int(0)]).ok()?;
    let r21 = if crate::conv::to_bool(get(core, "isEndurance")?) { 0.02 } else { 0.0 };
    let r22 = crate::conv::to_bool(get(prefs, "_drawMonsterLegs")?);
    let r23 = crate::conv::to_bool(get(prefs, "_drawMonsterSpecialAuras")?);
    let shields = crate::conv::to_bool(get(prefs, "_drawShieldBubbles")?);
    let e = Env {
        r6,
        r19,
        r7,
        r8,
        tomb: bitmap(get(bank, "bmpdTombPlate")?)?,
        freeze: bitmap(get(bank, "bmpdFreezePlate")?)?,
        curse: bitmap(get(bank, "bmpdCursePlate")?)?,
        shields,
        b7: std::cell::Cell::new(None),
        b8: std::cell::Cell::new(None),
    };
    let m = |o: &Obj| -> Option<&'static Rm> { rm::layout(&RM, o.class, MONSTER_NAME, Rm::resolve) };
    let flags = |o: &Obj, l: &Rm| -> Option<(bool, bool, bool)> { Some((boolean(o.slots[l.is_dark])?, boolean(o.slots[l.is_frozen])?, boolean(o.slots[l.is_cursed])?)) };
    let elem_n = |a: Val, i: usize| -> Option<f64> { num(at(a, i)?) };
    // everything the reaver passes read of each drawn reaver, read once and
    // on several threads (nothing changes a monster while this method runs)
    let t_g = crate::clock::now_ms();
    let rv = rv_gather(&reavers, &mbp, r22, r23, r21)?;
    unsafe { RM_COPY_MS = crate::clock::now_ms() - t_g };
    let shield = |dst: Val, o: &Obj, l: &Rm, d: f64, bmp: &str, rect_n: &str| -> Option<()> {
        if int(o.slots[l.shield])? > 0 && e.shields {
            Env::set(e.r6, dbl(o.slots[l.x])? - d, dbl(o.slots[l.y])? - d);
            e.copy(dst, get(cls_this, bmp)?, get(cls_this, rect_n)?, Val::NULL)?;
        }
        Some(())
    };

    // swarmlings (every one may have its shield drawn)
    for o in swarm_all.iter() {
        let l = m(o)?;
        let s = &o.slots;
        if boolean(s[l.can_render])? {
            let (x, y) = (dbl(s[l.x])?, dbl(s[l.y])?);
            let sb = idx(s[l.sw_body])?;
            let bf = idx(s[l.body_frame])?;
            let (bx, by) = mbp.base(sb, bf)?;
            let px = crate::builtins::math::round((x + dbl(s[l.sw_dx])?) - bx);
            let py = crate::builtins::math::round((y + dbl(s[l.sw_dy])?) - by);
            if r22 {
                let (r, _, _) = rect(at(at(mbp.r4, 0)?, idx(s[l.sw_legs_frame])?)?)?;
                Env::set(e.r6, px, py);
                e.copy(r7, bitmap(at(mbp.r3, 0)?)?, r, Val::NULL)?;
            }
            let (dark, frozen, cursed) = flags(o, l)?;
            e.part(r7, &mbp, sb, bf, px, py, dark, frozen, cursed)?;
            if r23 {
                rm_buffs(&e, r7, &buff_sw, o, l, r21)?;
            }
        }
        shield(r7, o, l, 16.0, "bmpdShieldSwarmling", "vRectShieldSwarmling")?;
    }
    let same = |v: &str, was: Val| -> Option<()> { (get(core, v)? == was).then_some(()) };
    if r22 {
        // giants' feet
        same("monstersOnSceneGiant", giants_v)?;
        for &p in giants.iter() {
            let o = &*p;
            let l = m(o)?;
            let s = &o.slots;
            let (dark, frozen, cursed) = flags(o, l)?;
            let gf = idx(s[l.g_foot])?;
            for j in 0..6 {
                let f = idx(at(s[l.foot_frames], j)?)?;
                let (bx, by) = mbp.base(gf, f)?;
                let px = elem_n(s[l.leg_xs], j)? - bx;
                let py = elem_n(s[l.leg_ys], j)? - by;
                e.part(r7, &mbp, gf, f, px, py, dark, frozen, cursed)?;
            }
        }
        // reavers' legs
        same("monstersOnSceneReaver", reavers_v)?;
        for r in rv.iter() {
            let (dark, frozen, cursed) = r.flags();
            for p in r.legs.iter() {
                e.part(r7, &mbp, p.s as usize, p.f as usize, p.x, p.y, dark, frozen, cursed)?;
            }
        }
    }
    // meat chunks
    {
        let meat = tables("meatChunkBmpds", "meatChunkRects", "meatChunkBasePts")?;
        let chunks = items(get(core, "meatChunks")?)?;
        for &v in chunks {
            let (o, l) = of(v, &MC, "com.giab.games.gccs.steam.entity::MeatChunk", Mc::resolve)?;
            let s = &o.slots;
            if !boolean(s[l.can_render])? {
                continue;
            }
            let (sh, f) = (idx(s[l.sheet])?, idx(s[l.frame])?);
            let (bx, by) = meat.base(sh, f)?;
            let (px, py) = (dbl(s[l.x])? - bx, dbl(s[l.y])? - by);
            if boolean(s[l.is_frozen])? {
                e.over(r7, &meat, sh, f, px, py, true, false)?;
            } else {
                e.base(r7, &meat, sh, f, px, py, false)?;
            }
        }
    }
    let buff_nr = tables("buffNrBmpds", "buffNrRects", "buffNrBasePts")?;
    if r22 {
        // giants' legs
        same("monstersOnSceneGiant", giants_v)?;
        for &p in giants.iter() {
            let o = &*p;
            let l = m(o)?;
            let s = &o.slots;
            let (dark, frozen, cursed) = flags(o, l)?;
            for j in 0..6 {
                let sh = idx(at(s[l.leg_sheets], j)?)?;
                let f = idx(at(s[l.leg_frames], j)?)?;
                let (bx, by) = mbp.base(sh, f)?;
                let px = elem_n(s[l.leg_xs], j)? - bx;
                let py = elem_n(s[l.leg_ys], j)? - by;
                e.part(r7, &mbp, sh, f, px, py, dark, frozen, cursed)?;
            }
        }
    }
    // reavers' bodies
    same("monstersOnSceneReaver", reavers_v)?;
    for r in rv.iter() {
        let (dark, frozen, cursed) = r.flags();
        let b = r.body;
        e.part(r7, &mbp, b.s as usize, b.f as usize, b.x, b.y, dark, frozen, cursed)?;
        if r.bits & RV_LONG != 0 {
            let q = r.long;
            e.part(r7, &mbp, q.s as usize, q.f as usize, q.x, q.y, dark, frozen, cursed)?;
        }
        if r23 {
            rm_buffs_at(&e, r7, &buff_nr, r.x, r.y, r.buff_f, r.buffs)?;
        }
    }
    // reavers' arms: lower and upper, both sides
    for r in rv.iter() {
        let (dark, frozen, cursed) = r.flags();
        for p in r.arms.iter() {
            e.base(r7, &mbp, p.s as usize, p.f as usize, p.x, p.y, dark)?;
        }
        for p in r.arms.iter() {
            e.over(r7, &mbp, p.s as usize, p.f as usize, p.x, p.y, frozen, cursed)?;
        }
    }
    // reavers' heads and shields
    for r in rv.iter() {
        let (dark, frozen, cursed) = r.flags();
        if !(dark || frozen || cursed) {
            let h = r.head;
            e.base(r7, &mbp, h.s as usize, h.f as usize, h.x, h.y, false)?;
        }
        if r.bits & RV_SHIELD != 0 && e.shields {
            Env::set(e.r6, r.x - 32.0, r.y - 32.0);
            e.copy(r7, get(cls_this, "bmpdShieldReaver")?, get(cls_this, "vRectShieldReaver")?, Val::NULL)?;
        }
    }
    // giants
    let buff_gi = tables("buffGiBmpds", "buffGiRects", "buffGiBasePts")?;
    same("monstersOnSceneGiant", giants_v)?;
    for &p in giants.iter() {
        let o = &*p;
        let l = m(o)?;
        let s = &o.slots;
        let (dark, frozen, cursed) = flags(o, l)?;
        let (x, y) = (dbl(s[l.x])?, dbl(s[l.y])?);
        let bf = idx(s[l.body_frame])?;
        let bl = idx(s[l.g_body_lower])?;
        let (bx, by) = mbp.base(bl, bf)?;
        e.part(r8, &mbp, bl, bf, x - bx, y - by, dark, frozen, cursed)?;
        // arms and the upper body, in the order they are drawn
        let (l1, u1, l2, u2) = (int(s[l.g_arm_lower1])?, int(s[l.g_arm_upper1])?, int(s[l.g_arm_lower2])?, int(s[l.g_arm_upper2])?);
        let bu = idx(s[l.g_body_upper])?;
        let arm = |sheet: i32, frames: usize, i: usize| -> Option<(usize, usize, f64, f64)> {
            let sh = idx(Val::int(sheet))?;
            let f = idx(at(s[frames], i)?)?;
            let (bx, by) = mbp.base(sh, f)?;
            Some((sh, f, elem_n(s[l.elbow_xs], i)? - bx, elem_n(s[l.elbow_ys], i)? - by))
        };
        let body = || -> Option<(usize, usize, f64, f64)> {
            let (bx, by) = mbp.base(bu, bf)?;
            Some((bu, bf, x - bx, y - by))
        };
        let parts = [
            arm(l1, l.lower_arm_frames, 0)?,
            arm(l1 + 1000, l.lower_arm_frames, 1)?,
            arm(u1, l.arm_frames, 0)?,
            arm(u1 + 1000, l.arm_frames, 1)?,
            body()?,
            arm(l2, l.lower_arm_frames, 2)?,
            arm(l2 + 1000, l.lower_arm_frames, 3)?,
            arm(u2, l.arm_frames, 2)?,
            arm(u2 + 1000, l.arm_frames, 3)?,
        ];
        for &(sh, f, px, py) in parts.iter() {
            e.base(r8, &mbp, sh, f, px, py, dark)?;
        }
        if !dark {
            let (h, hf) = (idx(s[l.g_head])?, idx(s[l.head_frame])?);
            let (hx, hy) = mbp.base(h, hf)?;
            let px = (x + dbl(s[l.head_x])?) - hx;
            let py = (y + dbl(s[l.head_y])?) - hy;
            e.base(r8, &mbp, h, hf, px, py, false)?;
        }
        for &(sh, f, px, py) in parts.iter() {
            e.over(r8, &mbp, sh, f, px, py, frozen, cursed)?;
        }
        if r23 {
            rm_buffs(&e, r8, &buff_gi, o, l, r21)?;
        }
        shield(r8, o, l, 48.0, "bmpdShieldGiant", "vRectShieldGiant")?;
    }

    // the shadows' particles and the selection marks, into r9: all that is
    // needed is checked first, then drawn
    let mut draws: Vec<(Val, Val, f64, f64)> = vec![];
    let shadows = items(get(core, "shadows")?)?;
    for &v in shadows {
        let (sh, sl) = of(v, &SH, "com.giab.games.gccs.steam.entity::Shadow", Sh::resolve)?;
        if !boolean(sh.slots[sl.cloud])? {
            continue;
        }
        for &pv in items(sh.slots[sl.particles])? {
            let (p, l) = of(pv, &SP, "com.giab.games.gccs.steam.entity::ShadowParticle", Sp::resolve)?;
            let s = &p.slots;
            let (x, y) = (dbl(s[l.x])?, dbl(s[l.y])?);
            let (k, f) = (int(s[l.sheet])?, idx(s[l.frame])?);
            for (k, d) in [(k, 0.0), (k + 6, 125.0)] {
                let k = idx(Val::int(k))?;
                let (bx, by) = shadow_t.base(k, f)?;
                let (r, _, _) = rect(at(at(shadow_t.r4, k)?, f)?)?;
                draws.push((bitmap(at(shadow_t.r3, k)?)?, r, (x + d) - bx, (y + d) - by));
            }
        }
    }
    let sel_bmp = get(cls_this, "bmpdMonsterSelected")?;
    let sel_rect = get(cls_this, "rectMonsterSelected")?;
    let mut marks: Vec<(f64, f64)> = vec![];
    for (name, dx, dy) in [("selectedUnit", 22.0, 10.0), ("selectedEnemyBuilding", 23.0, 9.0)] {
        let u = get(core, name)?;
        if !u.is_nullish() {
            let x = crate::conv::to_number(get(u, "x")?).ok()?;
            let y = crate::conv::to_number(get(u, "y")?).ok()?;
            marks.push((x - dx, y - dy));
        }
    }
    if !marks.is_empty() {
        bitmap(sel_bmp)?;
        rect(sel_rect)?;
    }
    // from here on it is done here
    let n_r9 = draws.len();
    let run = || -> RF<Val> {
        for (src, r, x, y) in draws {
            Env::set(r6, x, y);
            crate::flash::bitmapdata::copy_pixels(r9, &[src, r, r6, Val::NULL, Val::NULL, Val::TRUE])?;
        }
        for (x, y) in marks {
            let p = props::construct(crate::flash::cls().point, &[raw(x), raw(y)])?;
            crate::flash::bitmapdata::copy_pixels(r9, &[sel_bmp, sel_rect, p, Val::NULL, Val::NULL, Val::TRUE])?;
        }
        if crate::log::env_flag!("GCCS_RM_TIME") {
            let t = crate::clock::now_ms();
            eprintln!("[rm] visible {:.2} ms, rest {:.2} ms, {} draws + {} r9", t_vis_end - t_vis, t - t_vis_end, RM_DRAWS.swap(0, Ordering::Relaxed), n_r9);
            eprintln!("[rm] gather {:.2} ms", RM_COPY_MS);
            RM_COPY_MS = 0.0;
        }
        Ok(Val::UNDEF)
    };
    Some(run())
}

/// Debugging: the fast renderMonsters against the translated one.
unsafe fn rm_check(env: u64, this: u64, argc: u64, argv: *const u64) {
    let snap = || -> Vec<(String, u64)> {
        let mut out = vec![];
        let core = get_field(Val(this), "core").unwrap();
        for list in ["monstersOnSceneGiant", "monstersOnSceneReaver", "monstersOnSceneSwarmling"] {
            for (i, &m) in rm::items(get_field(core, list).unwrap()).unwrap().iter().enumerate() {
                let o = m.as_obj().unwrap();
                let _ = o;
                out.push((format!("{list}[{i}]._canRender"), get_field(m, "_canRender").unwrap().0));
            }
        }
        let cls = Val::obj((*Val(this).as_obj().unwrap().class).class_obj);
        for (i, v) in rm::items(get_field(cls, "monsterRenderFields").unwrap()).unwrap().iter().enumerate() {
            out.push((format!("fields[{i}]"), v.0));
        }
        out
    };
    let a = snap();
    orig(7)(env, this, argc, argv);
    let b = snap();
    let frame = crate::flash::bitmapdata::FRAME.with(|f| f.get());
    let mut n = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        if x.1 != y.1 {
            n += 1;
            if n <= 5 {
                eprintln!("[rmcheck] frame {frame}: {} fast {:x} orig {:x}", x.0, x.1, y.1);
            }
        }
    }
    if a.len() != b.len() {
        eprintln!("[rmcheck] lengths {} {}", a.len(), b.len());
    }
}

