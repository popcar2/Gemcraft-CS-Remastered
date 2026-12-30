//! Hand-written versions of some of the game's hottest methods.
//!
//! Each one does exactly what the translated method does, value for value
//! (the same IEEE operations in the same order, the same library functions,
//! the same boxing of results), but reads the fields straight from the
//! object. Before it changes anything it checks that the object and its
//! arrays are what it expects; when they are not, the translated method
//! runs instead, so unusual cases behave as they always did. In a changed
//! game (a mod) the ones whose methods were changed are not used at all
//! (see `copies` and fingerprint.rs).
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
    10, "com.giab.games.gccs.steam.ingame:IngameRenderer2/renderHealthBars", render_health_bars, check_10;
    11, "com.giab.games.gccs.steam.entity:Tower/tryToFindCreatureTarget", tower_find_target, check_11;
    12, "com.giab.games.gccs.steam.ingame:IngameRenderer2/renderManaBar", render_mana_bar, check_12;
    13, "com.giab.games.gccs.steam.vfx:VfxSmoke/doEnterFrame", vfx_smoke, check_13;
    14, "com.giab.games.gccs.steam.vfx:VfxAsh/doEnterFrame", vfx_ash, check_14;
    15, "com.giab.games.gccs.steam.entity:Monster/getNextPatrolSector", next_patrol_sector, check_15;
    16, "com.giab.games.gccs.steam.ingame:IngameInputHandler2/clickOnScene", click_on_scene, check_16;
    17, "com.giab.games.gccs.steam.ingame:IngameCore/resetAllPNNMatrices", reset_all_pnn_matrices, check_17;
    18, "com.giab.games.gccs.steam.ingame:IngameDestroyer/demolishOwnBuilding", demolish_own_building, check_18;
    19, "com.giab.games.gccs.steam.ingame:IngameDestroyer/destroyWizLock", destroy_wiz_lock, check_19;
    20, "com.giab.games.gccs.steam.ingame:IngameDestroyer/setManaShardDepleted", set_mana_shard_depleted, check_20;
    21, "com.giab.common.utils:StringToolbox/base64DecodeByteArray", base64_decode, check_21;
    22, "com.giab.games.gccs.steam.utils:GroundTextureBuilder/startCreatingGroundTexture", battle_loading, check_22;
    23, "com.giab.games.gccs.steam.mcDyn:McInfoPanel/private:drawBitmap", info_panel, check_23;
    24, "com.giab.games.gccs.steam.mcDyn:McFloaterPanel/drawBitmap", floater_panel, check_24;
}

/// entries not checked call by call
const UNCHECKED: &[usize] = &[6, 7, 8, 9, 10, 11, 12, 16, 17, 18, 19, 20, 21, 22, 23, 24];

const N: usize = 25;
/// the translated methods
static mut ORIG: [Option<CompiledFn>; N] = [None; N];

#[inline(always)]
fn orig(k: usize) -> CompiledFn {
    unsafe { ORIG[k].unwrap_unchecked() }
}

/// Is entry `k` used? (Not when the game's code for it is another.)
pub(crate) fn used(k: usize) -> bool {
    unsafe { ORIG[k].is_some() }
}

/// The game's methods that entry `k` copies, itself included, or relies on:
/// it is used only when all are the ones it was made from. The entries not
/// here run the translated method whatever it does, and add to it.
fn copies(k: usize) -> &'static [&'static [&'static str]] {
    const FRAME: &str = "com.giab.games.gccs.steam.entity:Monster/doEnterFrame";
    const LOOP: &str = "com.giab.games.gccs.steam.ingame:IngameCore/private:doEnterFrameGeneral";
    const MOVE_LEG: &str = "com.giab.games.gccs.steam.entity:Monster/moveLeg";
    const SELECT_LEG: &str = "com.giab.games.gccs.steam.entity:Monster/selectLegToMove";
    const G: &str = "com.giab.common.data:ENumber/g";
    const S: &str = "com.giab.common.data:ENumber/s";
    // the limb frames may be left to renderMonsters, or made by it
    const LIMBS: &[&str] = &[
        "com.giab.games.gccs.steam.entity:Monster/adjustLegFrames",
        "com.giab.games.gccs.steam.entity:Monster/adjustArmFrames",
        "com.giab.games.gccs.steam.ingame:IngameRenderer/renderMonsters",
        "com.giab.common.utils:MathToolbox/convertCoord",
    ];
    const PATROL: &[&str] = &[
        "com.giab.games.gccs.steam.entity:Monster/getNextPatrolSector",
        "com.giab.games.gccs.steam.ingame:IngameCalculator/getNextSector",
        "com.giab.games.gccs.steam.entity:Monster/adjustBodyRotationToNextSector",
        "com.giab.games.gccs.steam.entity:Monster/adjustSpeedCosSin",
        "com.giab.games.gccs.steam.entity:Monster/setLegsBaseDirection",
        "com.giab.games.gccs.steam.entity:Monster/adjustHeadArmPositions",
        "com.giab.common.utils:MathToolbox/convertCoord",
    ];
    match k {
        0 | 1 | 7 => &[LIMBS],
        2 => &[&[MOVE_LEG]],
        3 => &[&[SELECT_LEG, MOVE_LEG]],
        4 => &[&[G]],
        5 => &[&[S]],
        6 => &[&[FRAME, LOOP, SELECT_LEG, MOVE_LEG, G, S], LIMBS, PATROL],
        10 => &[&["com.giab.games.gccs.steam.ingame:IngameRenderer2/renderHealthBars", G]],
        11 => &[&["com.giab.games.gccs.steam.entity:Tower/tryToFindCreatureTarget", G]],
        12 => &[&["com.giab.games.gccs.steam.ingame:IngameRenderer2/renderManaBar"]],
        13 => &[&["com.giab.games.gccs.steam.vfx:VfxSmoke/doEnterFrame"]],
        14 => &[&["com.giab.games.gccs.steam.vfx:VfxAsh/doEnterFrame"]],
        15 => &[PATROL],
        // (the placement loop in it)
        16 => &[&["com.giab.games.gccs.steam.ingame:IngameInputHandler2/clickOnScene"]],
        21 => &[&["com.giab.common.utils:StringToolbox/base64DecodeByteArray"]],
        _ => &[],
    }
}

/// The fingerprints of the methods the entries were made from.
/// (GCCS_FAST_PRINTS=1 prints those of the game that is run.)
const MADE_FROM: &[(&str, u64)] = &[
    ("com.giab.common.data:ENumber/g", 0x227d45cf89821f42),
    ("com.giab.common.data:ENumber/s", 0xb4c4e2a1669178af),
    ("com.giab.common.utils:MathToolbox/convertCoord", 0x92a9093d84298146),
    ("com.giab.common.utils:StringToolbox/base64DecodeByteArray", 0x7ebc63aef56ca099),
    ("com.giab.games.gccs.steam.entity:Monster/adjustArmFrames", 0x79d516d5885b1bd1),
    ("com.giab.games.gccs.steam.entity:Monster/adjustBodyRotationToNextSector", 0x6607c7f60d1d769d),
    ("com.giab.games.gccs.steam.entity:Monster/adjustHeadArmPositions", 0xde5d3286ec86caa1),
    ("com.giab.games.gccs.steam.entity:Monster/adjustLegFrames", 0xb8da6d92d7413387),
    ("com.giab.games.gccs.steam.entity:Monster/adjustSpeedCosSin", 0x59c4b8059d04ef5b),
    ("com.giab.games.gccs.steam.entity:Monster/doEnterFrame", 0xbc5749b2c7e8ffa8),
    ("com.giab.games.gccs.steam.entity:Monster/getNextPatrolSector", 0xefd7788037117f6d),
    ("com.giab.games.gccs.steam.entity:Monster/moveLeg", 0x8e421183d979046f),
    ("com.giab.games.gccs.steam.entity:Monster/selectLegToMove", 0x5f4882dde9d7cf95),
    ("com.giab.games.gccs.steam.entity:Monster/setLegsBaseDirection", 0x5a79131a5800bd1d),
    ("com.giab.games.gccs.steam.entity:Tower/tryToFindCreatureTarget", 0xa90727ff41e5657a),
    ("com.giab.games.gccs.steam.ingame:IngameCalculator/getNextSector", 0xc40a39ed3f45df21),
    ("com.giab.games.gccs.steam.ingame:IngameCore/private:doEnterFrameGeneral", 0xd5be28deff80a373),
    ("com.giab.games.gccs.steam.ingame:IngameInputHandler2/clickOnScene", 0xfac0d5ef0021d957),
    ("com.giab.games.gccs.steam.ingame:IngameRenderer/renderMonsters", 0x0889e58f08773599),
    ("com.giab.games.gccs.steam.ingame:IngameRenderer2/renderHealthBars", 0x567e5b1efa3bbb98),
    ("com.giab.games.gccs.steam.ingame:IngameRenderer2/renderManaBar", 0xfe1db9e334cef17b),
    ("com.giab.games.gccs.steam.vfx:VfxAsh/doEnterFrame", 0x3745a482b7ae4660),
    ("com.giab.games.gccs.steam.vfx:VfxSmoke/doEnterFrame", 0x56069e8b12b8f900),
];

/// The replacements for methods of `abc`, by method index; `code` holds the
/// translated methods.
pub fn overrides(abc: &AbcFile, code: &[Option<CompiledFn>]) -> Vec<Option<CompiledFn>> {
    let mut out = vec![None; abc.methods.len()];
    if crate::log::env_flag!("GCCS_NO_FAST") {
        return out;
    }
    let verify = crate::log::env_flag!("GCCS_FAST_VERIFY");
    let prints = crate::fingerprint::Fingerprints::new(abc);
    let changed: Vec<&str> = MADE_FROM.iter().filter(|(name, made_from)| prints.find(name).and_then(|m| prints.of(m)) != Some(*made_from)).map(|(name, _)| *name).collect();
    if crate::log::env_flag!("GCCS_FAST_PRINTS") {
        let mut names: Vec<&str> = (0..N).flat_map(copies).flat_map(|l| l.iter().copied()).collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            eprintln!("    (\"{name}\", {:#018x}),", prints.find(name).and_then(|m| prints.of(m)).unwrap_or(0));
        }
    }
    for name in &changed {
        eprintln!("[fast] this game's {name} is not the one known: it runs as translated");
    }
    for (k, e) in ENTRIES.iter().enumerate() {
        if copies(k).iter().any(|l| l.iter().any(|name| changed.contains(name))) {
            continue;
        }
        // exactly one method of that name, with code
        let Some(mi) = prints.find(e.name) else { continue };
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
            #[allow(dead_code)]
            class: *mut ClassRt,
            $($f: usize,)*
            $($s: usize,)*
        }
        impl $ty {
            fn resolve(c: *mut ClassRt) -> Option<$ty> {
                let it = unsafe { &(*c).itraits };
                #[allow(unused_variables)]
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
        // (another class: not a Monster, nothing learnt)
        if c.is_null() || (*c).full_name != "com.giab.games.gccs.steam.entity::Monster" {
            return None;
        }
        MONSTER = match Monster::resolve(c) {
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

/// The parallel monster runs leave the limb frames (adjustLegFrames,
/// adjustArmFrames) to renderMonsters, the only reader: they depend only on
/// the monster's state as it stands, which nothing changes in between, so
/// they are made there for the monsters drawn (each run checks that they
/// can be). GCCS_EAGER_LIMBS=1: made in the runs.
pub(crate) fn lazy_limbs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !crate::log::env_flag!("GCCS_EAGER_LIMBS"))
}

/// The limb frames of the monsters `ms` (not swarmlings) from their state
/// now, on the pool (one that can not have them is left as it is: its run
/// was not a parallel one).
unsafe fn limbs_of(ms: &[*mut Obj]) {
    let ms = &*(ms as *const [*mut Obj] as *const [usize]);
    let work = |r: std::ops::Range<usize>| {
        for &p in &ms[r] {
            let v = Val::obj(p as *mut Obj).0;
            if let Some(l) = leg_job(v) {
                leg_run(&l);
            }
            if let Some(a) = arm_job(v) {
                arm_run(&a);
            }
        }
    };
    if ms.len() < 512 {
        work(0..ms.len());
    } else {
        crate::render::pool::par_for(ms.len(), 256, &work);
    }
}

/// The limb frames of every monster on the field (before anything else
/// could read them: the translated renderMonsters, the state log).
pub(crate) fn limbs_all() {
    if !lazy_limbs() || !par::on() {
        return;
    }
    unsafe {
        let Ok(core) = gv("ingameCore") else { return };
        let Ok(list) = get_field(core, "monstersOnScene") else { return };
        let Some(items) = rm::items(list) else { return };
        let ms: Vec<*mut Obj> = items
            .iter()
            .filter_map(|v| v.as_obj())
            .filter(|o| monster(o).is_some_and(|m| o.slots[m.is_swarmling].0 != abi::TRUE))
            .map(|o| o as *const Obj as *mut Obj)
            .collect();
        limbs_of(&ms);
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
        let lists = crate::render::pool::SharedMut(&raw mut JOBS as *mut Vec<Job>);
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

/// After every game frame.
pub fn frame_end() {
    par::frame_end();
    mana_bar::flush();
}

// ------------------------------------------------------------------ loading

/// GroundTextureBuilder.startCreatingGroundTexture(stageData), and what the
/// remaster options change about it.
unsafe extern "C" fn battle_loading(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let r = orig(22)(env, this, argc, argv);
    if r != abi::EXC {
        crate::remaster::battle_loading();
    }
    r
}

// ------------------------------------------------------------------ panels

/// McInfoPanel.drawBitmap() and McFloaterPanel.drawBitmap(): as they are.
/// The bitmap they make is shown pixel for pixel, unless the player wants
/// the panels to grow with the window (then it is enlarged, and needs its
/// high-resolution copy).
unsafe fn draw_panel(n: usize, env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if crate::settings::scale_tooltips() {
        orig(n)(env, this, argc, argv)
    } else {
        crate::flash::bitmapdata::at_output_size(|| orig(n)(env, this, argc, argv))
    }
}
unsafe extern "C" fn info_panel(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    draw_panel(23, env, this, argc, argv)
}
unsafe extern "C" fn floater_panel(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    draw_panel(24, env, this, argc, argv)
}

// ------------------------------------------------------------------ text

/// StringToolbox.base64DecodeByteArray(text).
unsafe extern "C" fn base64_decode(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let text = if argc == 1 { Val(*argv).as_str() } else { None };
    // (shorter than one group: the values it lacks are undefined)
    let Some(text) = text.filter(|t| t.chars.len() >= 4) else {
        note_fallback(21);
        return orig(21)(env, this, argc, argv);
    };
    let data = base64_bytes(&text.chars);
    if VERIFYING.load(Ordering::Relaxed) {
        let r = orig(21)(env, this, argc, argv);
        let same = matches!(obj(r).map(|o| &o.kind), Some(ObjKind::ByteArray(b)) if b.data == data && b.pos == 0 && !b.little);
        eprintln!("[fast] base64DecodeByteArray: {} characters, {}", text.chars.len(), if same { "same" } else { "differs" });
        return r;
    }
    let bytes = crate::builtins::bytearray::ByteArrayData { data, ..Default::default() };
    Val::obj(crate::vm::vm().alloc(crate::builtins::class_named("flash.utils::ByteArray"), ObjKind::ByteArray(bytes))).0
}

/// The bytes of `text` (4 characters or more) as the game decodes them:
/// other characters count as -1, and a last group cut short takes what it
/// lacks from the group before.
fn base64_bytes(text: &[u16]) -> Vec<u8> {
    const CHARS: &[u8; 65] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
    const VALUE: [i8; 128] = {
        let mut t = [-1; 128];
        let mut i = 0;
        while i < CHARS.len() {
            t[CHARS[i] as usize] = i as i8;
            i += 1;
        }
        t
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 3);
    let mut v = [0i32; 4];
    for group in text.chunks(4) {
        for (v, &c) in v.iter_mut().zip(group) {
            *v = VALUE.get(c as usize).map_or(-1, |&x| x as i32);
        }
        let bytes = [(v[0] << 2) + ((v[1] & 48) >> 4), ((v[1] & 15) << 4) + ((v[2] & 60) >> 2), ((v[2] & 3) << 6) + v[3]];
        // ("=" ends the group)
        out.extend(bytes.iter().zip(&v[1..]).take_while(|(_, &v)| v != 64).map(|(&b, _)| b as u8));
    }
    out
}

// ------------------------------------------------------------------ vfx

/// VfxSmoke.doEnterFrame(frames): drift, slow down, fade (step), and draw
/// the frame of `step` into the canvas; true once it has faded out.
unsafe extern "C" fn vfx_smoke(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if argc >= 1 && !crate::log::env_flag!("GCCS_NO_FAST_VFX") {
        if let Some(r) = vfx::smoke(Val(this), Val(*argv)) {
            return ret(r);
        }
    }
    note_fallback(13);
    orig(13)(env, this, argc, argv)
}

/// VfxAsh.doEnterFrame(frames): an ash particle's drift and its three
/// pixels; true once its time is up.
unsafe extern "C" fn vfx_ash(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if argc >= 1 && !crate::log::env_flag!("GCCS_NO_FAST_VFX") {
        if let Some(r) = vfx::ash(Val(this), Val(*argv)) {
            return ret(r);
        }
    }
    note_fallback(14);
    orig(14)(env, this, argc, argv)
}

mod vfx {
    use super::*;
    use crate::flash::bitmapdata::{copy_pixels, set_pixel32};

    layout! {
        Smoke {
            bmpd: "bmpd", abi::K_OBJECT;
            pts: "pts", abi::K_OBJECT;
            rects: "rects", abi::K_OBJECT;
            canvas: "bmpdCanvas", abi::K_OBJECT;
            x: "x", abi::K_NUMBER;
            y: "y", abi::K_NUMBER;
            step: "step", abi::K_NUMBER;
            pt: "pt", abi::K_OBJECT;
            vel_x: "velX", abi::K_NUMBER;
            vel_y: "velY", abi::K_NUMBER;
            fade: "fadeoutSpeedMult", abi::K_NUMBER;
        }
        statics {}
    }

    layout! {
        Ash {
            canvas: "bmpdCanvas", abi::K_OBJECT;
            x: "x", abi::K_NUMBER;
            y: "y", abi::K_NUMBER;
            vx: "vX", abi::K_NUMBER;
            vx2: "vX2", abi::K_NUMBER;
            vy: "vY", abi::K_NUMBER;
            rgb: "rgb", abi::K_UINT;
            time_left: "timeLeft", abi::K_INT;
            time_limit: "timeLimit", abi::K_INT;
            moves: "movesThroughPause", abi::K_BOOLEAN;
        }
        statics {}
    }

    static SMOKE: rm::Cell<Smoke> = rm::Cell(std::sync::OnceLock::new());
    static ASH: rm::Cell<Ash> = rm::Cell(std::sync::OnceLock::new());
    /// Point's x and y are Number slots PX and PY (what `pt.x = ...` stores
    /// into, unboxed, in the translated method)
    static POINT_OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

    fn point_ok() -> bool {
        *POINT_OK.get_or_init(|| {
            let c = crate::flash::cls().point;
            let t = unsafe { &(*c).itraits };
            slot_of(t, "x", abi::K_NUMBER) == Some(crate::flash::geom::PX as usize) && slot_of(t, "y", abi::K_NUMBER) == Some(crate::flash::geom::PY as usize)
        })
    }

    /// An object of exactly class `c`.
    #[inline(always)]
    fn exactly(v: Val, c: *mut ClassRt) -> Option<&'static mut Obj> {
        v.as_obj().filter(|o| o.class == c)
    }

    /// A Number parameter as the translated method has it (a double).
    #[inline(always)]
    fn number_arg(v: Val) -> Option<f64> {
        num(v)
    }

    /// ToInt32 of a double, as the translated code converts one.
    #[inline(always)]
    fn to_i32(d: f64) -> i32 {
        crate::conv::to_int32(raw(d)).unwrap_or(0)
    }

    /// A uint boxed as the translated code boxes one.
    #[inline(always)]
    fn uint_val(u: u32) -> Val {
        if (u as i32) >= 0 {
            Val::int(u as i32)
        } else {
            raw(u as f64)
        }
    }

    pub unsafe fn smoke(this: Val, arg: Val) -> Option<RF<Val>> {
        let o = this.as_obj()?;
        let l = rm::layout(&SMOKE, o.class, "com.giab.games.gccs.steam.vfx::VfxSmoke", Smoke::resolve)?;
        if !point_ok() {
            return None;
        }
        let s = &o.slots;
        let a = number_arg(arg)?;
        // (frames 0: a quarter step, else one)
        let f = if a != 0.0 { 1.0 } else { 0.25 };
        let step = dbl(s[l.step])? + f * dbl(s[l.fade])?;
        let x = dbl(s[l.x])? + dbl(s[l.vel_x])? * f;
        let y = dbl(s[l.y])? + dbl(s[l.vel_y])? * f;
        let k = via_val(crate::builtins::math::pow(0.992, f * dbl(s[l.fade])?));
        let vel_x = dbl(s[l.vel_x])? * k;
        let vel_y = dbl(s[l.vel_y])? * k;
        let i = to_i32(libm::floor(step));
        let set = |o: &mut Obj| {
            o.slots[l.step] = raw(step);
            o.slots[l.x] = raw(x);
            o.slots[l.y] = raw(y);
            o.slots[l.vel_x] = raw(vel_x);
            o.slots[l.vel_y] = raw(vel_y);
        };
        if i > 119 {
            set(o);
            return Some(Ok(Val::TRUE));
        }
        // everything the rest reads, checked before any change
        let cls = crate::flash::cls();
        let pt = exactly(s[l.pt], cls.point)?;
        let iu = usize::try_from(i).ok()?;
        let p = exactly(*array(s[l.pts], iu + 1)?.get(iu)?, cls.point)?;
        let (px, py) = (num(p.slots[crate::flash::geom::PX as usize])?, num(p.slots[crate::flash::geom::PY as usize])?);
        let rect = *array(s[l.rects], iu + 1)?.get(iu)?;
        exactly(rect, cls.rectangle)?;
        let (canvas, bmpd) = (s[l.canvas], s[l.bmpd]);
        rm::bitmap(canvas)?;
        rm::bitmap(bmpd)?;
        let pt_v = s[l.pt];
        set(o);
        pt.slots[crate::flash::geom::PX as usize] = raw(x - px - 35.0);
        pt.slots[crate::flash::geom::PY as usize] = raw(y - py - 48.0);
        Some(copy_pixels(canvas, &[bmpd, rect, pt_v, Val::NULL, Val::NULL, Val::TRUE]).map(|_| Val::FALSE))
    }

    pub unsafe fn ash(this: Val, arg: Val) -> Option<RF<Val>> {
        let o = this.as_obj()?;
        let l = rm::layout(&ASH, o.class, "com.giab.games.gccs.steam.vfx::VfxAsh", Ash::resolve)?;
        let s = &o.slots;
        let mut f = number_arg(arg)?;
        let canvas = s[l.canvas];
        rm::bitmap(canvas)?;
        let rgb = num(s[l.rgb])?;
        let tlim = rm::int(s[l.time_limit])?;
        let mut tl = rm::int(s[l.time_left])?;
        // 255 * timeLeft is exact either way (int or double arithmetic),
        // also after timeLeft -= frames
        if tl.unsigned_abs() >= 1 << 22 || !(f.abs() < (1 << 22) as f64 || f.is_nan()) {
            return None;
        }
        let draw = |x: Val, y: Val, tl: i32| -> RF<Val> {
            let rgb = to_i32(rgb);
            let c2 = (to_i32(libm::floor(255.0 * tl as f64 / tlim as f64)) << 24 | rgb) as u32;
            let c3 = (to_i32(libm::floor(192.0 * tl as f64 / tlim as f64)) << 24 | rgb) as u32;
            let (c2, c3) = (uint_val(c2), uint_val(c3));
            set_pixel32(canvas, &[x, y, c2])?;
            set_pixel32(canvas, &[raw(num(x).unwrap() + 1.0), y, c3])?;
            set_pixel32(canvas, &[x, raw(num(y).unwrap() + 1.0), c3])?;
            Ok(Val::FALSE)
        };
        if f == 0.0 {
            if boolean(s[l.moves])? {
                f = 0.5;
            } else {
                let (x, y) = (s[l.x], s[l.y]);
                dbl(x)?;
                dbl(y)?;
                return Some(draw(x, y, tl));
            }
        }
        // (checked before the first change)
        let (x0, y0) = (dbl(s[l.x])?, dbl(s[l.y])?);
        let (vx0, vy0, vx20) = (dbl(s[l.vx])?, dbl(s[l.vy])?, dbl(s[l.vx2])?);
        tl = to_i32(tl as f64 - f);
        o.slots[l.time_left] = Val::int(tl);
        if !(tl >= 1) {
            return Some(Ok(Val::TRUE));
        }
        let r1 = via_val(crate::builtins::math::random());
        let vx = vx0 + (r1 * 0.4 / 3.0 - 0.2 / 3.0) * f;
        let r2 = via_val(crate::builtins::math::random());
        let vy = vy0 + (r2 * 0.4 / 3.0 - 0.2 / 3.0) * f;
        let vx2 = vx20 + f * 0.04 / 6.0;
        let x = x0 + (vx + vx2);
        let y = y0 + vy;
        o.slots[l.vx] = raw(vx);
        o.slots[l.vy] = raw(vy);
        o.slots[l.vx2] = raw(vx2);
        o.slots[l.x] = raw(x);
        o.slots[l.y] = raw(y);
        Some(draw(raw(x), raw(y), tl))
    }
}

// ------------------------------------------------------------------ IngameRenderer2.renderManaBar

/// IngameRenderer2.renderManaBar(): redraws the mana bar, moving its
/// textures a step. The game calls it for every kill and mana change, many
/// times a frame in a big battle, and each time draws six smoothed layers
/// (in the high resolution copy too). Every call starts by copying the
/// whole background over the bar, so only the last call's drawing is seen:
/// the calls run as they are (texts, the textures' places) without
/// drawing; after the game frame the last one is run again, drawing, from
/// the places it started at, which it leaves as they were.
/// GCCS_NO_LAZY_MANABAR=1: drawn by every call.
unsafe extern "C" fn render_mana_bar(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if let Some(r) = mana_bar::call(env, this, argc, argv) {
        return r;
    }
    orig(12)(env, this, argc, argv)
}

mod mana_bar {
    use super::*;

    /// the fields the method moves on (numbers)
    const MOVED: [&str; 9] = [
        "manaBarLine1Y",
        "manaBarLine2Y",
        "manaBarTexture1X",
        "manaBarTexture2X",
        "manaBarTexture2AlphaPhase",
        "manaBarTexture3X",
        "manaBarTexture3AlphaPhase",
        "manaBarTexture4X",
        "manaBarTexture4YPhase",
    ];

    struct Last {
        env: u64,
        this: u64,
        before: [Val; 9],
    }

    static mut LAST: Option<Last> = None;
    static mut FLUSHING: bool = false;

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| !crate::log::env_flag!("GCCS_NO_LAZY_MANABAR"))
    }

    unsafe fn moved(this: Val) -> Option<[Val; 9]> {
        let mut out = [Val::UNDEF; 9];
        for (k, n) in MOVED.iter().enumerate() {
            let v = get_field(this, n).ok()?;
            if !v.is_number() {
                return None;
            }
            out[k] = v;
        }
        Some(out)
    }

    /// The bar's bitmap, if the background copied first covers all of it.
    unsafe fn bar(this: Val) -> Option<Val> {
        let dbg = crate::log::env_flag!("GCCS_MANABAR_WHY");
        let step = |k: u32| {
            if dbg {
                eprintln!("[fast] renderManaBar: no bar at step {k}");
            }
        };
        let Some(bmp) = (|| get_field(get_field(get_field(this, "cnt").ok()?, "mcIngameFrame").ok()?, "bmpdManaBar").ok())() else {
            step(1);
            return None;
        };
        let Ok(b) = crate::flash::bitmapdata::bmp_q(bmp) else {
            step(2);
            return None;
        };
        // (found as the method finds it: a static of the class or a global)
        let cls = Val::obj((*this.as_obj()?.class).class_obj);
        let rect = get_field(cls, "rectManaBarBgr").ok().filter(|v| v.is_obj()).or_else(|| gv("rectManaBarBgr").ok().filter(|v| v.is_obj()));
        let Some((x, y, w, h)) = rect.and_then(|r| crate::flash::geom::rect_of(r).ok().flatten()) else {
            step(3);
            return None;
        };
        let Some(g) = get_field(this, "bmpdManaBarBgr").ok().and_then(|v| crate::flash::bitmapdata::bmp_q(v).ok()) else {
            step(4);
            return None;
        };
        // (copyPixels without mergeAlpha puts the source's pixels, alpha
        // and all, over the whole bar)
        let full = x == 0.0 && y == 0.0 && w >= b.w as f64 && h >= b.h as f64 && g.w >= b.w && g.h >= b.h;
        if !full {
            step(5);
            if dbg {
                eprintln!("[fast] rect {x} {y} {w} {h} bar {}x{} bgr {}x{}", b.w, b.h, g.w, g.h);
            }
        }
        full.then_some(bmp)
    }

    pub(super) unsafe fn call(env: u64, this: u64, argc: u64, argv: *const u64) -> Option<u64> {
        if FLUSHING || !on() {
            return None;
        }
        let t = Val(this);
        let dbg = crate::log::env_flag!("GCCS_MANABAR_WHY");
        let Some(bmp) = bar(t) else {
            if dbg { bug_once("renderManaBar: no bar"); }
            return None;
        };
        let Some(before) = moved(t) else {
            if dbg { bug_once("renderManaBar: no places"); }
            return None;
        };
        use std::sync::atomic::Ordering::Relaxed;
        crate::flash::bitmapdata::SKIP_INTO.store(bmp.0, Relaxed);
        let r = orig(12)(env, this, argc, argv);
        crate::flash::bitmapdata::SKIP_INTO.store(0, Relaxed);
        LAST = Some(Last { env, this, before });
        Some(r)
    }

    /// The last call of the frame, drawing.
    pub(super) fn flush() {
        unsafe {
            let Some(l) = (*std::ptr::addr_of_mut!(LAST)).take() else { return };
            let t = Val(l.this);
            let Some(now) = moved(t) else { return };
            for (k, n) in MOVED.iter().enumerate() {
                if set_field(t, n, l.before[k]).is_err() {
                    return;
                }
            }
            FLUSHING = true;
            let r = orig(12)(l.env, l.this, 0, std::ptr::null());
            FLUSHING = false;
            if r == abi::EXC {
                // (as an error in a frame script is: said and dropped)
                crate::flash::display::report(Err(Thrown), "renderManaBar");
                return;
            }
            if moved(t).map(|m| m.map(|v| v.0)) != Some(now.map(|v| v.0)) {
                bug_once("renderManaBar ran again to other places");
            }
        }
    }

    fn bug_once(what: &str) {
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("[fast] {what}");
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

/// GCCS_PAR_STATS: ms spent in renderMonsters, renderHealthBars and
/// tryToFindCreatureTarget (with calls)
pub(crate) static mut PHASE: [(f64, u32); 5] = [(0.0, 0); 5];

struct PhaseTimer(usize, u64);
impl PhaseTimer {
    #[inline(always)]
    fn start(k: usize) -> Option<PhaseTimer> {
        par::stats_on().then(|| PhaseTimer(k, crate::clock::ticks()))
    }
}
impl Drop for PhaseTimer {
    fn drop(&mut self) {
        unsafe {
            PHASE[self.0].0 += crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(self.1));
            PHASE[self.0].1 += 1;
        }
    }
}

/// IngameRenderer.renderMonsters(): the limb frames are complete first.
unsafe extern "C" fn render_monsters(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let _t = PhaseTimer::start(0);
    anim::flush();
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| !crate::log::env_flag!("GCCS_NO_FAST_RM")) {
        if let Some(r) = render_monsters_fast(Val(this)) {
            if std::env::var_os("GCCS_RM_CHECK").is_some() {
                limbs_all();
                rm_check(env, this, argc, argv);
            }
            return ret(r);
        }
        note_fallback(7);
    }
    limbs_all();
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

fn differences(a: &Snap, b: &Snap, same_array: &[usize]) -> Vec<String> {
    let mut d = vec![];
    for (i, (x, y)) in a.slots.iter().zip(&b.slots).enumerate() {
        if x.0 != y.0 && !same_array.contains(&i) {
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
    // (a killed monster is destroyed: once)
    if k == 15 && obj(this).and_then(|o| monster(o).map(|m| o.slots[m.is_killed].0 != abi::FALSE)).unwrap_or(true) {
        return orig(k)(env, this, argc, argv);
    }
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
    // getNextPatrolSector: the translated method puts new legOptimalXs/Ys
    // arrays in place of the old ones, the fast one fills the old ones
    // (nothing else holds them); their contents are compared below
    let same_array: Vec<usize> = match (k, obj(this).and_then(|o| monster(o))) {
        (15, Some(m)) => vec![m.leg_optimal_xs, m.leg_optimal_ys],
        _ => vec![],
    };
    let mut d = differences(&after1, &after2, &same_array);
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
    stats_print(frame);
    unsafe { par::stats_print(frame) };
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| crate::log::env_flag!("GCCS_STATE_LOG")) {
        return;
    }
    limbs_all();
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

// ------------------------------------------------------------------ paths

/// Monster.getNextPatrolSector(): the next path cell (see par::next_patrol).
/// The game calls it on every monster after each building is placed.
unsafe extern "C" fn next_patrol_sector(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    if argc == 0 && par::next_patrol(this) {
        return abi::UNDEFINED;
    }
    note_fallback(15);
    orig(15)(env, this, argc, argv)
}

/// IngameInputHandler2.clickOnScene(): as it is; the placement loop
/// inside it is noticed (see par::placed_loop).
unsafe extern "C" fn click_on_scene(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    par::click_enter();
    let r = orig(16)(env, this, argc, argv);
    par::click_leave();
    r
}

/// The game's other callers of resetAllPNNMatrices (which go on with other
/// things after it): as they are; a reset inside them is not the one
/// before the placement loop (see par::placed_loop).
unsafe fn other_reset(k: usize, env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    par::other_reset_enter();
    let r = orig(k)(env, this, argc, argv);
    par::other_reset_leave();
    r
}
unsafe extern "C" fn demolish_own_building(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    other_reset(18, env, this, argc, argv)
}
unsafe extern "C" fn destroy_wiz_lock(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    other_reset(19, env, this, argc, argv)
}
unsafe extern "C" fn set_mana_shard_depleted(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    other_reset(20, env, this, argc, argv)
}

/// IngameCore.resetAllPNNMatrices(): as it is (see par::placed_loop).
unsafe extern "C" fn reset_all_pnn_matrices(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let r = orig(17)(env, this, argc, argv);
    // (GCCS_FAST_VERIFY checks getNextPatrolSector call by call)
    if r != abi::EXC && !VERIFYING.load(Ordering::Relaxed) {
        par::after_reset();
    }
    r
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
        if par::on() {
            if let Some(r) = par::call(env, this, n) {
                return ret(r.map(Val::bool));
            }
        }
        if let Some(o) = obj(this) {
            if let Some(m) = monster(o) {
                if !par::on() {
                    prefetch_monsters(this, m);
                }
                return ret(do_enter_frame(env, Val(this), o as *mut Obj, m, n));
            }
        }
    }
    note_fallback(6);
    orig(6)(env, this, argc, argv)
}

/// GCCS_MON_STATS=1: how often doEnterFrame takes each path (printed
/// every 60 frames by state_log)
static mut STATS: [u32; 12] = [0; 12];
static STATS_ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
#[inline(always)]
fn stat(k: usize) {
    if *STATS_ON.get_or_init(|| crate::log::env_flag!("GCCS_MON_STATS")) {
        unsafe { STATS[k] += 1 };
    }
}

fn stats_print(frame: u32) {
    if !*STATS_ON.get_or_init(|| crate::log::env_flag!("GCCS_MON_STATS")) || frame % 60 != 59 {
        return;
    }
    let s = unsafe { &mut *std::ptr::addr_of_mut!(STATS) };
    let names = ["calls", "killed", "regen", "poison", "frozen/stun", "slowed", "swarm", "legmove", "reachNode", "patrol", "orblet", "cursed"];
    let mut line = format!("[monstats] {frame}");
    for (k, n) in names.iter().enumerate() {
        line += &format!(" {n}={:.1}", s[k] as f64 / 60.0);
    }
    eprintln!("{line}");
    *s = [0; 12];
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
    // (one cache per call site)
    macro_rules! call {
        ($name:expr) => {{
            static mut MR: Option<crate::object::MethodRef> = None;
            match *std::ptr::addr_of!(MR) {
                Some(mr) => props::call_method(&mr, this, &[])?,
                None => match binding_of(this, $name) {
                    Some((_, Binding::Method(mr))) => {
                        *std::ptr::addr_of_mut!(MR) = Some(mr);
                        props::call_method(&mr, this, &[])?
                    }
                    _ => call_on(this, $name, &[])?,
                },
            }
        }};
    }
    let nf = n as f64;
    let two_pi = 2.0 * PI;

    stat(0);
    if b!(is_killed) {
        stat(1);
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
            stat(2);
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
            stat(3);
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
            stat(3);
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
            stat(11);
            s!(curse_time_left) = raw(d!(curse_time_left) - nf);
            if d!(curse_time_left) < 1.0 {
                s!(is_cursed) = Val::FALSE;
                call!("setHealthBarStatus");
            }
        }
        if b!(is_frozen) {
            stat(4);
            s!(freeze_time_left) = raw(d!(freeze_time_left) - nf);
            if d!(freeze_time_left) < 1.0 {
                s!(is_frozen) = Val::FALSE;
                call_on(gv("vfxEngine")?, "createMonsterThawing", &[this])?;
                call!("setHealthBarStatus");
            }
            break 'end;
        }
        if b!(is_stunned) {
            stat(4);
            s!(stun_time_left) = raw(d!(stun_time_left) - nf);
            if d!(stun_time_left) < 1.0 {
                s!(is_stunned) = Val::FALSE;
            }
            break 'end;
        }
        if b!(is_slowed) {
            stat(5);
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
            stat(6);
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
                    stat(7);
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
                    stat(8);
                    call_on(gv("ingameController")?, "monsterReachesTargetNode", &[this])?;
                } else {
                    stat(9);
                    call!("getNextPatrolSector");
                }
            }
            let orb = s!(carried_orblet);
            if !(orb.is_null() || orb.is_undef()) {
                stat(10);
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
    par::forget();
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
    Hb {
        can_render: "_canRender", abi::K_BOOLEAN;
        x: "x", abi::K_NUMBER;
        y: "y", abi::K_NUMBER;
        health_bar_time_left: "healthBarTimeLeft", abi::K_NUMBER;
        hp: "hp", abi::K_OBJECT;
        hp_max: "hpMax", abi::K_OBJECT;
        hb_icon_ids: "healthBarIconIds", abi::K_OBJECT;
        hb_icon_xs: "healthBarIconXs", abi::K_OBJECT;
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

    /// Copies recorded (see Env::flush): into `dst`, in order, in chunks
    /// (moved in, not copied).
    pub struct Rec {
        pub dst: Val,
        pub chunks: Vec<Chunk>,
    }

    /// Buffers kept from frame to frame (large ones would be new memory
    /// each time, every page of it faulted in again). Game thread only.
    pub struct Bufs {
        pub d: Vec<Vec<crate::flash::bitmapdata::Draw>>,
        pub p: Vec<Vec<crate::flash::bitmapdata::Prep>>,
    }
    pub static mut BUFS: Bufs = Bufs { d: Vec::new(), p: Vec::new() };

    /// A kept buffer for copies, empty.
    pub fn draw_buf() -> Vec<crate::flash::bitmapdata::Draw> {
        let mut v = unsafe { (*std::ptr::addr_of_mut!(BUFS)).d.pop() }.unwrap_or_default();
        v.clear();
        v
    }

    /// A kept buffer for log entries.
    pub fn prep_buf() -> Vec<crate::flash::bitmapdata::Prep> {
        unsafe { (*std::ptr::addr_of_mut!(BUFS)).p.pop() }.unwrap_or_default()
    }

    /// Keep what a chunk held, for the next frame.
    pub fn keep(c: Chunk) {
        let b = unsafe { &mut *std::ptr::addr_of_mut!(BUFS) };
        if b.d.len() < 512 {
            b.d.push(c.d);
        }
        for p in c.p {
            if b.p.len() < 512 {
                b.p.push(p.into_buf());
            }
        }
    }

    /// Copies and their log entries, in parts (none: not made yet).
    pub struct Chunk {
        pub d: Vec<crate::flash::bitmapdata::Draw>,
        pub p: Vec<crate::flash::bitmapdata::Prepped>,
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
        /// copies into r7 or r8 not made yet: the bitmap and its copies,
        /// in order (see `flush`); None: made as they come
        pub rec: Option<std::cell::RefCell<Rec>>,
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
            if self.recorded(dst) {
                // (the arguments as copy_pixels reads them)
                let r = crate::flash::geom::rect_of(rect).ok()??;
                let at = crate::flash::geom::point_of(self.r6).ok()??;
                let apt = if alpha.is_nullish() { (0.0, 0.0) } else { crate::flash::geom::point_of(self.r19).ok()?.unwrap_or((0.0, 0.0)) };
                return self.record(dst, crate::flash::bitmapdata::Draw { src, rect: r, at, alpha: if alpha.is_nullish() { Val::NULL } else { alpha }, apt });
            }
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
            if self.recorded(dst) {
                let at = (raw(x).numv(), raw(y).numv());
                return self.record(dst, crate::flash::bitmapdata::Draw { src, rect: r, at, alpha: Val::NULL, apt: (0.0, 0.0) });
            }
            let dstb = self.dst_bmp(dst)?;
            crate::flash::bitmapdata::copy_pixels_merge(dst, dstb, src, r, (raw(x).numv(), raw(y).numv())).ok().map(|_| ())
        }

        /// Whether copies into `dst` are recorded.
        #[inline(always)]
        fn recorded(&self, dst: Val) -> bool {
            self.rec.is_some() && (dst == self.r7 || dst == self.r8)
        }

        /// Into the recording for `dst` (made first if another bitmap's).
        fn rec_for(&self, dst: Val) -> O<std::cell::RefMut<'_, Rec>> {
            let rec = self.rec.as_ref()?;
            if rec.borrow().dst != dst {
                self.flush()?;
                rec.borrow_mut().dst = dst;
            }
            Some(rec.borrow_mut())
        }

        fn record(&self, dst: Val, d: crate::flash::bitmapdata::Draw) -> O<()> {
            let mut r = self.rec_for(dst)?;
            match r.chunks.last_mut() {
                Some(c) if c.p.is_empty() => c.d.push(d),
                _ => r.chunks.push(Chunk { d: vec![d], p: Vec::new() }),
            }
            Some(())
        }

        /// Copies into `dst`, in order, with their log entries if made.
        pub fn record_chunk(&self, dst: Val, d: Vec<crate::flash::bitmapdata::Draw>, p: Option<crate::flash::bitmapdata::Prepped>) -> O<()> {
            if d.is_empty() {
                return Some(());
            }
            let mut r = self.rec_for(dst)?;
            r.chunks.push(Chunk { d, p: p.into_iter().collect() });
            Some(())
        }

        /// Make the copies recorded: their log entries (those not made yet
        /// on the render pool), added in order; one by one, as copy_pixels,
        /// where that cannot be done. The same as making each where it was
        /// recorded: nothing in between reads r7 or r8, and copies into one
        /// bitmap stay in order.
        pub fn flush(&self) -> O<()> {
            use crate::flash::bitmapdata::{Batch, Prepped};
            let Some(rec) = self.rec.as_ref() else { return Some(()) };
            let (dst, mut chunks) = {
                let mut r = rec.borrow_mut();
                (r.dst, std::mem::take(&mut r.chunks))
            };
            let n: usize = chunks.iter().map(|c| c.d.len()).sum();
            if n == 0 {
                return Some(());
            }
            let b = crate::flash::bitmapdata::bmp_q(dst).ok()?;
            let tm = crate::log::env_flag!("GCCS_RM_TIME");
            let t0 = crate::clock::now_ms();
            // (the log's size is checked again with the entries made)
            if Batch::ok(b, 0) {
                let bp = b as *const crate::flash::bitmapdata::BmpData as usize;
                let mut here = 0;
                for c in chunks.iter_mut().filter(|c| c.p.is_empty()) {
                    here += c.d.len();
                    const PIECE: usize = 2048;
                    let pieces = c.d.len().div_ceil(PIECE);
                    let mut out: Vec<Option<Prepped>> = (0..pieces).map(|_| None).collect();
                    let to = crate::render::pool::SharedMut(out.as_mut_ptr());
                    let ds = &c.d;
                    let bufs: Vec<std::cell::Cell<Vec<crate::flash::bitmapdata::Prep>>> = (0..pieces).map(|_| std::cell::Cell::new(prep_buf())).collect();
                    let bufs_p = crate::render::pool::SharedMut(bufs.as_ptr() as *mut std::cell::Cell<Vec<crate::flash::bitmapdata::Prep>>);
                    crate::render::pool::items(pieces, &|k| unsafe {
                        let buf = (*bufs_p.ptr().add(k)).take();
                        *to.ptr().add(k) = Some(Prepped::make(bp as *const _, dst, &ds[k * PIECE..((k + 1) * PIECE).min(ds.len())], buf));
                    });
                    c.p = out.into_iter().flatten().collect();
                }
                let t1 = crate::clock::now_ms();
                let parts: Vec<&Prepped> = chunks.iter().flat_map(|c| c.p.iter()).collect();
                if parts.iter().all(|p| p.ok) && Batch::ok(b, parts.iter().map(|p| p.logs).sum()) {
                    Batch::commit(b, &parts);
                    if tm {
                        eprintln!("[rm] flush {n} ({here} made here): prep {:.2} ms, commit {:.2} ms", t1 - t0, crate::clock::now_ms() - t1);
                    }
                    for c in chunks {
                        keep(c);
                    }
                    return Some(());
                }
            }
            if tm {
                eprintln!("[rm] flush {n} one by one");
            }
            for d in chunks.iter().flat_map(|c| c.d.iter()) {
                Batch::one(dst, d).ok()?;
            }
            for c in chunks {
                keep(c);
            }
            Some(())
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

/// The copies the reaver passes make, as `Env` would record them, made
/// from the reavers' records on any thread (no Point is used: a Point's
/// numbers read back are `raw(v).numv()`, see Env::copy_at).
mod rdraw {
    use super::rm::*;
    use super::*;
    use crate::flash::bitmapdata::Draw;

    pub struct Dk {
        pub tomb: Val,
        pub freeze: Val,
        pub curse: Val,
    }
    unsafe impl Sync for Dk {}

    #[inline(always)]
    fn pt(x: f64, y: f64) -> (f64, f64) {
        (raw(x).numv(), raw(y).numv())
    }

    /// A Rectangle's (x, y, width, height) as copyPixels reads them (only
    /// Number slots: anything else is left to the translated method).
    #[inline(always)]
    pub fn rect4(v: Val) -> O<(f64, f64, f64, f64)> {
        let o = v.as_obj()?;
        if o.class != crate::flash::cls().rectangle || o.slots.len() < 4 {
            return None;
        }
        Some((dbl(o.slots[0])?, dbl(o.slots[1])?, dbl(o.slots[2])?, dbl(o.slots[3])?))
    }

    /// Env::base
    #[inline]
    pub unsafe fn base(k: &Dk, t: &Tables, s: usize, f: usize, x: f64, y: f64, dark: bool, out: &mut Vec<Draw>) -> O<()> {
        let rv = at(at(t.r4, s)?, f)?;
        let (_, rx, ry) = rect(rv)?;
        let r = rect4(rv)?;
        let sheet = bitmap(at(t.r3, s)?)?;
        out.push(if dark {
            Draw { src: k.tomb, rect: r, at: pt(x, y), alpha: sheet, apt: pt(rx, ry) }
        } else {
            Draw { src: sheet, rect: r, at: pt(x, y), alpha: Val::NULL, apt: (0.0, 0.0) }
        });
        Some(())
    }

    /// Env::over
    #[inline]
    pub unsafe fn over(k: &Dk, t: &Tables, s: usize, f: usize, x: f64, y: f64, frozen: bool, cursed: bool, out: &mut Vec<Draw>) -> O<()> {
        let plate = if frozen {
            k.freeze
        } else if cursed {
            k.curse
        } else {
            return Some(());
        };
        let rv = at(at(t.r4, s)?, f)?;
        let (_, rx, ry) = rect(rv)?;
        let r = rect4(rv)?;
        let sheet = bitmap(at(t.r3, s)?)?;
        out.push(Draw { src: plate, rect: r, at: pt(x, y), alpha: sheet, apt: pt(rx, ry) });
        Some(())
    }

    /// Env::part
    #[inline]
    pub unsafe fn part(k: &Dk, t: &Tables, p: &Part, dark: bool, frozen: bool, cursed: bool, out: &mut Vec<Draw>) -> O<()> {
        base(k, t, p.s as usize, p.f as usize, p.x, p.y, dark, out)?;
        over(k, t, p.s as usize, p.f as usize, p.x, p.y, frozen, cursed, out)
    }

    /// rm_buffs_at
    pub unsafe fn buffs(b: &Tables, x: f64, y: f64, f: i32, on: u8, out: &mut Vec<Draw>) -> O<()> {
        for k in 0..6 {
            if on & (1 << k) != 0 {
                let f = idx(Val::int(f))?;
                let (px, py) = b.base(k, f)?;
                let rv = at(at(b.r4, k)?, f)?;
                rect(rv)?;
                let r = rect4(rv)?;
                out.push(Draw { src: bitmap(at(b.r3, k)?)?, rect: r, at: pt(x - px, y - py), alpha: Val::NULL, apt: (0.0, 0.0) });
            }
        }
        Some(())
    }

    /// The copies of the reaver passes of one piece of the reavers: legs,
    /// bodies (and auras), arms, heads (and shields); with their log
    /// entries in r7 where made (empty: not made).
    pub struct Piece {
        pub d: [Vec<Draw>; 4],
        pub p: [Option<crate::flash::bitmapdata::Prepped>; 4],
        /// room for `p`
        pub b: [Vec<crate::flash::bitmapdata::Prep>; 4],
    }

    /// The reaver passes' copies, piece by piece in order, read and made on
    /// the render pool: rv_one of each reaver, its copies as the passes
    /// make them and (`dst`: r7's BitmapData, when its copies can be
    /// batched) their log entries. `sh`: the shield bitmap and rectangle
    /// (None: drawing one gives up, as reading them would).
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn build(
        reavers: &[*mut Obj],
        mbp: &Tables,
        legs: bool,
        auras: bool,
        r21: f64,
        k: &Dk,
        buff_nr: &Tables,
        shields: bool,
        sh: Option<(Val, (f64, f64, f64, f64))>,
        r7: Val,
        dst: Option<*const crate::flash::bitmapdata::BmpData>,
    ) -> O<Vec<Piece>> {
        const PIECE: usize = 256;
        let n = reavers.len();
        let pieces = n.div_ceil(PIECE);
        // (each piece starts from kept buffers)
        let mut outs: Vec<Option<Piece>> = (0..pieces)
            .map(|_| {
                let mut pc = Piece { d: [draw_buf(), draw_buf(), draw_buf(), draw_buf()], p: [None, None, None, None], b: Default::default() };
                if dst.is_some() {
                    pc.b = [prep_buf(), prep_buf(), prep_buf(), prep_buf()];
                }
                Some(pc)
            })
            .collect();
        let to = crate::render::pool::SharedMut(outs.as_mut_ptr());
        let from = crate::render::pool::SharedMut(reavers.as_ptr() as *mut *mut Obj);
        let (mbp, bn) = (*mbp, *buff_nr);
        let dp = dst.map(|d| d as usize);
        crate::render::pool::items(pieces, &|c| {
            let one = |mut pc: Piece| -> O<Piece> {
                for i in c * PIECE..((c + 1) * PIECE).min(n) {
                    let r = rv_one(&**from.ptr().add(i), &mbp, legs, auras, r21)?;
                    let (dark, frozen, cursed) = r.flags();
                    let [d0, d1, d2, d3] = &mut pc.d;
                    if legs {
                        for p in r.legs.iter() {
                            part(k, &mbp, p, dark, frozen, cursed, d0)?;
                        }
                    }
                    part(k, &mbp, &r.body, dark, frozen, cursed, d1)?;
                    if r.bits & RV_LONG != 0 {
                        part(k, &mbp, &r.long, dark, frozen, cursed, d1)?;
                    }
                    if auras {
                        buffs(&bn, r.x, r.y, r.buff_f, r.buffs, d1)?;
                    }
                    for p in r.arms.iter() {
                        base(k, &mbp, p.s as usize, p.f as usize, p.x, p.y, dark, d2)?;
                    }
                    for p in r.arms.iter() {
                        over(k, &mbp, p.s as usize, p.f as usize, p.x, p.y, frozen, cursed, d2)?;
                    }
                    if !(dark || frozen || cursed) {
                        let h = r.head;
                        base(k, &mbp, h.s as usize, h.f as usize, h.x, h.y, false, d3)?;
                    }
                    if r.bits & RV_SHIELD != 0 && shields {
                        let (b, rr) = sh?;
                        d3.push(Draw { src: b, rect: rr, at: pt(r.x - 32.0, r.y - 32.0), alpha: Val::NULL, apt: (0.0, 0.0) });
                    }
                }
                if let Some(dp) = dp {
                    for j in 0..4 {
                        let buf = std::mem::take(&mut pc.b[j]);
                        pc.p[j] = Some(crate::flash::bitmapdata::Prepped::make(dp as *const _, r7, &pc.d[j], buf));
                    }
                }
                Some(pc)
            };
            unsafe {
                let slot = &mut *to.ptr().add(c);
                *slot = slot.take().and_then(one);
            }
        });
        outs.into_iter().collect()
    }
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
static HB: rm::Cell<Hb> = rm::Cell(std::sync::OnceLock::new());
static MC: rm::Cell<Mc> = rm::Cell(std::sync::OnceLock::new());
static SP: rm::Cell<Sp> = rm::Cell(std::sync::OnceLock::new());
static SH: rm::Cell<Sh> = rm::Cell(std::sync::OnceLock::new());

const MONSTER_NAME: &str = "com.giab.games.gccs.steam.entity::Monster";

/// How far out of the monster bitmaps a monster may stand and still show
/// a part (its limbs, shield or buff reach about half this).
const MARGIN: f64 = 64.0;

/// Remaster: at most this many monsters of a kind drawn (0: no bound);
/// past it the per-cell limit is lowered until they fit, so a horde's
/// crowded cells show fewer of the monsters piled up in them. What is drawn
/// (and given a health bar) is all it changes: _canRender is read only by
/// renderMonsters and renderHealthBars. GCCS_HORDE_DRAW=N.
fn horde_cap() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_HORDE_DRAW").ok().and_then(|v| v.parse().ok()).unwrap_or(2500))
}

/// How many monsters the game's own rule draws (`cell`: each monster's
/// cell, cells of their own off the field, where all are drawn; `out`:
/// drawn, `gone`: not; `limit`: per field cell).
fn drawn_as_now(cell: &[u32], out: u32, gone: u32, limit: f64, per: &mut Vec<u32>) -> usize {
    const FIELD: usize = 4096;
    per.clear();
    per.resize(FIELD, 0);
    let mut n = 0usize;
    for &c in cell {
        if c == out || (c != gone && c >= 1 << 30) {
            n += 1;
        } else if c != gone {
            if let Some(k) = per.get_mut(c as usize) {
                *k += 1;
            } else {
                n += 1;
            }
        }
    }
    let lim = if limit >= 1.0 { limit.min(1e6).ceil() as u32 } else { 0 };
    n + per.iter().map(|&k| k.min(lim) as usize).sum::<usize>()
}

/// The earlier horde draw (GCCS_HORDE_LIST_ORDER=1, for comparison): the
/// per-cell limit lowered until at most horde_cap() are drawn, the first
/// in list order in each cell (cells off the field included).
fn horde_limit_list_order(cell: &[u32], out: u32, gone: u32, limit: f64) -> f64 {
    let cap = horde_cap();
    let mut per = vec![0u32; 4096 + 65536];
    for &c in cell {
        if c != out && c != gone {
            let k = if c >= 1 << 30 { 4096 + (c & 0xffff) as usize } else { c as usize };
            if let Some(p) = per.get_mut(k) {
                *p += 1;
            }
        }
    }
    let ks: Vec<u32> = per.into_iter().filter(|&k| k > 0).collect();
    let fixed = cell.iter().filter(|&&c| c == out).count();
    let mut l = limit.min(1e6).ceil().max(1.0) as u32;
    while l > 1 && fixed + ks.iter().map(|&k| k.min(l) as usize).sum::<usize>() > cap {
        l -= 1;
    }
    limit.min(l as f64)
}

/// The horde draw: which monsters of a horde are drawn when the game's
/// rule would draw more than horde_cap().
///
/// The game draws the first monsters of the list in each crowded tile, so
/// the ones shown change whenever a monster walks into or out of a tile:
/// with the cap lowered, that is nearly every monster every frame, and
/// the horde flickers. Here each monster has a fixed rank (from its
/// address) and is drawn while its rank is under L / (the crowd where it
/// stands): the crowd is a per-tile count smoothed over frames and read
/// between tile centres, and L (the drawn per tile) is chosen so about
/// horde_cap() are drawn, also smoothed. A monster walking through a
/// crowd of about the same size keeps being drawn, or not; the share
/// drawn changes gradually where the crowd thins.
mod horde {
    /// tile size of the crowd grid (the game's tiles)
    const TILE: f64 = 17.0;
    /// how fast the crowd grid and L follow the monsters (per frame)
    const FOLLOW: f32 = 0.15;
    const FOLLOW_L: f64 = 0.1;
    /// hysteresis of the drawn test
    const STAY: f32 = 2.0;

    /// a constant, or a value from the environment (for tuning)
    fn tune(name: &str, d: f64) -> f64 {
        std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
    }

    struct H {
        on: bool,
        gw: usize,
        gh: usize,
        crowd: Vec<f32>,
        l: f64,
    }

    static mut HS: [Option<H>; 3] = [None, None, None];

    /// A fixed number in [0, 1) for a monster.
    #[inline(always)]
    fn rank(addr: usize) -> f32 {
        let mut z = (addr as u64 >> 6).wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 40) as f32 / (1u32 << 24) as f32
    }

    /// Whether horde drawing is on for list `kind` (0..3), given how many
    /// the game's rule draws now (on above the cap, off again below 80%
    /// of it, so it does not switch back and forth).
    pub fn active(kind: usize, as_now: usize, cap: usize) -> bool {
        let h = unsafe { &mut (*std::ptr::addr_of_mut!(HS))[kind] };
        let was = h.as_ref().is_some_and(|h| h.on);
        let on = cap > 0 && if was { as_now * 5 > cap * 4 } else { as_now > cap };
        match h {
            Some(h) => h.on = on,
            None if on => *h = Some(H { on, gw: 0, gh: 0, crowd: Vec::new(), l: 0.0 }),
            None => {}
        }
        if !on {
            // (start afresh next time)
            if let Some(h) = h {
                h.crowd.clear();
            }
        }
        on
    }

    /// Which monsters are drawn (`pos`: where each stands, NaN for those
    /// not placed on the grid; `objs`: their addresses; `fixed`: Some(v)
    /// for those drawn or not whatever the crowd), in `keep`.
    pub fn select(kind: usize, pos: &[(f32, f32)], objs: &[usize], was: &[bool], fixed: &(dyn Fn(usize) -> Option<bool> + Sync), limit: f64, cap: usize, (bw, bh): (f64, f64), keep: &mut [bool]) {
        let t0 = crate::clock::now_ms();
        let h = unsafe { (*std::ptr::addr_of_mut!(HS))[kind].as_mut().unwrap() };
        let m = super::MARGIN + TILE;
        let (gw, gh) = (((bw + 2.0 * m) / TILE).ceil() as usize + 1, ((bh + 2.0 * m) / TILE).ceil() as usize + 1);
        let grid = |x: f32, y: f32| -> (f32, f32) { ((x + m as f32) / TILE as f32, (y + m as f32) / TILE as f32) };
        // the crowd this frame
        // each monster's tile (on the pool), then the count of each
        const DRAWN: u32 = u32::MAX;
        const NOT: u32 = u32::MAX - 1;
        let n = pos.len();
        let mut tile = vec![0u32; n];
        {
            let out = crate::render::pool::SharedMut(tile.as_mut_ptr());
            let place = |r: std::ops::Range<usize>| {
                for i in r {
                    let t = match fixed(i) {
                        Some(true) => DRAWN,
                        Some(false) => NOT,
                        None => {
                            let (gx, gy) = grid(pos[i].0, pos[i].1);
                            ((gy as usize).min(gh - 1) * gw + (gx as usize).min(gw - 1)) as u32
                        }
                    };
                    unsafe { *out.ptr().add(i) = t };
                }
            };
            crate::render::pool::par_for(n, 8192, &place);
        }
        let mut count = vec![0f32; gw * gh];
        let mut fixed_on = 0usize;
        for &t in &tile {
            if t == DRAWN {
                fixed_on += 1;
            } else if t != NOT {
                count[t as usize] += 1.0;
            }
        }
        let t1 = crate::clock::now_ms();
        let follow = tune("GCCS_HORDE_FOLLOW", FOLLOW as f64) as f32;
        let fresh = h.crowd.len() != gw * gh;
        if fresh {
            h.crowd = count.clone();
            h.gw = gw;
            h.gh = gh;
        } else {
            for (d, &c) in h.crowd.iter_mut().zip(&count) {
                *d += follow * (c - *d);
            }
        }
        // L: about `cap` drawn in all
        let want = cap.saturating_sub(fixed_on) as f64;
        // (tiles with monsters: how many, and the crowd there)
        let busy: Vec<(f64, f64)> = count.iter().zip(&h.crowd).filter(|(&c, _)| c > 0.0).map(|(&c, &d)| (c as f64, 1.0 / d.max(1.0) as f64)).collect();
        let drawn = |l: f64| -> f64 { busy.iter().map(|&(c, inv)| c * (l * inv).min(1.0)).sum() };
        let lim = limit.max(0.0).min(1e6);
        let (mut lo, mut hi) = (0.0f64, lim);
        if drawn(hi) <= want {
            lo = hi;
        } else {
            for _ in 0..30 {
                let mid = 0.5 * (lo + hi);
                if drawn(mid) > want {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
        }
        h.l = if fresh || h.l <= 0.0 { lo } else { h.l + FOLLOW_L * (lo - h.l) };
        let l = h.l.min(lim) as f32;
        // each monster: rank under L / the crowd where it stands
        let crowd = &h.crowd;
        let at = |gx: f32, gy: f32| -> f32 {
            // between tile centres
            let (fx, fy) = ((gx - 0.5).max(0.0), (gy - 0.5).max(0.0));
            let (x0, y0) = ((fx as usize).min(gw - 1), (fy as usize).min(gh - 1));
            let (x1, y1) = ((x0 + 1).min(gw - 1), (y0 + 1).min(gh - 1));
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let r0 = crowd[y0 * gw + x0] * (1.0 - tx) + crowd[y0 * gw + x1] * tx;
            let r1 = crowd[y1 * gw + x0] * (1.0 - tx) + crowd[y1 * gw + x1] * tx;
            r0 * (1.0 - ty) + r1 * ty
        };
        let t2 = crate::clock::now_ms();
        let stay = tune("GCCS_HORDE_STAY", STAY as f64) as f32;
        let out = crate::render::pool::SharedMut(keep.as_mut_ptr());
        let run = |r: std::ops::Range<usize>| {
            for i in r {
                let v = match tile[i] {
                    DRAWN => true,
                    NOT => false,
                    _ => {
                        let (x, y) = pos[i];
                        let (gx, gy) = grid(x, y);
                        // (one drawn last frame stays until its crowd is a
                        // good deal bigger, one not drawn waits for it to
                        // be a good deal smaller: no back and forth)
                        let band = if was[i] { stay } else { 1.0 / stay };
                        rank(objs[i]) * at(gx, gy).max(1.0) < l * band
                    }
                };
                unsafe { *out.ptr().add(i) = v };
            }
        };
        let t3 = crate::clock::now_ms();
        crate::render::pool::par_for(pos.len(), 4096, &run);
        if crate::log::env_flag!("GCCS_RM_TIME") {
            eprintln!("[rm] horde parts kind {kind}: count {:.3} l {:.3} keep {:.3}", t1 - t0, t2 - t1, crate::clock::now_ms() - t3);
        }
    }
}

#[inline(always)]
fn l_class(c: *mut ClassRt) -> usize {
    c as usize
}

fn m_can(o: &Obj) -> bool {
    rm::layout(&RM, o.class, MONSTER_NAME, Rm::resolve).is_some_and(|l| o.slots[l.can_render].0 == abi::TRUE)
}

/// A class object by its short name (None unless exactly one class has it).
fn class_named(n: &str) -> Option<Val> {
    let vm = crate::vm::vm();
    let suffix = format!("::{n}");
    let mut it = vm.classes_by_name.iter().filter(|(k, _)| k.ends_with(&suffix) || k.as_str() == n);
    let (_, &c) = it.next()?;
    if it.next().is_some() || unsafe { (*c).class_obj.is_null() } {
        return None;
    }
    Some(Val::obj(unsafe { (*c).class_obj }))
}

/// GCCS_FAST_WHY=1: say (once per place) why a fast method left the work to
/// the translated one.
fn why(place: &'static str) {
    static SEEN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    if crate::log::env_flag!("GCCS_FAST_WHY") {
        let mut s = SEEN.lock().unwrap();
        if !s.contains(&place) {
            s.push(place);
            eprintln!("[fast] fell back: {place}");
        }
    }
}

// ------------------------------------------------------------------ Tower.tryToFindCreatureTarget

/// Tower.tryToFindCreatureTarget(isTrap): pick a target among the monsters
/// in range, by the gem's target priority.
unsafe extern "C" fn tower_find_target(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let _t = PhaseTimer::start(2);
    if argc >= 1 {
        if let Some(trap) = boolean(Val(*argv)) {
            if let Some(r) = find_target_fast(Val(this), trap) {
                return ret(r);
            }
        }
    }
    why("tryToFindCreatureTarget");
    note_fallback(11);
    orig(11)(env, this, argc, argv)
}

/// The value of a plain slot `name` of `o` (None for anything else).
#[inline]
unsafe fn slot_val(o: Val, name: &str) -> Option<Val> {
    match binding_of(o, name)? {
        (p, Binding::Slot { idx, .. }) => (&(*p).slots).get(idx as usize).copied(),
        _ => None,
    }
}

/// The value of an ENumber (None unless it is exactly one).
#[inline(always)]
fn en_exact(v: Val) -> Option<f64> {
    let o = v.as_obj()?;
    Some(enumber_value(o, enumber(o)?))
}

/// The method when no shadow projectile, shadow, specter, apparition,
/// guardian or spire is on the field (then only the monsters can be
/// targets), or None (nothing done: everything up to the choice only
/// reads) to leave it to the translated method.
unsafe fn find_target_fast(this: Val, trap: bool) -> Option<RF<Val>> {
    let core = gv("ingameCore").ok()?;
    let get = |o: Val, n: &str| get_field(o, n).ok();
    for list in ["shadowProjectiles", "shadows", "specters", "apparitions", "guardians", "spires"] {
        if !rm::items(get(core, list)?)?.is_empty() {
            why("tryToFindCreatureTarget: other enemies");
            return None;
        }
    }
    let gem = slot_val(this, "insertedGem")?;
    let r = en_exact(slot_val(slot_val(gem, if trap { "sd5_EnhancedOrTrap" } else { "sd4_BoundMod" })?, "range")?)?;
    let r2 = r * r;
    let tx = num(slot_val(this, "x")?)?;
    let ty = num(slot_val(this, "y")?)?;
    let list = rm::items(get(core, "monstersOnScene")?)?;
    // the lines of x, y and isKillingShotOnTheWay of a monster
    let m0 = monster(list.first()?.as_obj()?)?;
    let lines = (1u64 << (m0.x / 8).min(63)) | (1u64 << (m0.y / 8).min(63)) | (1u64 << (m0.is_killing_shot / 8).min(63));
    #[inline(always)]
    unsafe fn pf<T>(p: *const T) {
        #[cfg(target_arch = "x86_64")]
        std::arch::x86_64::_mm_prefetch(p as *const i8, std::arch::x86_64::_MM_HINT_T0);
    }
    // the choice, as the method makes it
    let prio = slot_val(gem, "targetPriority")?;
    let ids = class_named("TargetPriorityId")?;
    let arr = class_named("Array")?;
    let numeric = get(arr, "NUMERIC")?;
    let descending = get(arr, "DESCENDING")?;
    let mut case = 8;
    for (k, name) in ["STRUCTURE", "NEAREST_TO_ORB", "HIGHEST_BANISHMENT_COST_SPECIAL", "LEAST_HIT_POINTS", "RANDOM", "GIANTS", "SWARMLINGS", "SHIELDED_HIGHEST_ARMOR"].iter().enumerate() {
        if crate::conv::strict_equals(get(ids, name)?, prio) {
            case = k;
            break;
        }
    }
    if par::stats_on() {
        PHASE[3].1 |= 1 << case;
    }
    // one ascending numeric key held in a Monster slot: read in the scan;
    // the choice is the first of the sort sortOn makes (same rows in list
    // order, same keys, same qsort and comparison)
    let slot = match case {
        0 | 1 => Some(m0.distance_from_orb),
        3 => Some(m0.hp_for_sorting),
        _ => None,
    }
    .filter(|_| !crate::log::env_flag!("GCCS_NO_FIRST_ONLY"));
    let keyed = std::sync::atomic::AtomicBool::new(slot.is_some());
    // the monsters in range, in list order: pieces of the list scanned on
    // the pool (it only reads), joined in order
    let n = list.len();
    let _scan = PhaseTimer::start(3);
    const PIECE: usize = 4096;
    let pieces = n.div_ceil(PIECE);
    let mut found: Vec<Vec<(Val, u64)>> = (0..pieces).map(|_| Vec::new()).collect();
    let bad = std::sync::atomic::AtomicBool::new(false);
    let mclass = m0.class as usize;
    {
        let out = crate::render::pool::SharedMut(found.as_mut_ptr());
        let scan = |c: usize| {
            let (a, b) = (c * PIECE, ((c + 1) * PIECE).min(n));
            let cand = &mut *out.ptr().add(c);
            for i in a..b {
                if let Some(o) = list.get(i + 16).and_then(|v| v.as_obj()) {
                    pf(o as *const Obj);
                }
                if let Some(o) = list.get(i + 8).and_then(|v| v.as_obj()) {
                    if o.class as usize == mclass {
                        let s = o.slots.as_ptr() as *const u8;
                        let mut b = lines;
                        while b != 0 {
                            pf(s.add(b.trailing_zeros() as usize * 64));
                            b &= b - 1;
                        }
                    }
                }
                let v = list[i];
                let ok = (|| -> Option<()> {
                    let o = v.as_obj()?;
                    let m = par::mon_of(o)?;
                    let s = &o.slots;
                    let dx = dbl(s[m.x])? - tx;
                    let dy = dbl(s[m.y])? - ty;
                    if r2 > dx * dx + dy * dy && !boolean(s[m.is_killing_shot])? {
                        let mut key = 0;
                        if let Some(k) = slot {
                            match num(s[k]) {
                                Some(x) => key = crate::builtins::array::sort_key(x, false, false),
                                None => keyed.store(false, std::sync::atomic::Ordering::Relaxed),
                            }
                        }
                        cand.push((v, key));
                    }
                    Some(())
                })();
                if ok.is_none() {
                    bad.store(true, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
            }
        };
        if n < 2 * PIECE {
            for c in 0..pieces {
                scan(c);
            }
        } else {
            crate::render::pool::items(pieces, &scan);
        }
    }
    if bad.load(std::sync::atomic::Ordering::Relaxed) {
        why("tryToFindCreatureTarget: not a monster");
        return None;
    }
    let total = found.iter().map(|f| f.len()).sum();
    let mut cand: Vec<Val> = Vec::with_capacity(total);
    let mut rows: Vec<(u64, u32)> = Vec::with_capacity(total);
    for f in found {
        for (v, k) in f {
            rows.push((k, cand.len() as u32));
            cand.push(v);
        }
    }
    drop(_scan);
    if par::stats_on() {
        PHASE[4].1 += cand.len() as u32;
    }
    if cand.is_empty() {
        return Some(Ok(Val::UNDEF));
    }
    let (n_i, d_i) = (rm::int(numeric)?, rm::int(descending)?);
    let first_only = match slot {
        Some(_) if keyed.load(std::sync::atomic::Ordering::Relaxed) => {
            let _sort = PhaseTimer::start(4);
            let r: Result<(), ()> = crate::builtins::array::qsort_first(&mut rows, &mut |a: &(u64, u32), b: &(u64, u32)| Ok(a.0.cmp(&b.0)));
            r.ok()?;
            Some(cand[rows[0].1 as usize])
        }
        _ => None,
    };
    let run = || -> RF<Val> {
        if let Some(t) = first_only {
            set_field(this, "target", t)?;
            match binding_of(this, "isTargetMarkableForDeath") {
                Some((p, b)) => props::write_binding(this, p, &b, Val::TRUE, true)?,
                None => set_field(this, "isTargetMarkableForDeath", Val::TRUE)?,
            }
            return Ok(Val::UNDEF);
        }
        let cv = Val::obj(crate::vm::vm().new_array(cand));
        let s = |t: &str| Val::str(crate::vm::vm().intern(t));
        let a = |items: Vec<Val>| Val::obj(crate::vm::vm().new_array(items));
        let sort = |names: Vec<Val>, opts: Val| -> RF<()> { call_on(cv, "sortOn", &[a(names), opts]).map(|_| ()) };
        let first = |_: ()| -> RF<()> { set_field(this, "target", elem_get(cv, 0)?) };
        match case {
            0 | 1 => first(sort(vec![s("distanceFromOrb")], numeric)?)?,
            2 => first(sort(vec![s("carriedOrbletsNum")], numeric)?)?,
            3 => first(sort(vec![s("hpForSorting")], numeric)?)?,
            4 => {
                let len = rm::items(cv).map_or(0, |x| x.len()) as f64;
                let i = libm::floor(crate::builtins::math::random() * len - 0.01);
                let v = props::get_rt(cv, &NsSpec::One(NS_PUBLIC), raw(i))?;
                set_field(this, "target", v)?;
            }
            5 => first(sort(vec![s("isGiantForSorting"), s("distanceFromOrb")], a(vec![Val::int(n_i | d_i), numeric]))?)?,
            6 => first(sort(vec![s("isSwarmlingForSorting"), s("distanceFromOrb")], a(vec![Val::int(n_i | d_i), numeric]))?)?,
            7 => first(sort(vec![s("shield"), s("armorLevelForSorting")], a(vec![Val::int(n_i | d_i), Val::int(n_i | d_i)]))?)?,
            _ => {}
        }
        match binding_of(this, "isTargetMarkableForDeath") {
            Some((p, b)) => props::write_binding(this, p, &b, Val::TRUE, true)?,
            None => set_field(this, "isTargetMarkableForDeath", Val::TRUE)?,
        }
        Ok(Val::UNDEF)
    };
    Some(run())
}

// ------------------------------------------------------------------ IngameRenderer2.renderHealthBars

/// IngameRenderer2.renderHealthBars(): the monsters' health bars and status
/// icons.
unsafe extern "C" fn render_health_bars(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let _t = PhaseTimer::start(1);
    if let Some(r) = health_bars_fast(Val(this)) {
        return ret(r);
    }
    why("renderHealthBars");
    note_fallback(10);
    orig(10)(env, this, argc, argv)
}

/// One monster's bar: where it goes, which part of the sheet, and its icons
/// (from `icons[i0..i1]`: source bitmap and x).
struct Bar {
    x: f64,
    y: f64,
    rx: f64,
    ry: f64,
    i0: u32,
    i1: u32,
}

/// The monsters' part of renderHealthBars, or None (nothing done) to leave it
/// to the translated method. Everything is read and checked first (reads
/// only), then drawn with the same copyPixels calls. The other enemies'
/// lists (apparitions, guardians, spires, specters, shadows) must be empty.
unsafe fn health_bars_fast(this: Val) -> Option<RF<Val>> {
    use rm::*;
    let get = |o: Val, n: &str| get_field(o, n).ok();
    let prefs = class_named("Prefs")?;
    let timer = get(prefs, "healthBarsFadeoutTimer")?;
    let timer = num(timer)?;
    if timer < 0.1 {
        why("renderHealthBars: off (timer)");
        return Some(Ok(Val::UNDEF));
    }
    let core = get(this, "core")?;
    for list in ["apparitions", "guardians", "spires", "specters", "shadows"] {
        if !items(get(core, list)?)?.is_empty() {
            why("renderHealthBars: other enemies");
            return None;
        }
    }
    let sheet = bitmap(get(class_named("SpriteSheetBank")?, "bmpdHealthBarSheet")?)?;
    let dst = bitmap(get(get(this, "cnt")?, "bmpdWeatherAndHealthBars")?)?;
    let cls_this = Val::obj((*this.as_obj()?.class).class_obj);
    let icon_rect = get(cls_this, "rectHbIcon")?;
    let monsters = items(get(core, "monstersOnScene")?)?;
    let en = |v: Val| -> Option<f64> {
        let o = v.as_obj()?;
        Some(enumber_value(o, enumber(o)?))
    };
    // the bars, gathered in pieces of the list on the pool (reads only),
    // joined in list order; the icons' bitmaps checked here after
    const PIECE: usize = 4096;
    let n = monsters.len();
    let pieces = n.div_ceil(PIECE);
    let mut parts: Vec<(Vec<Bar>, Vec<(Val, f64)>)> = (0..pieces).map(|_| (Vec::new(), Vec::new())).collect();
    let bad = std::sync::atomic::AtomicBool::new(false);
    {
        let out = crate::render::pool::SharedMut(parts.as_mut_ptr());
        let gather = |c: usize| {
            let (bars, icons) = &mut *out.ptr().add(c);
            let ok = (|| -> Option<()> {
                for &v in &monsters[c * PIECE..((c + 1) * PIECE).min(n)] {
                    let (o, l) = of(v, &HB, MONSTER_NAME, Hb::resolve)?;
                    let s = &o.slots;
                    if !boolean(s[l.can_render])? {
                        continue;
                    }
                    let t = crate::conv::f64_to_i32(dbl(s[l.health_bar_time_left])?);
                    if !(t > 0) {
                        continue;
                    }
                    let (x, y) = (dbl(s[l.x])?, dbl(s[l.y])?);
                    let rx = clif_fmin(4.0, t as f64 - 1.0) * 24.0;
                    let ry = 4.0 * libm::floor(22.0 * en(s[l.hp])? / en(s[l.hp_max])?);
                    let i0 = small(icons.len())?;
                    let ids = items(s[l.hb_icon_ids])?;
                    let xs = s[l.hb_icon_xs];
                    for (k, &id) in ids.iter().enumerate() {
                        icons.push((id, x + num(at(xs, k)?)?));
                    }
                    bars.push(Bar { x: x - 12.0, y: y - 30.0, rx, ry, i0, i1: small(icons.len())? });
                }
                Some(())
            })();
            if ok.is_none() {
                bad.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        };
        if pieces < 2 {
            (0..pieces).for_each(gather);
        } else {
            crate::render::pool::items(pieces, &gather);
        }
    }
    if bad.load(std::sync::atomic::Ordering::Relaxed) {
        why("renderHealthBars: not a Monster");
        return None;
    }
    let mut bars: Vec<Bar> = Vec::with_capacity(parts.iter().map(|p| p.0.len()).sum());
    let mut icons: Vec<(Val, f64)> = Vec::new();
    for (pb, pi) in parts {
        let base = small(icons.len())?;
        for (id, x) in pi {
            icons.push((bitmap(id)?, x));
        }
        for mut b in pb {
            b.i0 = small(base as usize + b.i0 as usize)?;
            b.i1 = small(base as usize + b.i1 as usize)?;
            bars.push(b);
        }
    }
    if !(rect(icon_rect)?.0 == icon_rect) {
        return None;
    }
    let cls = crate::flash::cls();
    let run = || -> RF<Val> {
        // the method's own Rectangle(0, 0, 24, 4) and Point()
        let r = props::construct(cls.rectangle, &[Val::int(0), Val::int(0), Val::int(24), Val::int(4)])?;
        let p = props::construct(cls.point, &[])?;
        for b in &bars {
            Env::set(p, b.x, b.y);
            Env::set(r, b.rx, b.ry);
            crate::flash::bitmapdata::copy_pixels(dst, &[sheet, r, p, Val::NULL, Val::NULL, Val::TRUE])?;
            let py = b.y + 9.0;
            for &(src, px) in &icons[b.i0 as usize..b.i1 as usize] {
                Env::set(p, px, py);
                crate::flash::bitmapdata::copy_pixels(dst, &[src, icon_rect, p, Val::NULL, Val::NULL, Val::TRUE])?;
            }
        }
        Ok(Val::UNDEF)
    };
    Some(run())
}

/// IngameRenderer.renderMonsters(), or None (nothing drawn into the
/// third bitmap yet) to leave it to the translated method.
unsafe fn render_monsters_fast(this: Val) -> Option<RF<Val>> {
    use rm::*;
    let get = |o: Val, n: &str| get_field(o, n).ok();
    let class = class_named;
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
    // what the monster bitmaps show (a monster off the field and wholly out
    // of them draws nothing: not drawn at all)
    let dims = |b: Val| -> Option<(f64, f64)> { Some((num(get(b, "width")?)?, num(get(b, "height")?)?)) };
    let (w7, h7) = dims(r7)?;
    let (w8, h8) = dims(r8)?;
    let (bw, bh) = (w7.max(w8), h7.max(h8));
    let cull = !crate::log::env_flag!("GCCS_NO_CULL");
    // _canRender: on the field, as many per tile as Prefs allow
    let mut visible = |kind: usize, list: &str, limit: &str| -> Option<(Val, Vec<&'static mut Obj>, Vec<*mut Obj>)> {
        let lv = get(core, list)?;
        let items = rm::items(lv)?;
        let limit = num(get(prefs, limit)?)?;
        let n = items.len();
        let mut all: Vec<&'static mut Obj> = Vec::with_capacity(n);
        for &v in items.iter() {
            all.push(v.as_obj()?);
        }
        let mut shown = vec![];
        if n == 0 {
            return Some((lv, all, shown));
        }
        let l = rm::layout(&RM, all[0].class, MONSTER_NAME, Rm::resolve)?;
        let (lx, ly, lcs, lcr) = (l.x, l.y, l.current_sector, l.can_render);
        // what the test reads of each monster, read on the pool: its cell if
        // it is on the field (else OUT)
        const OUT: u32 = u32::MAX;
        const GONE: u32 = u32::MAX - 1;
        const OFF: u32 = 1 << 30;
        let mut cell = vec![0u32; n];
        // (where each stands, for the horde draw)
        let mut pos = vec![(0f32, 0f32); n];
        // (and whether it was drawn last frame)
        let mut was = vec![false; n];
        let bad = std::sync::atomic::AtomicBool::new(false);
        {
            let out = crate::render::pool::SharedMut(cell.as_mut_ptr());
            let pos_out = crate::render::pool::SharedMut(pos.as_mut_ptr());
            let was_out = crate::render::pool::SharedMut(was.as_mut_ptr());
            let ap = crate::render::pool::SharedMut(all.as_ptr() as *mut &'static mut Obj);
            let cls = l_class(all[0].class);
            let read = |r: std::ops::Range<usize>| {
                for i in r {
                    let o = &**ap.ptr().add(i);
                    let ok = (|| -> Option<u32> {
                        if o.class as usize != cls {
                            return None;
                        }
                        let x = dbl(o.slots[lx])?;
                        let y = dbl(o.slots[ly])?;
                        *pos_out.ptr().add(i) = (x as f32, y as f32);
                        *was_out.ptr().add(i) = o.slots[lcr] == Val::TRUE;
                        if x > 0.0 && y > 0.0 && y < 610.0 && x < (17 * 54 + 17) as f64 {
                            let cs = idx(o.slots[lcs])?;
                            (cs < GONE as usize).then_some(cs as u32)
                        } else if cull && !(x > -MARGIN && y > -MARGIN && x < bw + MARGIN && y < bh + MARGIN) {
                            Some(GONE)
                        } else if x.is_finite() && y.is_finite() {
                            // (a cell of its own off the field)
                            let c = |v: f64| ((libm::floor(v / 17.0) as i64 + 128) & 255) as u32;
                            Some(OFF | c(y) << 8 | c(x))
                        } else {
                            Some(OUT)
                        }
                    })();
                    match ok {
                        Some(c) => *out.ptr().add(i) = c,
                        None => bad.store(true, std::sync::atomic::Ordering::Relaxed),
                    }
                }
            };
            if n < 4096 {
                read(0..n);
            } else {
                crate::render::pool::par_for(n, 2048, &read);
            }
        }
        if bad.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        // a horde: fewer drawn, chosen so they stay the same from frame to
        // frame (see horde_cap and mod horde)
        let mut per = Vec::new();
        let cap = horde_cap();
        let list_order = crate::log::env_flag!("GCCS_HORDE_LIST_ORDER") && n > cap && cap > 0 && drawn_as_now(&cell, OUT, GONE, limit, &mut per) > cap;
        let (limit, mut off_n) = if list_order { (horde_limit_list_order(&cell, OUT, GONE, limit), vec![0u32; 65536]) } else { (limit, Vec::new()) };
        let keep = if list_order {
            None
        } else if n > cap && cap > 0 && horde::active(kind, drawn_as_now(&cell, OUT, GONE, limit, &mut per), cap) {
            let mut keep = vec![false; n];
            let objs: Vec<usize> = all.iter().map(|o| &**o as *const Obj as usize).collect();
            let cell = &cell;
            let fixed = move |i: usize| -> Option<bool> {
                match cell[i] {
                    GONE => Some(false),
                    OUT => Some(true),
                    _ => None,
                }
            };
            let t0 = crate::clock::now_ms();
            horde::select(kind, &pos, &objs, &was, &fixed, limit, cap, (bw, bh), &mut keep);
            if crate::log::env_flag!("GCCS_RM_TIME") {
                eprintln!("[rm] horde select kind {kind}: {:.3} ms", crate::clock::now_ms() - t0);
            }
            Some(keep)
        } else {
            None
        };
        // monsterRenderFields[currentSector]++ < limit, in list order (the
        // count is the game's, whatever the horde draw shows)
        let mut on = vec![false; n];
        let horde_stats = crate::log::env_flag!("GCCS_HORDE_STATS");
        let (mut flips, mut drawn_n, mut pops, mut seen) = ([0usize; 2], 0usize, 0usize, [0usize; 2]);
        for i in 0..n {
            let mut v = if cell[i] == GONE {
                false
            } else if cell[i] == OUT {
                true
            } else if cell[i] >= OFF {
                // off the field: all drawn (but for the list-order horde)
                !list_order || {
                    let k = &mut off_n[(cell[i] & 0xffff) as usize];
                    *k += 1;
                    ((*k - 1) as f64) < limit
                }
            } else {
                let cs = cell[i] as usize;
                let old = num(*fields.get(cs)?)?;
                fields[cs] = raw(old + 1.0);
                old < limit
            };
            if let Some(k) = &keep {
                v = k[i];
            }
            if horde_stats {
                let was = was[i];
                flips[(was != v) as usize] += 1;
                drawn_n += v as usize;
                pops += (was != v && cell[i] != GONE) as usize;
                let (x, y) = pos[i];
                let inside = x > 0.0 && y > 0.0 && (x as f64) < bw && (y as f64) < bh;
                if was != v && inside {
                    seen[v as usize] += 1;
                }
            }
            on[i] = v;
            if v {
                shown.push(&*all[i] as *const Obj as *mut Obj);
            }
        }
        if horde_stats && n > 0 {
            let _ = flips;
            eprintln!("[horde] kind {kind} n {n} drawn {drawn_n} popped {pops} in_view_hidden {} in_view_shown {}", seen[0], seen[1]);
        }
        {
            let ap = crate::render::pool::SharedMut(all.as_ptr() as *mut &'static mut Obj);
            let on = &on;
            let write = |r: std::ops::Range<usize>| {
                for i in r {
                    let o = &mut **ap.ptr().add(i);
                    o.slots[lcr] = Val::bool(on[i]);
                }
            };
            if n < 4096 {
                write(0..n);
            } else {
                crate::render::pool::par_for(n, 2048, &write);
            }
        }
        Some((lv, all, shown))
    };
    let t_vis = crate::clock::now_ms();
    let (giants_v, _, giants) = visible(0, "monstersOnSceneGiant", "_giantRenderLimitPerTile")?;
    let (reavers_v, _, reavers) = visible(1, "monstersOnSceneReaver", "_reaverRenderLimitPerTile")?;
    let (_, swarm_all, _) = visible(2, "monstersOnSceneSwarmling", "_swarmlingRenderLimitPerTile")?;
    if lazy_limbs() && par::on() {
        limbs_of(&giants);
        limbs_of(&reavers);
    }
    if crate::log::env_flag!("GCCS_RM_TIME") {
        let sw = swarm_all.iter().filter(|o| m_can(o)).count();
        eprintln!("[rm] shown giants {} reavers {} swarmlings {} of {}", giants.len(), reavers.len(), sw, swarm_all.len());
    }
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
        rec: (!crate::log::env_flag!("GCCS_RM_NO_BATCH")).then(|| std::cell::RefCell::new(Rec { dst: Val::UNDEF, chunks: Vec::new() })),
    };
    let m = |o: &Obj| -> Option<&'static Rm> { rm::layout(&RM, o.class, MONSTER_NAME, Rm::resolve) };
    let flags = |o: &Obj, l: &Rm| -> Option<(bool, bool, bool)> { Some((boolean(o.slots[l.is_dark])?, boolean(o.slots[l.is_frozen])?, boolean(o.slots[l.is_cursed])?)) };
    let elem_n = |a: Val, i: usize| -> Option<f64> { num(at(a, i)?) };
    // everything the reaver passes read of each drawn reaver, read once and
    // on several threads (nothing changes a monster while this method runs)
    let t_g = crate::clock::now_ms();
    // (copies recorded: the reaver passes' copies are made there too, with
    // their log entries; the tables and statics they read first)
    let mut built: Option<Vec<rdraw::Piece>> = None;
    let rv = if e.rec.is_some() {
        let sh = if e.shields { (|| Some((get(cls_this, "bmpdShieldReaver")?, rdraw::rect4(get(cls_this, "vRectShieldReaver")?)?)))() } else { None };
        let buff_nr = tables("buffNrBmpds", "buffNrRects", "buffNrBasePts")?;
        let k = rdraw::Dk { tomb: e.tomb, freeze: e.freeze, curse: e.curse };
        let b7 = crate::flash::bitmapdata::bmp_q(r7).ok()?;
        let dst = crate::flash::bitmapdata::Batch::ok(b7, 0).then_some(b7 as *const _);
        built = Some(rdraw::build(&reavers, &mbp, r22, r23, r21, &k, &buff_nr, e.shields, sh, r7, dst)?);
        Vec::new()
    } else {
        rv_gather(&reavers, &mbp, r22, r23, r21)?
    };
    unsafe { RM_COPY_MS = crate::clock::now_ms() - t_g };
    let batched = built.is_some();
    let mut pass = |j: usize| -> O<()> {
        for pc in built.as_mut()? {
            e.record_chunk(r7, std::mem::take(&mut pc.d[j]), pc.p[j].take())?;
        }
        Some(())
    };
    let shield = |dst: Val, o: &Obj, l: &Rm, d: f64, bmp: &str, rect_n: &str| -> Option<()> {
        if int(o.slots[l.shield])? > 0 && e.shields {
            Env::set(e.r6, dbl(o.slots[l.x])? - d, dbl(o.slots[l.y])? - d);
            e.copy(dst, get(cls_this, bmp)?, get(cls_this, rect_n)?, Val::NULL)?;
        }
        Some(())
    };

    // GCCS_RM_TIME: how long each part takes
    let timed = crate::log::env_flag!("GCCS_RM_TIME");
    let mut tl: Vec<(&str, f64)> = Vec::new();
    let mut mark = |what: &'static str| {
        if timed {
            tl.push((what, crate::clock::now_ms()));
        }
    };
    mark("start");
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
        if batched {
            pass(0)?;
        } else {
            for r in rv.iter() {
                let (dark, frozen, cursed) = r.flags();
                for p in r.legs.iter() {
                    e.part(r7, &mbp, p.s as usize, p.f as usize, p.x, p.y, dark, frozen, cursed)?;
                }
            }
        }
    }
    mark("legs");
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
    mark("meat+glegs");
    // reavers' bodies
    same("monstersOnSceneReaver", reavers_v)?;
    if batched {
        pass(1)?;
        pass(2)?;
        pass(3)?;
    }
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
    mark("reavers");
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
    mark("giants+r9prep");
    // from here on it is done here
    e.flush()?;
    mark("flush");
    drop(mark);
    if timed {
        eprintln!("[rm] parts {}", tl.windows(2).map(|w| format!("{} {:.2}", w[1].0, w[1].1 - w[0].1)).collect::<Vec<_>>().join(", "));
    }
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
            eprintln!("[rm] gather {:.2} ms", { RM_COPY_MS });
            for (k, b) in [("r7", r7), ("r8", r8), ("r9", r9)] {
                if let Ok(d) = crate::flash::bitmapdata::bmp_q(b) {
                    eprintln!("[rm] {k} {:?}", d.dbg_state());
                }
            }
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


#[path = "fast_par.rs"]
mod par;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_as_the_game_reads_it() {
        let of = |s: &str| base64_bytes(&s.encode_utf16().collect::<Vec<_>>());
        assert_eq!(of("TWFuTWE="), b"ManMa");
        assert_eq!(of("TWFuTQ=="), b"ManM");
        assert_eq!(of("+/+/"), [0xFB, 0xFF, 0xBF]);
        // cut short: the rest comes from the group before
        assert_eq!(of("TWFuTQ"), of("TWFuTQFu"));
    }

    /// Every method an entry copies has a fingerprint, and each entry that
    /// has a list names itself in it.
    #[test]
    fn copies_are_known() {
        for (k, e) in ENTRIES.iter().enumerate() {
            let list: Vec<&str> = copies(k).iter().flat_map(|l| l.iter().copied()).collect();
            assert!(list.is_empty() || list.contains(&e.name), "{}", e.name);
            for name in list {
                assert!(MADE_FROM.iter().any(|(n, _)| *n == name), "{name}");
            }
        }
    }
}
