//! Monsters in parallel.
//!
//! IngameCore.doEnterFrameGeneral calls doEnterFrame on every monster of
//! monstersOnScene in order (`for i < monstersOnScene.length`), ignoring
//! the result. Most monsters, most frames, change only their own fields,
//! arrays and ENumbers, and draw from the one random generator. Those can
//! run at the same time, if each draws exactly the numbers it would have
//! drawn in order.
//!
//! When the loop calls the first monster of a run, `batch` works out the
//! next monsters together, before the loop gets to them:
//!
//! 1. plan (parallel, nothing written): each monster's doEnterFrame is run
//!    on a private overlay (writes go to a list, reads look there first),
//!    with a stand-in generator that counts draws. The result: the monster
//!    only touches itself (P) and how many numbers it draws; or it would
//!    call into the game (X: poison, reaching the orb, dying, an orblet,
//!    anything unexpected); or what it draws decides what it does next
//!    (D: a new path cell with more steps to go this frame). The one other
//!    draw that decides something, a swarmling's "change now?", is noted
//!    with its timer and settled in step 2.
//! 2. order (game thread): in list order, each P monster gets the place
//!    of its first number in the stream; D monsters are run there and then
//!    with the real generator (on the overlay, so that if they turn out to
//!    need the game nothing is changed: the batch ends before them). The
//!    batch ends at the first X. The numbers are drawn from the generator
//!    as they are needed, so it ends where the serial run would leave it.
//! 3. run (parallel): every P monster runs for real, reading its numbers
//!    from its place in the stream, limb frames included (no deferred job).
//!
//! The loop's next calls, up to the end of the batch, only return the
//! stored results; an X monster runs when its call comes, as before, and
//! the next call starts a new batch. Nothing the loop or the game sees
//! differs from the serial run: P monsters read nothing another monster
//! writes, and the order of the draws is the order of the list.
//!
//! GCCS_NO_PAR=1: one monster at a time (as before). GCCS_PAR_STATS=1:
//! batches, sizes and kinds every 60 frames.

use super::*;
use crate::conv::f64_to_i32;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Stop {
    /// needs the game (runs serially)
    X,
    /// what it draws decides what it does (runs in step 2)
    D,
}
use Stop::{D, X};

// the line of the last X (GCCS_PAR_WHY)
thread_local! {
    static XLINE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// (plan) a monster that reaches its target node: 1 << 31 | the leg
    /// pulls its later steps make << 8 | the step
    static XJ: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cold]
fn xl(line: u32) -> Stop {
    XLINE.with(|c| c.set(line));
    X
}

// ------------------------------------------------------------------ memory

/// Where reads and writes go.
pub(super) trait Mem {
    /// writes go to the objects
    const REAL: bool;
    unsafe fn rd(&self, p: *const Val) -> Val;
    unsafe fn wr(&mut self, p: *mut Val, v: Val);
    /// `p` is about to be written outside `wr` (limb frames)
    #[inline(always)]
    unsafe fn note(&mut self, _p: *mut Val, _n: usize) {}
}

/// The objects themselves, each old value logged first (to be put back
/// if the run turns out not to be the serial one).
struct Undo<'a> {
    log: &'a mut Vec<(usize, u64)>,
}
impl Mem for Undo<'_> {
    const REAL: bool = true;
    #[inline(always)]
    unsafe fn rd(&self, p: *const Val) -> Val {
        *p
    }
    #[inline(always)]
    unsafe fn wr(&mut self, p: *mut Val, v: Val) {
        self.log.push((p as usize, (*p).0));
        *p = v
    }
    #[inline(always)]
    unsafe fn note(&mut self, p: *mut Val, n: usize) {
        for k in 0..n {
            self.log.push((p.add(k) as usize, (*p.add(k)).0));
        }
    }
}

/// Plan: the objects themselves, but everything written is put back
/// right after (`undo`); the limbs are only checked, as on an overlay.
/// (Faster than `Dry`: reads go straight to memory. Each monster planned
/// touches only itself, as in the run.)
struct Trial<'a> {
    log: &'a mut Vec<(usize, u64)>,
}
impl Mem for Trial<'_> {
    const REAL: bool = false;
    #[inline(always)]
    unsafe fn rd(&self, p: *const Val) -> Val {
        *p
    }
    #[inline(always)]
    unsafe fn wr(&mut self, p: *mut Val, v: Val) {
        self.log.push((p as usize, (*p).0));
        *p = v
    }
}

/// Put back what a log holds (newest first).
unsafe fn undo(log: &[(usize, u64)]) {
    for &(a, v) in log.iter().rev() {
        *(a as *mut Val) = Val(v);
    }
}

/// A private overlay: what would be written, by address (a small
/// open-addressed table; `keys` lists the used places, in order).
struct Dry {
    tab: Box<[(usize, Val); DRY_SLOTS]>,
    used: Vec<u16>,
    /// too many writes for the table: give up (X)
    full: bool,
}
const DRY_SLOTS: usize = 256;
impl Dry {
    fn new() -> Dry {
        Dry { tab: Box::new([(0, Val::UNDEF); DRY_SLOTS]), used: Vec::with_capacity(96), full: false }
    }
    #[inline(always)]
    fn home(p: usize) -> usize {
        ((p >> 3) ^ (p >> 11)) & (DRY_SLOTS - 1)
    }
}
impl Mem for Dry {
    const REAL: bool = false;
    #[inline]
    unsafe fn rd(&self, p: *const Val) -> Val {
        let mut k = Dry::home(p as usize);
        loop {
            let e = self.tab[k];
            if e.0 == p as usize {
                return e.1;
            }
            if e.0 == 0 {
                return *p;
            }
            k = (k + 1) & (DRY_SLOTS - 1);
        }
    }
    #[inline]
    unsafe fn wr(&mut self, p: *mut Val, v: Val) {
        let mut k = Dry::home(p as usize);
        loop {
            let e = &mut self.tab[k];
            if e.0 == p as usize {
                e.1 = v;
                return;
            }
            if e.0 == 0 {
                if self.used.len() >= DRY_SLOTS / 2 {
                    // (reads stay right: the table is never full)
                    self.full = true;
                    return;
                }
                *e = (p as usize, v);
                self.used.push(k as u16);
                return;
            }
            k = (k + 1) & (DRY_SLOTS - 1);
        }
    }
}

// ------------------------------------------------------------------ random numbers

pub(super) trait Rnd {
    /// a stand-in (plan): draws are counted, their values mean nothing
    const PROBE: bool;
    fn next(&mut self) -> f64;
    /// a swarmling's `timer > 1 + random() * 2`
    fn swarm(&mut self, t: f64) -> bool;
}

/// Plan: counts.
struct Probe {
    n: u32,
    /// (draw number, timer) of a swarmling's test
    swarm: Option<(u32, f64)>,
}
impl Rnd for Probe {
    const PROBE: bool = true;
    #[inline]
    fn next(&mut self) -> f64 {
        self.n += 1;
        0.5
    }
    #[inline]
    fn swarm(&mut self, t: f64) -> bool {
        self.swarm = Some((self.n, t));
        self.n += 1;
        false
    }
}

/// Run: the monster's numbers.
struct Slice {
    p: *const f64,
    left: usize,
    over: bool,
}
impl Rnd for Slice {
    const PROBE: bool = false;
    #[inline(always)]
    fn next(&mut self) -> f64 {
        if self.left == 0 {
            self.over = true;
            return 0.5;
        }
        self.left -= 1;
        unsafe {
            let v = *self.p;
            self.p = self.p.add(1);
            v
        }
    }
    #[inline(always)]
    fn swarm(&mut self, t: f64) -> bool {
        t > 1.0 + self.next() * 2.0
    }
}

/// Step 2: the generator itself; what it gives is kept in the stream.
struct Live<'a> {
    buf: &'a mut Vec<f64>,
    /// it would have to move the stream (pieces may be reading it): given up
    over: bool,
}
impl Rnd for Live<'_> {
    const PROBE: bool = false;
    #[inline]
    fn next(&mut self) -> f64 {
        if self.buf.len() == self.buf.capacity() {
            self.over = true;
            return 0.5;
        }
        let v = crate::builtins::math::random();
        self.buf.push(v);
        v
    }
    #[inline]
    fn swarm(&mut self, t: f64) -> bool {
        t > 1.0 + self.next() * 2.0
    }
}

// ------------------------------------------------------------------ what a batch reads

layout! {
    MonsterP {
        near_target_x: "nearTargetX", abi::K_NUMBER;
        near_target_y: "nearTargetY", abi::K_NUMBER;
        body_frame: "bodyBlittingFrame", abi::K_INT;
        head_frame: "headBlittingFrame", abi::K_INT;
        speed_multiplied: "speedMultiplied", abi::K_NUMBER;
        orblet_mult: "orbletCarryingSpeedMult", abi::K_NUMBER;
        snow_mult: "snowSpeedMult", abi::K_NUMBER;
        head_pos_x: "headPosX", abi::K_NUMBER;
        head_pos_y: "headPosY", abi::K_NUMBER;
        head_base_x: "headBaseX", abi::K_NUMBER;
        elbow_base_xs: "elbowBasePosXs", abi::K_OBJECT;
        elbow_base_ys: "elbowBasePosYs", abi::K_OBJECT;
    }
    statics {}
}

layout! {
    Node {
        field_id: "fieldId", abi::K_INT;
        pnm: "pathNextNodesMatrix", abi::K_OBJECT;
    }
    statics {}
}

/// What every monster of a batch reads from the rest of the game (read on
/// the game thread when the batch starts; P monsters change none of it).
struct Ctx {
    m: &'static Monster,
    q: &'static MonsterP,
    /// IngameCalculator.core.orb.pathNextNodesMatrix is set (else the
    /// calculator computes the paths: the game)
    orb_ok: bool,
    /// IngameCalculator.core.pathDistanceFromOrbMatrix
    pdm: Option<&'static Vec<Val>>,
    /// Monster.reaverLegIds, Monster.giantLegIds
    leg_ids: [Option<&'static Vec<Val>>; 2],
    n: i32,
}
unsafe impl Sync for Ctx {}

/// The layouts of the target nodes' classes (looked up on the game thread).
static mut NODES: [Option<*const Node>; 4] = [None; 4];
/// a node class a pool thread did not know (looked up next time)
static UNKNOWN_NODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[inline(always)]
unsafe fn node_of(o: &Obj) -> Result<&'static Node, Stop> {
    for n in (*std::ptr::addr_of!(NODES)).iter() {
        match n {
            Some(n) if (**n).class == o.class => return Ok(&**n),
            Some(_) => {}
            None => break,
        }
    }
    UNKNOWN_NODE.store(o.class as usize, std::sync::atomic::Ordering::Relaxed);
    Err(xl(line!()))
}

/// The Monster layout, without looking it up (not on a pool thread).
#[inline(always)]
pub(super) fn mon_of(o: &Obj) -> Option<&'static Monster> {
    unsafe {
        if MONSTER > 1 {
            let m = &*(MONSTER as *const Monster);
            return (m.class == o.class).then_some(m);
        }
    }
    None
}

#[inline(always)]
fn en_of(o: &Obj) -> Option<&'static ENumber> {
    unsafe {
        if ENUMBER > 1 {
            let m = &*(ENUMBER as *const ENumber);
            return (m.class == o.class).then_some(m);
        }
    }
    None
}

/// The elements of an Array (no length check).
#[inline(always)]
unsafe fn arr<'a>(v: Val) -> Option<&'a mut Vec<Val>> {
    array(v, 0)
}

// ------------------------------------------------------------------ doEnterFrame

/// en.g()
#[inline]
unsafe fn en_rd<M: Mem>(mem: &M, v: Val) -> Result<f64, Stop> {
    let o = v.as_obj().ok_or_else(|| xl(line!()))?;
    let e = en_of(o).ok_or_else(|| xl(line!()))?;
    let s = o.slots.as_ptr();
    let d = |i: usize| f64::from_bits(mem.rd(s.add(i)).0);
    Ok(match mem.rd(s.add(e.b)).as_i32() {
        0 => d(e.a) + d(e.c) - d(e.d),
        1 => d(e.a) + d(e.e) - d(e.f),
        _ => d(e.a) + d(e.h) - d(e.i),
    })
}

/// en.s(x) (enumber_store)
#[inline]
unsafe fn en_wr<M: Mem, R: Rnd>(mem: &mut M, rng: &mut R, v: Val, x: f64) -> Result<(), Stop> {
    if R::PROBE {
        // (the plan only counts: the run checks the rest)
        rng.next();
        rng.next();
        return Ok(());
    }
    let o = v.as_obj().ok_or_else(|| xl(line!()))?;
    let e = en_of(o).ok_or_else(|| xl(line!()))?;
    if x.is_nan() {
        return Err(xl(line!()));
    }
    let s = o.slots.as_mut_ptr();
    let mut b = mem.rd(s.add(e.b)).as_i32().wrapping_add(1);
    mem.wr(s.add(e.b), Val::int(b));
    if b > 2 {
        b = 0;
        mem.wr(s.add(e.b), Val::int(0));
    }
    let (p, q) = match b {
        0 => (e.c, e.d),
        1 => (e.e, e.f),
        _ => (e.h, e.i),
    };
    let u = libm::floor(rng.next() * 100000.0) - 50000.0;
    mem.wr(s.add(p), raw(u));
    let w = libm::floor(rng.next() * 100000.0) - 50000.0;
    mem.wr(s.add(q), raw(w));
    mem.wr(s.add(e.a), raw(x - u + w));
    Ok(())
}

/// Number(a[k]) as the translated code reads an untyped element (missing
/// or undefined: NaN, null: 0)
#[inline(always)]
unsafe fn el_num<M: Mem>(mem: &M, a: &mut Vec<Val>, k: usize) -> Result<f64, Stop> {
    let v = if k < a.len() { mem.rd(a.as_ptr().add(k)) } else { Val::UNDEF };
    if let Some(d) = num(v) {
        return Ok(d);
    }
    if v.is_undef() {
        return Ok(f64::NAN);
    }
    if v.is_null() {
        return Ok(0.0);
    }
    Err(xl(line!()))
}

/// a[k] = v (in place)
#[inline(always)]
unsafe fn el_set<M: Mem>(mem: &mut M, a: &mut Vec<Val>, k: usize, v: Val) -> Result<(), Stop> {
    if k >= a.len() {
        return Err(xl(line!()));
    }
    mem.wr(a.as_mut_ptr().add(k), v);
    Ok(())
}

/// Monster.doEnterFrame(n) of a monster that touches only itself:
/// whether it is to be removed. See fast::do_enter_frame (the same steps).
unsafe fn exec<M: Mem, R: Rnd>(mem: &mut M, rng: &mut R, p: *mut Obj, c: &Ctx) -> Result<bool, Stop> {
    let (m, n) = (c.m, c.n);
    let sl = (*p).slots.as_mut_ptr();
    macro_rules! s {
        ($f:ident) => {
            mem.rd(sl.add(m.$f))
        };
    }
    macro_rules! w {
        ($f:ident, $v:expr) => {{
            let v = $v;
            mem.wr(sl.add(m.$f), v)
        }};
    }
    macro_rules! d {
        ($f:ident) => {
            f64::from_bits(s!($f).0)
        };
    }
    macro_rules! i {
        ($f:ident) => {
            s!($f).as_i32()
        };
    }
    macro_rules! b {
        ($f:ident) => {
            s!($f).0 == abi::TRUE
        };
    }
    let nf = n as f64;
    let two_pi = 2.0 * PI;

    if b!(is_killed) {
        return Err(xl(line!()));
    }
    'end: {
        if !(n > 0) {
            break 'end;
        }
        if b!(is_killing_shot) {
            w!(killing_shot_timer, Val::int(i!(killing_shot_timer).wrapping_sub(n)));
            if i!(killing_shot_timer) < 1 {
                w!(is_killing_shot, Val::FALSE);
            }
        } else if b!(is_healing_stopped) {
            w!(healing_stop_time_left, Val::int(i!(healing_stop_time_left).wrapping_sub(n)));
            if i!(healing_stop_time_left) < 1 {
                w!(is_healing_stopped, Val::FALSE);
            }
        } else if en_rd(mem, s!(hp_regen))? > 0.0 {
            let hp = s!(hp);
            if R::PROBE {
                en_wr(mem, rng, hp, 0.0)?;
            } else {
                let max = en_rd(mem, s!(hp_max))?;
                let now = en_rd(mem, s!(hp))?;
                let regen = en_rd(mem, s!(hp_regen))?;
                en_wr(mem, rng, hp, clif_fmin(max, now + nf * regen / (30.0 * 60.0)))?;
            }
        }
        if !(b!(is_poisoned) || b!(is_cursed) || b!(is_frozen) || b!(is_slowed)) {
            w!(health_bar_time_left, raw(d!(health_bar_time_left) - 1.0));
        }
        if b!(is_poisoned) || b!(is_poisoned_by_shrine) {
            return Err(xl(line!()));
        }
        if b!(is_cursed) {
            w!(curse_time_left, raw(d!(curse_time_left) - nf));
            if d!(curse_time_left) < 1.0 {
                return Err(xl(line!()));
            }
        }
        if b!(is_frozen) {
            w!(freeze_time_left, raw(d!(freeze_time_left) - nf));
            if d!(freeze_time_left) < 1.0 {
                return Err(xl(line!()));
            }
            break 'end;
        }
        if b!(is_stunned) {
            w!(stun_time_left, raw(d!(stun_time_left) - nf));
            if d!(stun_time_left) < 1.0 {
                w!(is_stunned, Val::FALSE);
            }
            break 'end;
        }
        if b!(is_slowed) {
            w!(slow_time_left, raw(d!(slow_time_left) - nf));
            if d!(slow_time_left) < 1.0 {
                return Err(xl(line!()));
            }
        }
        if b!(is_slowed_by_shrine) {
            w!(slow_by_shrine_time_left, Val::int(i!(slow_by_shrine_time_left).wrapping_sub(n)));
            if i!(slow_by_shrine_time_left) < 1 {
                return Err(xl(line!()));
            }
        }
        if b!(is_swarmling) {
            let t = d!(swarm_timer);
            w!(swarm_timer, raw(t + 1.0));
            if rng.swarm(t) {
                w!(swarm_diff_x, raw(rng.next() * 1.0 - 0.5));
                w!(swarm_diff_y, raw(rng.next() * 1.0 - 0.5));
                w!(swarm_legs_frame, raw(libm::floor(rng.next() * 31.99)));
            }
        } else if !R::PROBE {
            let step = if b!(is_giant) { 0.035 } else { 0.18 };
            w!(elbow_motion_angle, raw(d!(elbow_motion_angle) + step * nf));
            if d!(elbow_motion_angle) > two_pi {
                w!(elbow_motion_angle, raw(d!(elbow_motion_angle) - two_pi));
            }
            let arms = if b!(is_giant) { 4 } else { 2 };
            let steps = arr(s!(lower_arm_motion_steps)).ok_or_else(|| xl(line!()))?;
            let speeds = arr(s!(lower_arm_motion_speeds)).ok_or_else(|| xl(line!()))?;
            for k in 0..arms {
                let now = el_num(mem, steps, k)?;
                let speed = el_num(mem, speeds, k)?;
                el_set(mem, steps, k, raw(now + speed * nf))?;
                if el_num(mem, steps, k)? > two_pi {
                    let now = el_num(mem, steps, k)?;
                    el_set(mem, steps, k, raw(now - two_pi))?;
                }
            }
        }
        // (plan) a patrol already drawn this frame whose candidate cells are
        // out of reach: the run's later steps stay out of its new next cell,
        // so they patrol no more (the plan's patrol does not store the cell)
        let mut patrolled = false;
        let mut j = 0;
        while j < n {
            if !b!(is_swarmling) {
                w!(time_since_last_leg_pull, raw(d!(time_since_last_leg_pull) + d!(speed_current)));
                if d!(time_since_last_leg_pull) > 2.0 {
                    select_leg(mem, rng, p, c)?;
                }
            }
            let speed = d!(speed_current);
            w!(x, raw(d!(x) + d!(speed_cos)));
            w!(y, raw(d!(y) + d!(speed_sin)));
            w!(distance_from_orb, raw(d!(distance_from_orb) - speed));
            w!(current_sector, raw(libm::floor(d!(x) / 17.0) + libm::floor(d!(y) / 17.0) * 54.0));
            if !(R::PROBE && patrolled) && d!(current_sector) == d!(next_sector) {
                let node = s!(target_node).as_obj().ok_or_else(|| xl(line!()))?;
                let field = node.slots[node_of(node)?.field_id];
                if !field.is_int() {
                    return Err(xl(line!()));
                }
                if d!(current_sector) == field.as_i32() as f64 {
                    if R::PROBE {
                        // (what the plan knows of what it draws after: the leg
                        // pulls of the later steps if nothing changed them)
                        let mut pulls = 0u32;
                        if !b!(is_swarmling) {
                            let (mut t, sp) = (d!(time_since_last_leg_pull), d!(speed_current));
                            for _ in j + 1..n {
                                t += sp;
                                if t > 2.0 {
                                    pulls += 1;
                                    t = 0.0;
                                }
                            }
                        }
                        XJ.with(|c| c.set(1 << 31 | pulls.min(255) << 8 | (j as u32).min(255)));
                    }
                    return Err(xl(line!()));
                }
                let next = patrol(mem, rng, p, c)?;
                if R::PROBE && j + 1 < n {
                    // the next steps go where the numbers drawn say; they
                    // draw the same numbers wherever that is, unless the
                    // monster may reach its next cell before the frame ends
                    if let Some(cand) = next {
                        // (speedMultiplied as patrol's adjustSpeedCosSin sets it:
                        // the plan's patrol does not store it)
                        let mult = d!(speed_current) * f64::from_bits(mem.rd(sl.add(c.q.orblet_mult)).0) * f64::from_bits(mem.rd(sl.add(c.q.snow_mult)).0);
                        let reach = (n - 1 - j) as f64 * mult.abs();
                        if !out_of_reach(d!(x), d!(y), reach, cand) {
                            return Err(D);
                        }
                        patrolled = true;
                    }
                }
            }
            let orb = s!(carried_orblet);
            if !(orb.is_null() || orb.is_undef()) {
                return Err(xl(line!()));
            }
            j += 1;
        }
        if R::PROBE {
            // (the plan only counts the draws: none from here on)
            return Ok(false);
        }
        if !b!(is_swarmling) {
            if M::REAL && super::lazy_limbs() {
                // (made by renderMonsters: see fast::lazy_limbs)
                if leg_job(Val::obj(p).0).is_none() || arm_job(Val::obj(p).0).is_none() {
                    return Err(xl(line!()));
                }
            } else {
                limbs(mem, p)?;
            }
        }
        if b!(is_killed) {
            return Err(xl(line!()));
        }
    }
    w!(hp_for_sorting, raw(en_rd(mem, s!(hp))?));
    w!(armor_for_sorting, raw(en_rd(mem, s!(armor_level))?));
    Ok(en_rd(mem, s!(hp))? < 1.0 || d!(x).is_nan() || d!(y).is_nan())
}

/// adjustLegFrames + adjustArmFrames, at once (the monster as it stands).
/// (`mem` logs what they write; they write the objects themselves)
#[inline]
unsafe fn limbs<M: Mem>(mem: &mut M, p: *mut Obj) -> Result<(), Stop> {
    let l = leg_job(Val::obj(p).0).ok_or_else(|| xl(line!()))?;
    mem.note(l.frames, l.n);
    mem.note(l.sheets, l.n);
    leg_run(&l);
    let a = arm_job(Val::obj(p).0).ok_or_else(|| xl(line!()))?;
    let k = if a.giant { 4 } else { 2 };
    for q in [a.ex, a.ey, a.arm, a.lower] {
        mem.note(q, k);
    }
    arm_run(&a);
    Ok(())
}

/// Whether a monster at (x, y), moving `reach` at most in any direction
/// (with room for rounding), stays on the field and out of every cell of
/// `cand` (the cells its next cell is drawn from).
#[inline]
fn out_of_reach(x: f64, y: f64, reach: f64, cand: &[Val]) -> bool {
    let r = reach * (1.0 + 1e-9) + 1e-6;
    if !(r.is_finite() && x - r >= 0.0 && x + r < 918.0 && y - r >= 0.0 && y + r < 544.0) {
        return false;
    }
    cand.iter().all(|v| {
        let Some(s) = num(*v) else { return false };
        if !(s >= 0.0) || libm::floor(s) != s {
            return false;
        }
        let x0 = (s % 54.0) * 17.0;
        let y0 = libm::floor(s / 54.0) * 17.0;
        let dx = (x0 - x).max(x - (x0 + 17.0));
        let dy = (y0 - y).max(y - (y0 + 17.0));
        dx.max(dy) > r
    })
}

/// selectLegToMove + moveLeg (select_leg_to_move_fast, move_leg_fast)
unsafe fn select_leg<M: Mem, R: Rnd>(mem: &mut M, rng: &mut R, p: *mut Obj, c: &Ctx) -> Result<(), Stop> {
    let m = c.m;
    let sl = (*p).slots.as_mut_ptr();
    let rd = |mem: &M, i: usize| mem.rd(sl.add(i));
    let giant = boolean(rd(mem, m.is_giant)).ok_or_else(|| xl(line!()))?;
    let next = rd(mem, m.next_leg_to_adjust);
    if !next.is_int() || next.as_i32() < 0 {
        return Err(xl(line!()));
    }
    let ids = c.leg_ids[giant as usize].ok_or_else(|| xl(line!()))?;
    let leg = *ids.get(next.as_i32() as usize).ok_or_else(|| xl(line!()))?;
    if !leg.is_int() || leg.as_i32() < 0 {
        return Err(xl(line!()));
    }
    if R::PROBE {
        // (what is drawn is only stored)
        for _ in 0..if giant { 3 } else { 2 } {
            rng.next();
        }
    } else {
        move_leg(mem, rng, p, c, leg, giant)?;
    }
    mem.wr(sl.add(m.time_since_last_leg_pull), raw(0.0));
    let nn = rd(mem, m.next_leg_to_adjust).as_i32().wrapping_add(1);
    mem.wr(sl.add(m.next_leg_to_adjust), Val::int(nn));
    if nn > if giant { 5 } else { 3 } {
        mem.wr(sl.add(m.next_leg_to_adjust), Val::int(0));
    }
    Ok(())
}

/// moveLeg(leg) (move_leg_fast)
#[inline(always)]
unsafe fn move_leg<M: Mem, R: Rnd>(mem: &mut M, rng: &mut R, p: *mut Obj, c: &Ctx, leg: Val, giant: bool) -> Result<(), Stop> {
    let m = c.m;
    let sl = (*p).slots.as_mut_ptr();
    let rd = |mem: &M, i: usize| mem.rd(sl.add(i));
    let k = leg.as_i32() as usize;
    let x = dbl(rd(mem, m.x)).ok_or_else(|| xl(line!()))?;
    let y = dbl(rd(mem, m.y)).ok_or_else(|| xl(line!()))?;
    let cs = dbl(rd(mem, m.speed_cos)).ok_or_else(|| xl(line!()))?;
    let sn = dbl(rd(mem, m.speed_sin)).ok_or_else(|| xl(line!()))?;
    let xs = array(rd(mem, m.leg_xs), k + 1).ok_or_else(|| xl(line!()))?;
    let ys = array(rd(mem, m.leg_ys), k + 1).ok_or_else(|| xl(line!()))?;
    let oxs = array(rd(mem, m.leg_optimal_xs), k + 1).ok_or_else(|| xl(line!()))?;
    let oys = array(rd(mem, m.leg_optimal_ys), k + 1).ok_or_else(|| xl(line!()))?;
    let ox = el_num(mem, oxs, k)?;
    let oy = el_num(mem, oys, k)?;
    if giant {
        let feet = array(rd(mem, m.foot_blit_frames), k + 1).ok_or_else(|| xl(line!()))?;
        if !distinct(&[xs, ys, oxs, oys, feet]) {
            return Err(xl(line!()));
        }
        el_set(mem, xs, k, raw(x + ox + 3.0 * cs + rng.next() * 12.0 - 6.0))?;
        el_set(mem, ys, k, raw(y + oy + 3.0 * sn + rng.next() * 12.0 - 6.0))?;
        el_set(mem, feet, k, raw(libm::floor(rng.next() * 31.99)))?;
    } else {
        if !distinct(&[xs, ys, oxs, oys]) {
            return Err(xl(line!()));
        }
        let cur = dbl(rd(mem, m.speed_current)).ok_or_else(|| xl(line!()))?;
        let (cc, r, h) = if k == 1 || k == 2 { (1.8, 8.0, 4.0) } else { (2.7, 6.0, 3.0) };
        el_set(mem, xs, k, raw(x + ox + cc * cs / cur + rng.next() * r - h))?;
        el_set(mem, ys, k, raw(y + oy + cc * sn / cur + rng.next() * r - h))?;
    }
    Ok(())
}

/// Monster.getNextPatrolSector() (isKilled is false here), with
/// IngameCalculator.getNextSector, adjustBodyRotationToNextSector,
/// adjustSpeedCosSin, setLegsBaseDirection and adjustHeadArmPositions.
/// The arrays the method makes (the activation, getNextSector's result,
/// new legOptimalXs/Ys) are not made: legOptimalXs/Ys get the new values
/// in place (only setLegsBaseDirection and moveLeg use them).
/// Ok(Some(cells)): the cells the next one was drawn from (None: nothing
/// drawn or changed).
unsafe fn patrol<M: Mem, R: Rnd>(mem: &mut M, rng: &mut R, p: *mut Obj, c: &Ctx) -> Result<Option<&'static [Val]>, Stop> {
    let (m, q) = (c.m, c.q);
    let sl = (*p).slots.as_mut_ptr();
    macro_rules! s {
        ($f:expr) => {
            mem.rd(sl.add($f))
        };
    }
    macro_rules! w {
        ($f:expr, $v:expr) => {{
            let v = $v;
            mem.wr(sl.add($f), v)
        }};
    }
    macro_rules! d {
        ($f:expr) => {
            f64::from_bits(s!($f).0)
        };
    }
    let (x, y) = (d!(m.x), d!(m.y));
    if x < 0.0 || y < 0.0 || x > 918.0 || y > 544.0 {
        // (nothing drawn or changed: the next steps do as the plan says)
        return Ok(None);
    }
    // getNextSector(targetNode, currentSector)
    if !c.orb_ok {
        return Err(xl(line!()));
    }
    let node = s!(m.target_node).as_obj().ok_or_else(|| xl(line!()))?;
    let pnm = arr(node.slots[node_of(node)?.pnm]).ok_or_else(|| xl(line!()))?;
    let cs = d!(m.current_sector);
    let at = cs as usize;
    if !(cs >= 0.0) || at as f64 != cs || at >= pnm.len() {
        return Err(xl(line!()));
    }
    let l3 = arr(pnm[at]).ok_or_else(|| xl(line!()))?;
    if l3.is_empty() || l3.iter().any(|v| num(*v).is_none()) {
        return Err(xl(line!()));
    }
    let cells: &'static [Val] = &*(l3.as_slice() as *const [Val]);
    // everything the steps below check, checked here first (nothing they
    // write is read by these checks): past this point the method gets
    // through, so a plan that gets here knows it can run
    patrol_checks(mem, p, c, at)?;
    if R::PROBE {
        // the cell, the target point, and the head frame (not a
        // swarmling's); the rest is only stored (the steps after this
        // one are D unless no next cell can be reached: see exec)
        for _ in 0..if s!(m.is_swarmling).0 == abi::TRUE { 3 } else { 4 } {
            rng.next();
        }
        return Ok(Some(cells));
    }
    let dist = num(*c.pdm.ok_or_else(|| xl(line!()))?.get(at).ok_or_else(|| xl(line!()))?).ok_or_else(|| xl(line!()))?;
    let k = libm::floor(rng.next() * (l3.len() as f64 - 0.01));
    let next = num(*l3.get(k as usize).ok_or_else(|| xl(line!()))?).ok_or_else(|| xl(line!()))?;
    w!(m.next_sector, raw(next));
    w!(m.distance_from_orb, raw(dist * 10000.0 + 100.0));
    let ns = d!(m.next_sector);
    w!(q.near_target_x, raw(f64::from_bits(modulo(ns, 54.0).0) * 17.0 + 8.5 + rng.next() * 10.0 - 5.0));
    let ns = d!(m.next_sector);
    w!(q.near_target_y, raw(libm::floor(ns / 54.0) * 17.0 + 8.5 + rng.next() * 10.0 - 5.0));
    // adjustBodyRotationToNextSector
    w!(m.motion_angle, raw(atan2(d!(q.near_target_y) - d!(m.y), d!(q.near_target_x) - d!(m.x))));
    w!(q.body_frame, Val::int(f64_to_i32(17.0 + libm::floor(convertCoord_angle(d!(m.motion_angle))))));
    if s!(q.body_frame).as_i32() > 31 {
        w!(q.body_frame, Val::int(f64_to_i32(s!(q.body_frame).as_i32() as f64 - 32.0)));
    }
    // adjustSpeedCosSin
    w!(q.speed_multiplied, raw(d!(m.speed_current) * d!(q.orblet_mult) * d!(q.snow_mult)));
    w!(m.speed_cos, raw(d!(q.speed_multiplied) * cos(d!(m.motion_angle))));
    w!(m.speed_sin, raw(d!(q.speed_multiplied) * sin(d!(m.motion_angle))));
    if s!(m.is_swarmling).0 == abi::TRUE {
        return Ok(Some(cells));
    }
    // setLegsBaseDirection
    let giant = s!(m.is_giant).0 == abi::TRUE;
    let ln = if giant { 6 } else { 4 };
    let oxs = arr(s!(m.leg_optimal_xs)).ok_or_else(|| xl(line!()))?;
    let oys = arr(s!(m.leg_optimal_ys)).ok_or_else(|| xl(line!()))?;
    if oxs.len() != ln || oys.len() != ln || std::ptr::eq(oxs, oys) {
        return Err(xl(line!()));
    }
    let ma = d!(m.motion_angle);
    let mut xs = [0.0f64; 6];
    let mut ys = [0.0f64; 6];
    if giant {
        const R: [f64; 6] = [26.0, 23.0, 19.0, 19.0, 23.0, 26.0];
        for i in 0..6 {
            let a = if i == 0 { PI / 6.0 } else { (2 * i + 1) as f64 * PI / 6.0 };
            xs[i] = R[i] * cos(ma + a);
            ys[i] = R[i] * sin(ma + a);
        }
    } else {
        const R: [f64; 4] = [24.0, 18.0, 18.0, 24.0];
        for i in 0..4 {
            let a = if i == 0 { PI / 4.0 } else { (2 * i + 1) as f64 * PI / 4.0 };
            xs[i] = R[i] * 0.9 * cos(ma + a);
            ys[i] = R[i] * 0.9 * sin(ma + a);
        }
    }
    for i in 0..ln {
        el_set(mem, oxs, i, raw(xs[i]))?;
        el_set(mem, oys, i, raw(ys[i]))?;
    }
    // adjustHeadArmPositions
    let l1 = s!(q.body_frame).as_i32() as f64 * 360.0 / 32.0 * PI / 180.0;
    let (co, si) = (cos(l1), sin(l1));
    w!(q.head_pos_x, raw(d!(q.head_base_x) * co + 0.0 * -1.0 * si));
    w!(q.head_pos_y, raw(d!(q.head_base_x) * si + 0.0 * co));
    let bx = arr(s!(q.elbow_base_xs)).ok_or_else(|| xl(line!()))?;
    let by = arr(s!(q.elbow_base_ys)).ok_or_else(|| xl(line!()))?;
    let rx = arr(s!(m.elbow_rot_xs)).ok_or_else(|| xl(line!()))?;
    let ry = arr(s!(m.elbow_rot_ys)).ok_or_else(|| xl(line!()))?;
    if !distinct(&[bx, by, rx, ry]) {
        return Err(xl(line!()));
    }
    for k in 0..if giant { 4 } else { 2 } {
        let (ex, ey) = (el_num(mem, bx, k)?, el_num(mem, by, k)?);
        el_set(mem, rx, k, raw(ex * co + ey * -1.0 * si))?;
        el_set(mem, ry, k, raw(ex * si + ey * co))?;
    }
    let hf = modulo(32.0 + s!(q.body_frame).as_i32() as f64 + libm::floor(rng.next() * 8.99) - 4.0, 32.0);
    w!(q.head_frame, Val::int(f64_to_i32(f64::from_bits(hf.0))));
    Ok(Some(cells))
}

/// The checks patrol() makes after its first number is drawn.
#[inline(always)]
unsafe fn patrol_checks<M: Mem>(mem: &M, p: *mut Obj, c: &Ctx, at: usize) -> Result<(), Stop> {
    let (m, q) = (c.m, c.q);
    let sl = (*p).slots.as_mut_ptr();
    let s = |f: usize| mem.rd(sl.add(f));
    num(*c.pdm.ok_or_else(|| xl(line!()))?.get(at).ok_or_else(|| xl(line!()))?).ok_or_else(|| xl(line!()))?;
    if s(m.is_swarmling).0 == abi::TRUE {
        return Ok(());
    }
    let giant = s(m.is_giant).0 == abi::TRUE;
    let ln = if giant { 6 } else { 4 };
    let oxs = arr(s(m.leg_optimal_xs)).ok_or_else(|| xl(line!()))?;
    let oys = arr(s(m.leg_optimal_ys)).ok_or_else(|| xl(line!()))?;
    if oxs.len() != ln || oys.len() != ln || std::ptr::eq(oxs, oys) {
        return Err(xl(line!()));
    }
    let bx = arr(s(q.elbow_base_xs)).ok_or_else(|| xl(line!()))?;
    let by = arr(s(q.elbow_base_ys)).ok_or_else(|| xl(line!()))?;
    let rx = arr(s(m.elbow_rot_xs)).ok_or_else(|| xl(line!()))?;
    let ry = arr(s(m.elbow_rot_ys)).ok_or_else(|| xl(line!()))?;
    if !distinct(&[bx, by, rx, ry]) {
        return Err(xl(line!()));
    }
    let arms = if giant { 4 } else { 2 };
    for k in 0..arms {
        el_num(mem, bx, k)?;
        el_num(mem, by, k)?;
    }
    if rx.len() < arms || ry.len() < arms {
        return Err(xl(line!()));
    }
    Ok(())
}

// ------------------------------------------------------------------ the placement loop

/// After a building is placed, IngameInputHandler2.clickOnScene calls
/// IngameCore.resetAllPNNMatrices itself and then, at once (the same lines
/// in all four places), `for (i = 0; i < n; i++)
/// Monster(core.monstersOnScene[i]).getNextPatrolSector()` with n the
/// list's length: nothing between the calls reads or changes a monster or
/// draws a random number. So when the call after that reset is on the
/// list's first monster, the next calls are on the next monsters, in
/// order, and a run of them can be done at once, on the pool threads: each
/// changes only itself, and draws its numbers from where the serial run
/// would have (how many each draws is known first). The calls that follow
/// only return. A monster that cannot be done this way (killed, its path
/// not computed yet, anything unexpected) ends the run: it runs on its own
/// when its call comes, as before, and the next run starts after it.
/// The game's only other callers of the reset (IngameDestroyer's
/// demolishOwnBuilding, destroyWizLock, setManaShardDepleted, which
/// clickOnScene may reach through other calls) go on with other things
/// after it: a reset inside them starts nothing.
/// GCCS_NO_PLACE_PAR=1: one monster at a time. GCCS_PAR_STATS=1: the runs
/// of each loop.
struct Placed {
    /// clickOnScene calls running (it can be called from within itself),
    /// and calls of the other callers of the reset running
    clicks: u32,
    others: u32,
    /// a reset happened in clickOnScene: the next call may start the loop
    armed: bool,
    /// in the loop: the next call is expected on monstersOnScene[expect];
    /// the monsters before `done` are already done
    on: bool,
    expect: usize,
    done: usize,
    /// draws of each monster of the run (NO_RUN: cannot be done), and the
    /// numbers
    cnt: Vec<u8>,
    buf: Vec<f64>,
    /// GCCS_PAR_STATS: runs, monsters done in them, ms (this loop)
    runs: u32,
    ran: u32,
    ticks: u64,
}
static mut PLACED: Placed = Placed { clicks: 0, others: 0, armed: false, on: false, expect: 0, done: 0, cnt: Vec::new(), buf: Vec::new(), runs: 0, ran: 0, ticks: 0 };
const NO_RUN: u8 = u8::MAX;
/// shorter runs are not worth the threads
const PLACED_MIN: usize = 512;
const PLACED_PIECE: usize = 256;

pub(super) unsafe fn click_enter() {
    let p = &mut *&raw mut PLACED;
    p.clicks += 1;
    p.armed = false;
}

pub(super) unsafe fn click_leave() {
    let p = &mut *&raw mut PLACED;
    p.clicks = p.clicks.saturating_sub(1);
    if p.on && p.expect < p.done {
        bug("clickOnScene returned inside a run of getNextPatrolSector");
    }
    if p.runs > 0 && stats_on() {
        eprintln!("[par] placement loop: {} monsters in {} runs, {:.2} ms", p.ran, p.runs, crate::clock::ticks_to_ms(p.ticks));
    }
    (p.runs, p.ran, p.ticks) = (0, 0, 0);
    p.armed = false;
    p.on = false;
}

pub(super) unsafe fn other_reset_enter() {
    let p = &mut *&raw mut PLACED;
    p.others += 1;
    p.armed = false;
}

pub(super) unsafe fn other_reset_leave() {
    let p = &mut *&raw mut PLACED;
    p.others = p.others.saturating_sub(1);
    p.armed = false;
}

/// IngameCore.resetAllPNNMatrices returned (an empty list: no loop call
/// follows, nothing to start).
pub(super) unsafe fn after_reset() {
    let p = &mut *&raw mut PLACED;
    p.armed = p.clicks > 0
        && p.others == 0
        && !crate::log::env_flag!("GCCS_NO_PLACE_PAR")
        && monsters_on_scene().is_some_and(|l| !l.is_empty());
    p.on = false;
}

/// IngameCore.monstersOnScene, as the loop reads it.
unsafe fn monsters_on_scene() -> Option<&'static Vec<Val>> {
    static mut CORE: Field = Field::new("core");
    static mut MOS: Field = Field::new("monstersOnScene");
    let calc = ingame_calculator()?;
    let core = (*&raw mut CORE).get(calc)?;
    (*&raw mut MOS).get(core).and_then(|v| items(v.0))
}

/// The placement loop's call on `this`: Some(true) when it is done (now,
/// or by the run it is in), None to do it as usual.
unsafe fn placed_loop(this: u64) -> Option<bool> {
    let p = &mut *&raw mut PLACED;
    if !p.armed && !p.on {
        return None;
    }
    let list = monsters_on_scene();
    if p.armed {
        p.armed = false;
        if list.and_then(|l| l.first()).is_some_and(|v| v.0 == this) {
            p.on = true;
            p.expect = 0;
            p.done = 0;
        } else {
            return None;
        }
    }
    let Some(list) = list.filter(|l| l.get(p.expect).is_some_and(|v| v.0 == this)) else {
        if p.expect < p.done {
            bug("getNextPatrolSector called out of the placement loop's order");
        }
        p.on = false;
        return None;
    };
    let at = p.expect;
    p.expect += 1;
    if at < p.done {
        return Some(true);
    }
    let t0 = stats_on().then(crate::clock::ticks);
    // GCCS_PLACE_MIN=N: runs from N monsters on (tests)
    static MIN_AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let min = *MIN_AT.get_or_init(|| std::env::var("GCCS_PLACE_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(PLACED_MIN).max(1));
    let end = if list.len() - at >= min && !IN_BATCH { placed_run(list, at) } else { at };
    if let Some(t0) = t0 {
        p.ticks += crate::clock::ticks().wrapping_sub(t0);
    }
    if end > at {
        p.runs += 1;
        p.ran += (end - at) as u32;
        p.done = end;
        return Some(true);
    }
    // (this one on its own: the next call starts a run)
    p.done = at + 1;
    None
}

/// Plan: whether monster `o` can be done in a run, and how many numbers
/// it draws (NO_RUN: it cannot).
unsafe fn placed_draws(o: Val, c: &Ctx) -> u8 {
    let Some(ob) = o.as_obj() else { return NO_RUN };
    if mon_of(ob).is_none() || ob.slots[c.m.is_killed].0 != abi::FALSE {
        return NO_RUN;
    }
    let mut log = Vec::new();
    let mut rng = Probe { n: 0, swarm: None };
    let r = patrol(&mut Trial { log: &mut log }, &mut rng, ob as *const Obj as *mut Obj, c);
    // (the plan writes nothing)
    debug_assert!(log.is_empty());
    match r {
        Ok(_) if rng.swarm.is_none() && rng.n < NO_RUN as u32 => rng.n as u8,
        _ => NO_RUN,
    }
}

/// Monsters `list[at..]`, up to the first that cannot be done, done at
/// once: where the run ends (`at`: none done).
unsafe fn placed_run(list: &'static Vec<Val>, at: usize) -> usize {
    use crate::builtins::math::fill_random;
    let p = &mut *&raw mut PLACED;
    let Some(first) = list[at].as_obj() else { return at };
    let Some(m) = mon_of(first) else { return at };
    // (without the orb's paths a monster on the field cannot be done:
    // patrol() says so; the first that calls getNextSector makes them)
    let Some(c) = patrol_ctx(first, m) else { return at };
    let n = list.len() - at;
    let ms = &list[at..];
    // 1. plan (parallel, nothing written): how many numbers each draws,
    // up to the first that cannot be done (pieces past it are skipped)
    p.cnt.clear();
    p.cnt.resize(n, NO_RUN);
    let stop = AtomicUsize::new(n);
    let cnt = crate::render::pool::SharedMut(p.cnt.as_mut_ptr());
    let plan = |r: std::ops::Range<usize>| {
        if r.start > stop.load(Relaxed) {
            return;
        }
        for i in r {
            let k = placed_draws(ms[i], &c);
            *cnt.ptr().add(i) = k;
            if k == NO_RUN {
                stop.fetch_min(i, Relaxed);
                break;
            }
        }
    };
    crate::render::pool::par_for_no_pixels(n, PLACED_PIECE, &plan);
    let end = stop.load(Relaxed);
    // a node class the pool threads did not know: learnt now (the next
    // run knows it)
    let seen = UNKNOWN_NODE.swap(0, Relaxed);
    if seen != 0 {
        learn_node(seen as *mut ClassRt);
    }
    if end == 0 {
        return at;
    }
    // 2. the numbers, in the list's order
    let mut off = Vec::with_capacity(end + 1);
    let mut total = 0usize;
    for &k in &p.cnt[..end] {
        off.push(total as u32);
        total += k as usize;
    }
    off.push(total as u32);
    // (the generator ends where the serial run leaves it)
    p.buf.clear();
    fill_random(&mut p.buf, total);
    // 3. run (parallel): every one gets through (patrol_checks)
    let buf = &p.buf;
    let run_one = |i: usize| -> bool {
        let o = ms[i].as_obj().unwrap_unchecked() as *const Obj as *mut Obj;
        let (a, b) = (off[i] as usize, off[i + 1] as usize);
        let mut rng = Slice { p: buf.as_ptr().add(a), left: b - a, over: false };
        let r = patrol(&mut Plain, &mut rng, o, &c);
        r.is_ok() && rng.left == 0 && !rng.over
    };
    let ok = AtomicBool::new(true);
    let run = |r: std::ops::Range<usize>| {
        for i in r {
            if !run_one(i) {
                ok.store(false, Relaxed);
            }
        }
    };
    crate::render::pool::par_for_no_pixels(end, PLACED_PIECE, &run);
    if !ok.load(Relaxed) {
        bug("a monster of a placement run failed after its plan");
    }
    at + end
}

/// The objects themselves, as they are.
struct Plain;
impl Mem for Plain {
    const REAL: bool = true;
    #[inline(always)]
    unsafe fn rd(&self, p: *const Val) -> Val {
        *p
    }
    #[inline(always)]
    unsafe fn wr(&mut self, p: *mut Val, v: Val) {
        *p = v
    }
}

// ------------------------------------------------------------------ batches

const K_P: u8 = 0;
const K_D: u8 = 1;
const K_X: u8 = 2;
/// (step 2) run already
const K_DONE: u8 = 3;

#[derive(Clone, Copy, Default)]
struct Plan {
    kind: u8,
    /// draws (without a swarmling's change; X reaching its target node:
    /// the draws before that)
    cnt: u8,
    /// draw number of the swarmling's test, +1 (0: none)
    spos: u8,
    /// (step 2) the draws it runs with
    rc: u8,
    /// (X) it reaches its target node: in step `xj`, `xk` leg pulls after
    reach: bool,
    xj: u8,
    xk: u8,
    /// (X) the line that said so
    xline: u16,
    /// first draw, in the batch's stream
    off: u32,
    /// the swarmling's timer
    t: f64,
}

/// Monsters `a..b` of a batch, run together on one thread (`end`: where
/// the batch's monsters end, for the hints).
#[derive(Clone, Copy)]
struct Piece {
    a: u32,
    b: u32,
    end: u32,
}

struct State {
    /// the loop's list, and where its next call is expected
    list: u64,
    expect: usize,
    /// the batch the loop is in: its calls up to `end` return `res`
    active: bool,
    start: usize,
    end: usize,
    n: i32,
    res: Vec<u8>,
    /// the monster (place in `res`) whose run threw: its call throws
    xerr: Option<usize>,
    buf: Vec<f64>,
    misses: u32,
    /// the plan: of the monsters `pobj` (the list from where it was made
    /// on), for doEnterFrame(`pn`); `pk`: where the loop is in it
    plan: Vec<Plan>,
    pobj: Vec<u64>,
    plist: u64,
    pn: i32,
    pk: usize,
    pvalid: bool,
    /// the plan's pieces (PPIECE monsters) made, and the next to make:
    /// made by the pool threads a little ahead of step 2
    pfin: Vec<AtomicBool>,
    pnext: AtomicUsize,
    /// runs put back since the plan was made
    fails: u32,
    /// plans made this game frame (past MAX_PLANS: one at a time)
    frame_plans: u32,
    /// the run's pieces, in order, and their logs; step 2's (D monsters),
    /// with where each starts
    pieces: Vec<Piece>,
    fin: Vec<AtomicBool>,
    logs: Vec<Log>,
    dlog: Vec<(usize, u64)>,
    dmark: Vec<(u32, u32)>,
}

/// (own cache lines: pieces run side by side on other threads)
#[derive(Default)]
#[repr(align(128))]
struct Log {
    w: Vec<(usize, u64)>,
    /// where each monster of the piece starts in `w`
    at: Vec<u32>,
}

static mut ST: State = State {
    list: 0,
    expect: 0,
    active: false,
    start: 0,
    end: 0,
    n: 0,
    res: Vec::new(),
    xerr: None,
    buf: Vec::new(),
    misses: 0,
    plan: Vec::new(),
    pobj: Vec::new(),
    plist: 0,
    pn: 0,
    pk: 0,
    pvalid: false,
    pfin: Vec::new(),
    pnext: AtomicUsize::new(0),
    fails: 0,
    frame_plans: 0,
    pieces: Vec::new(),
    fin: Vec::new(),
    logs: Vec::new(),
    dlog: Vec::new(),
    dmark: Vec::new(),
};

/// a batch is being made (game code an X runs from there must not start one)
static mut IN_BATCH: bool = false;

/// fewer monsters left than this: one at a time
const MIN: usize = 256;

pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // (a changed Monster.doEnterFrame runs translated, one by one)
        super::used(6) &&
        !crate::log::env_flag!("GCCS_NO_PAR") && !crate::log::env_flag!("GCCS_FAST_VERIFY") && crate::render::render_threads() > 1
    })
}

static BUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn bug(what: &str) {
    if !BUG.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("[par] BUG: {what} (monsters may differ from the serial run)");
    }
}

#[derive(Default)]
struct Stats {
    batches: u32,
    p: u32,
    d: u32,
    x: u32,
    planned: u32,
    serial: u32,
    ms: f64,
    plan_ms: f64,
    wait_ms: f64,
    x_ms: f64,
    d_ms: f64,
    plans: u32,
    undone: u32,
    /// X run in a batch; of them, how many drew another count than guessed
    /// (the monsters after them run again), and batches ended at one
    inl: u32,
    miss: u32,
    abort: u32,
}
static mut STATS: Stats = Stats {
    batches: 0,
    p: 0,
    d: 0,
    x: 0,
    planned: 0,
    serial: 0,
    ms: 0.0,
    plan_ms: 0.0,
    wait_ms: 0.0,
    x_ms: 0.0,
    d_ms: 0.0,
    plans: 0,
    undone: 0,
    inl: 0,
    miss: 0,
    abort: 0,
};

pub(super) unsafe fn stats_print(frame: u32) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| crate::log::env_flag!("GCCS_PAR_STATS")) || frame % 60 != 59 {
        return;
    }
    let s = unsafe { &mut *std::ptr::addr_of_mut!(STATS) };
    let f = 60.0;
    eprintln!(
        "[par] {frame} batches={:.1} P={:.0} D={:.1} X={:.1} inline={:.1} (miss {:.1} abort {:.1}) planned={:.0} serial={:.0} batch_ms={:.2} (plan {:.2} wait {:.2} X {:.2} D {:.2}) plans={:.2} undone={}",
        s.batches as f64 / f,
        s.p as f64 / f,
        s.d as f64 / f,
        s.x as f64 / f,
        s.inl as f64 / f,
        s.miss as f64 / f,
        s.abort as f64 / f,
        s.planned as f64 / f,
        s.serial as f64 / f,
        s.ms / f,
        s.plan_ms / f,
        s.wait_ms / f,
        s.x_ms / f,
        s.d_ms / f,
        s.plans as f64 / f,
        s.undone
    );
    eprintln!("[par] {frame} run cpu {:.2} ms/frame", crate::clock::ticks_to_ms(RUN_TICKS.swap(0, Relaxed)) / f);
    let (ln, lm) = (LOG_N.swap(0, Relaxed), LOG_M.swap(0, Relaxed));
    eprintln!("[par] {frame} log entries {:.1}/monster", ln as f64 / lm.max(1) as f64);
    let ph = &mut *std::ptr::addr_of_mut!(super::PHASE);
    eprintln!(
        "[par] {frame} renderMonsters {:.2} ms, renderHealthBars {:.2} ms, tryToFindCreatureTarget {:.2} ms ({:.0} calls)",
        ph[0].0 / f,
        ph[1].0 / f,
        ph[2].0 / f,
        ph[2].1 as f64 / f
    );
    eprintln!("[par] {frame} tryToFind scan {:.2} ms, sort {:.2} ms, candidates {:.0}/call, cases {:b}", ph[3].0 / f, ph[4].0 / f, (ph[4].1 - ph[4].1.min(ph[4].1 / 2 * 0)) as f64 / ph[2].1.max(1) as f64, ph[3].1);
    *ph = [(0.0, 0); 5];
    *s = Stats::default();
}

pub(super) fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::log::env_flag!("GCCS_PAR_STATS"))
}

#[inline(always)]
fn items(l: u64) -> Option<&'static Vec<Val>> {
    match &Val(l).as_obj()?.kind {
        ObjKind::Array(a) => Some(unsafe { &*(a as *const Vec<Val>) }),
        _ => None,
    }
}

/// Before a collection: the list may be freed (looked up again when needed).
pub(super) fn forget() {
    let st = unsafe { &mut *std::ptr::addr_of_mut!(ST) };
    if unsafe { IN_BATCH } {
        bug("a collection inside a batch");
        return;
    }
    st.list = 0;
    st.pvalid = false;
}

/// After a game frame: the loop starts again from the first monster.
pub(super) fn frame_end() {
    let st = unsafe { &mut *std::ptr::addr_of_mut!(ST) };
    if st.active {
        bug("the loop ended inside a batch");
        st.active = false;
    }
    st.list = 0;
    st.expect = 0;
    st.pvalid = false;
    st.frame_plans = 0;
}

/// The loop's call of doEnterFrame(n) on `this`: Some(result) when a batch
/// did (or does now) the monster's frame, None to run it as usual.
pub(super) unsafe fn call(env: u64, this: u64, n: i32) -> Option<RF<bool>> {
    if IN_BATCH {
        return None;
    }
    let st = &mut *std::ptr::addr_of_mut!(ST);
    if st.active {
        let l = items(st.list);
        let at = st.start;
        if l.is_some_and(|l| l.get(at).is_some_and(|v| v.0 == this)) && n == st.n && at < st.end {
            let k = at - (st.end - st.res.len());
            let r = st.res[k];
            st.start += 1;
            if st.start >= st.end {
                st.active = false;
                st.expect = st.end;
            }
            if st.xerr == Some(k) {
                return Some(Err(Thrown));
            }
            return Some(Ok(r != 0));
        }
        bug("doEnterFrame called out of the loop's order");
        st.active = false;
    }
    // where the loop is
    if st.list == 0 {
        let core = gv("ingameCore").ok();
        st.list = core.and_then(|c| props::get_public(c, crate::vm::vm().intern("monstersOnScene")).ok()).map_or(0, |v| v.0);
    }
    let mut l = items(st.list);
    let at = match l {
        Some(x) if x.get(st.expect).is_some_and(|v| v.0 == this) => st.expect,
        Some(x) if x.first().is_some_and(|v| v.0 == this) => 0,
        _ => {
            st.misses = st.misses.wrapping_add(1);
            if st.misses % 256 != 1 {
                return None;
            }
            let core = gv("ingameCore").ok();
            st.list = core.and_then(|c| props::get_public(c, crate::vm::vm().intern("monstersOnScene")).ok()).map_or(0, |v| v.0);
            l = items(st.list);
            match l {
                Some(x) if x.first().is_some_and(|v| v.0 == this) => 0,
                _ => return None,
            }
        }
    };
    let list = l.unwrap_unchecked();
    st.expect = at + 1;
    static MIN_AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    // GCCS_PAR_MIN=N: batches from N monsters on (tests)
    let min = *MIN_AT.get_or_init(|| std::env::var("GCCS_PAR_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(MIN).max(1));
    if list.len() - at < min || st.frame_plans > MAX_PLANS {
        if stats_on() {
            STATS.serial += 1;
        }
        return None;
    }
    let t0 = stats_on().then(crate::clock::ticks);
    IN_BATCH = true;
    let r = batch(st, list, at, n, env);
    IN_BATCH = false;
    if let Some(t0) = t0 {
        STATS.ms += crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t0));
        if r.is_none() {
            STATS.serial += 1;
        }
    }
    r
}

/// The context of a batch (None: no batch).
unsafe fn context(first: &Obj, n: i32) -> Option<Ctx> {
    // the layouts the pool threads use are looked up here
    let m = monster(first).or_else(|| { why("par ctx 4"); None })?;
    let q = monster_p(m).or_else(|| { why("par ctx Q"); None })?;
    if enumber(first.slots[m.hp].as_obj()?).is_none() {
        why("par ctx enumber");
        return None;
    }
    if let Some(node) = first.slots[m.target_node].as_obj() {
        learn_node(node.class);
    }
    let seen = UNKNOWN_NODE.swap(0, std::sync::atomic::Ordering::Relaxed);
    if seen != 0 {
        learn_node(seen as *mut ClassRt);
    }
    let calc = gv("ingameCalculator").ok().or_else(|| { why("par ctx 25"); None })?;
    let core = get_field(calc, "core").ok().or_else(|| { why("par ctx 26"); None })?;
    let orb = get_field(core, "orb").ok().or_else(|| { why("par ctx 27"); None })?;
    if let Some(o) = orb.as_obj() {
        learn_node(o.class);
    }
    let orb_ok = orb.is_obj() && get_field(orb, "pathNextNodesMatrix").is_ok_and(|v| !v.is_nullish());
    let pdm = get_field(core, "pathDistanceFromOrbMatrix").ok().and_then(|v| arr(v).map(|a| &*(a as *const Vec<Val>)));
    let statics = &(*(*m.class).class_obj).slots;
    let ids = |i: usize| arr(statics[i]).map(|a| &*(a as *const Vec<Val>));
    Some(Ctx { m, q, orb_ok, pdm, leg_ids: [ids(m.reaver_leg_ids), ids(m.giant_leg_ids)], n })
}

/// The MonsterP layout (None: not laid out as expected).
unsafe fn monster_p(m: &Monster) -> Option<&'static MonsterP> {
    static mut Q: usize = 0;
    if Q == 0 {
        Q = MonsterP::resolve(m.class).map_or(1, |q| Box::into_raw(Box::new(q)) as usize);
    }
    (Q != 1).then(|| &*(Q as *const MonsterP))
}

/// Note the layout of a class of target nodes (a MonsterNode, the Orb).
unsafe fn learn_node(c: *mut ClassRt) {
    if c.is_null() || (*&raw const NODES).iter().any(|x| x.is_some_and(|n| (*n).class == c)) {
        return;
    }
    let Some(k) = (*&raw const NODES).iter().position(|x| x.is_none()) else { return };
    let mut sup = c;
    let mut ok = false;
    while !sup.is_null() {
        if (*sup).full_name == "com.giab.games.gccs.steam.entity::MonsterNode" {
            ok = true;
            break;
        }
        sup = (*sup).sup;
    }
    match ok.then(|| Node::resolve(c)).flatten() {
        Some(x) => NODES[k] = Some(Box::into_raw(Box::new(x))),
        None => eprintln!("[par] a target node is not laid out as expected ({})", (*c).full_name),
    }
}

// ------------------------------------------------------------------ one call

/// A field read the way the runtime reads it, the slot remembered by class
/// (a plain slot; anything else is read by name each time).
struct Field {
    name: &'static str,
    class: *mut ClassRt,
    idx: usize,
}
impl Field {
    const fn new(name: &'static str) -> Field {
        Field { name, class: std::ptr::null_mut(), idx: usize::MAX }
    }
    #[inline]
    unsafe fn get(&mut self, o: Val) -> Option<Val> {
        let p = o.as_obj()?;
        if !self.class.is_null() && p.class == self.class {
            return Some(p.slots[self.idx]);
        }
        match binding_of(o, self.name) {
            Some((h, Binding::Slot { idx, .. })) => {
                self.class = (*h).class;
                self.idx = idx as usize;
                Some((*h).slots[idx as usize])
            }
            _ => get_field(o, self.name).ok(),
        }
    }
}

/// GV.ingameCalculator: the static slot, once found (else by name).
unsafe fn ingame_calculator() -> Option<Val> {
    static mut AT: Option<(*mut Obj, usize)> = None;
    static mut LOOKED: bool = false;
    if !LOOKED {
        LOOKED = true;
        let v = crate::vm::vm();
        let ns = v.ns_public_uri("com.giab.games.gccs.steam");
        if let Ok(Some(g)) = props::get_global(v.intern("GV"), &NsSpec::One(ns)) {
            if let Some(o) = g.as_obj() {
                if let ObjKind::Class(rt) = o.kind {
                    let n = v.intern("ingameCalculator");
                    if let Some(list) = (*rt).ctraits.by_name.get(&n) {
                        if let [(_, Binding::Slot { idx, .. })] = list[..] {
                            let holder = (*rt).class_obj;
                            if std::ptr::eq(holder, o) {
                                AT = Some((holder, idx as usize));
                            }
                        }
                    }
                }
            }
        }
    }
    match AT {
        Some((h, i)) => Some((*h).slots[i]),
        None => gv("ingameCalculator").ok(),
    }
}

/// What patrol() reads from the rest of the game, for a call on its own.
unsafe fn patrol_ctx(o: &Obj, m: &'static Monster) -> Option<Ctx> {
    static mut CORE: Field = Field::new("core");
    static mut ORB: Field = Field::new("orb");
    static mut PNM: Field = Field::new("pathNextNodesMatrix");
    static mut PDM: Field = Field::new("pathDistanceFromOrbMatrix");
    let q = monster_p(m)?;
    if let Some(node) = o.slots[m.target_node].as_obj() {
        learn_node(node.class);
    }
    let calc = ingame_calculator()?;
    let core = (*&raw mut CORE).get(calc)?;
    let orb = (*&raw mut ORB).get(core)?;
    let orb_ok = orb.is_obj() && (*&raw mut PNM).get(orb).is_some_and(|v| !v.is_nullish());
    let pdm = (*&raw mut PDM).get(core).and_then(|v| arr(v).map(|a| &*(a as *const Vec<Val>)));
    Some(Ctx { m, q, orb_ok, pdm, leg_ids: [None, None], n: 0 })
}

/// The generator itself.
struct Direct;
impl Rnd for Direct {
    const PROBE: bool = false;
    #[inline(always)]
    fn next(&mut self) -> f64 {
        crate::builtins::math::random()
    }
    #[inline(always)]
    fn swarm(&mut self, t: f64) -> bool {
        t > 1.0 + self.next() * 2.0
    }
}

/// Monster.getNextPatrolSector() on `this`, called by the game (not by a
/// batch): true when done here, false to run the translated method (an
/// unusual monster or path: nothing is changed, the generator included).
pub(super) unsafe fn next_patrol(this: u64) -> bool {
    static mut LOG: Vec<(usize, u64)> = Vec::new();
    if let Some(done) = placed_loop(this) {
        return done;
    }
    let Some(o) = Val(this).as_obj() else { return false };
    let Some(m) = mon_of(o) else { return false };
    // (isKilled: the game destroys it)
    if o.slots[m.is_killed].0 != abi::FALSE {
        return false;
    }
    let Some(c) = patrol_ctx(o, m) else { return false };
    let log = &mut *&raw mut LOG;
    log.clear();
    let rng = crate::builtins::math::rng_state();
    let p = o as *const Obj as *mut Obj;
    match patrol(&mut Undo { log: &mut *log }, &mut Direct, p, &c) {
        Ok(_) => true,
        Err(_) => {
            undo(log);
            crate::builtins::math::set_rng_state(rng);
            false
        }
    }
}

/// Hints for the monsters a little further on in `ms` (up to `end`), as
/// prefetch_monsters gives them: objects 6 ahead, their slots 4 ahead, the
/// objects in their slots 2 ahead and those objects' contents 1 ahead
/// (each stage reads only what an earlier one fetched). Nothing is changed
/// or used: a prefetch cannot fault.
/// GCCS_PAR_AHEAD=N: hints N times as far ahead (0: none; tests)
fn ahead_mul() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_PAR_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(1))
}

#[inline(always)]
unsafe fn ahead(ms: &[Val], i: usize, end: usize, m: &Monster, lines: u64) {
    let d = ahead_mul();
    if d == 0 {
        return;
    }
    #[inline(always)]
    unsafe fn pf<T>(p: *const T) {
        #[cfg(target_arch = "x86_64")]
        std::arch::x86_64::_mm_prefetch(p as *const i8, std::arch::x86_64::_MM_HINT_T0);
        #[cfg(not(target_arch = "x86_64"))]
        let _ = p;
    }
    let at = |k: usize| -> Option<&Obj> {
        let o = ms.get(i + k).filter(|_| i + k < end)?.as_obj()?;
        Some(o)
    };
    if let Some(o) = at(6 * d) {
        pf(o as *const Obj);
    }
    if let Some(o) = at(4 * d) {
        if o.class == m.class {
            let s = o.slots.as_ptr() as *const u8;
            let mut b = lines;
            while b != 0 {
                let k = b.trailing_zeros() as usize;
                b &= b - 1;
                pf(s.add(k * 64));
                pf(s.add(k * 64 + 63));
            }
        }
    }
    const HELD: usize = 18;
    let held = |o: &Obj| -> [Val; HELD] {
        let f = [
            m.leg_xs, m.leg_ys, m.leg_blit_frames, m.leg_blit_sheets, m.leg_optimal_xs, m.leg_optimal_ys, m.elbow_xs, m.elbow_ys,
            m.elbow_rot_xs, m.elbow_rot_ys, m.arm_blit_frames, m.lower_arm_blit_frames, m.lower_arm_motion_steps,
            m.lower_arm_motion_speeds, m.hp, m.hp_max, m.hp_regen, m.armor_level,
        ];
        f.map(|k| o.slots[k])
    };
    if let Some(o) = at(2 * d) {
        if o.class == m.class {
            for v in held(o) {
                if let Some(x) = v.as_obj() {
                    pf(x as *const Obj);
                }
            }
        }
    }
    if let Some(o) = at(d) {
        if o.class == m.class {
            for v in held(o) {
                if let Some(x) = v.as_obj() {
                    match &x.kind {
                        ObjKind::Array(v) => pf(v.as_ptr()),
                        _ => pf(x.slots.as_ptr()),
                    }
                }
            }
        }
    }
}

/// A new plan for the monsters of `list` from `at` to its end.
unsafe fn plan(st: &mut State, list: &'static Vec<Val>, at: usize) {
    let len = list.len() - at;
    st.plan.clear();
    st.plan.resize(len, Plan::default());
    st.pobj.clear();
    st.pobj.extend(list[at..].iter().map(|v| v.0));
    st.plist = st.list;
    st.pk = 0;
    st.fails = 0;
    st.pvalid = true;
    st.pfin.clear();
    st.pfin.resize_with(len.div_ceil(PPIECE), || AtomicBool::new(false));
    st.pnext.store(0, Relaxed);
    st.frame_plans += 1;
    if stats_on() {
        STATS.plans += 1;
    }
}

/// monsters in a piece of the plan
const PPIECE: usize = 64;

/// GCCS_PAR_PLAN_AHEAD=N: pieces of the plan made at most N ahead of step 2
fn plan_ahead() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_PAR_PLAN_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(32).max(1))
}

/// Step 1 for piece `c` of the plan (`len` monsters `ms`). (Made just ahead
/// of step 2, so the run finds the monsters in the caches; each touches
/// only itself, so it may be planned while others run.)
unsafe fn plan_piece(plan: *mut Plan, ms: *const Val, len: usize, c: usize, ctx: &Ctx) {
    thread_local! {
        static LOG: std::cell::RefCell<Vec<(usize, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    LOG.with(|d| {
        let mut log = d.borrow_mut();
        for i in c * PPIECE..((c + 1) * PPIECE).min(len) {
            let e = &mut *plan.add(i);
            *e = Plan { kind: K_X, ..Plan::default() };
            let Some(o) = (*ms.add(i)).as_obj() else { continue };
            if mon_of(o).is_none() {
                continue;
            }
            log.clear();
            let mut probe = Probe { n: 0, swarm: None };
            XJ.with(|c| c.set(0));
            let r = exec(&mut Trial { log: &mut log }, &mut probe, o as *mut Obj, ctx);
            undo(&log);
            if let Some((k, t)) = probe.swarm {
                e.spos = k as u8 + 1;
                e.t = t;
            }
            match r {
                Ok(_) if probe.n <= 200 => {
                    e.kind = K_P;
                    e.cnt = probe.n as u8;
                }
                Err(D) => e.kind = K_D,
                _ => {
                    e.xline = XLINE.with(|c| c.get()) as u16;
                    let xj = XJ.with(|c| c.get());
                    if xj >> 31 != 0 && probe.n <= 200 {
                        e.reach = true;
                        e.cnt = probe.n as u8;
                        e.xj = xj as u8;
                        e.xk = (xj >> 8) as u8;
                    }
                }
            }
        }
    });
}

/// plans of the rest of the list in one game frame before the rest of it
/// runs one monster at a time (put-backs over and over replan it each
/// time: without a bound that costs many times the serial frame)
const MAX_PLANS: u32 = 6;

/// most monsters run in one go (bounds the logs)
const SEG: usize = 8192;

/// monsters per piece of the run
const PIECE: usize = 16;

// ------------------------------------------------------------------ the run

/// Step 3, as step 2 goes: the pieces step 2 has placed are run by the pool
/// threads (and by the game thread while it waits for them), oldest first.
struct Run {
    /// pieces taken, placed (published); each piece's "finished" (pieces
    /// finish out of order), and below which all are (game thread's)
    next: AtomicUsize,
    published: AtomicUsize,
    fin: *const AtomicBool,
    low: std::cell::Cell<usize>,
    /// the batch is over: the pool threads leave
    stop: AtomicBool,
    /// the first monster whose run is not the serial one
    fail: AtomicUsize,
    /// the stream's numbers (moved only while no piece runs)
    bp: AtomicUsize,
    pieces: *const Piece,
    logs: *mut Log,
    plan: *const Plan,
    res: *mut u8,
    ms: *const Val,
    ctx: *const Ctx,
    lines: u64,
    fail_every: usize,
    /// the plan (all of it, from its first monster): its pieces made, the
    /// next to make, made up to `plimit` (step 2 is at piece `pfront`)
    pl: *mut Plan,
    pms: *const Val,
    plen: usize,
    pfin: *const AtomicBool,
    pnext: *const AtomicUsize,
    plimit: AtomicUsize,
    pfront: AtomicUsize,
    pw: usize,
}
unsafe impl Sync for Run {}

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};

impl Run {
    /// Make or run a piece; false if none is waiting. (The plan first when
    /// it is not far ahead of step 2: the game thread waits for it there.)
    unsafe fn one(&self) -> bool {
        let urgent = (*self.pnext).load(Relaxed) < self.pfront.load(Relaxed) + self.pw / 2;
        if urgent && self.take_plan() {
            return true;
        }
        self.take_run() || self.take_plan()
    }

    /// Make the next piece of the plan, if it may be made now.
    unsafe fn take_plan(&self) -> bool {
        if self.pnext.is_null() {
            return false;
        }
        let pn = &*self.pnext;
        let mut c = pn.load(Acquire);
        loop {
            if c >= self.plimit.load(Acquire) {
                return false;
            }
            match pn.compare_exchange_weak(c, c + 1, AcqRel, Acquire) {
                Ok(_) => break,
                Err(x) => c = x,
            }
        }
        plan_piece(self.pl, self.pms, self.plen, c, &*self.ctx);
        (*self.pfin.add(c)).store(true, Release);
        true
    }

    /// Until the plan's piece `pc` is made (making pieces here meanwhile).
    unsafe fn need_plan(&self, pc: usize) {
        self.pfront.store(pc, Relaxed);
        let lim = (pc + self.pw).min(self.plen.div_ceil(PPIECE));
        if lim > self.plimit.load(Relaxed) {
            self.plimit.store(lim, Release);
        }
        let f = &*self.pfin.add(pc);
        if f.load(Acquire) {
            return;
        }
        let t0 = if stats_on() { crate::clock::ticks() } else { 0 };
        while !f.load(Acquire) {
            if !self.take_plan() && !self.take_run() {
                std::hint::spin_loop();
            }
        }
        if stats_on() {
            STATS.plan_ms += crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t0));
        }
    }

    /// Take one placed piece and run it; false if none is waiting.
    unsafe fn take_run(&self) -> bool {
        let mut c = self.next.load(Acquire);
        loop {
            if c >= self.published.load(Acquire) {
                return false;
            }
            match self.next.compare_exchange_weak(c, c + 1, AcqRel, Acquire) {
                Ok(_) => break,
                Err(x) => c = x,
            }
        }
        self.piece(c);
        (*self.fin.add(c)).store(true, Release);
        true
    }

    unsafe fn piece(&self, c: usize) {
        let t0 = if stats_on() { crate::clock::ticks() } else { 0 };
        self.piece_(c);
        if stats_on() {
            RUN_TICKS.fetch_add(crate::clock::ticks().wrapping_sub(t0), Relaxed);
        }
    }

    unsafe fn piece_(&self, c: usize) {
        let p = *self.pieces.add(c);
        let lg = &mut *self.logs.add(c);
        // (the logs are filled here, not where other threads can see them)
        let mut w = std::mem::take(&mut lg.w);
        let mut at = std::mem::take(&mut lg.at);
        w.clear();
        at.clear();
        self.run_piece(p, &mut w, &mut at);
        if stats_on() {
            LOG_N.fetch_add(w.len() as u64, Relaxed);
            LOG_M.fetch_add((p.b - p.a) as u64, Relaxed);
        }
        lg.w = w;
        lg.at = at;
    }

    #[inline(always)]
    unsafe fn run_piece(&self, p: Piece, w: &mut Vec<(usize, u64)>, at: &mut Vec<u32>) {
        let ctx = &*self.ctx;
        let end = p.end as usize;
        let ms = std::slice::from_raw_parts(self.ms, end);
        let bp = self.bp.load(Relaxed) as *const f64;
        let (a, b) = (p.a as usize, p.b as usize);
        for k in (1..6 * ahead_mul().max(1)).rev() {
            if let Some(j) = a.checked_sub(k) {
                ahead(ms, j, end, ctx.m, self.lines);
            }
        }
        for i in a..b {
            at.push(w.len() as u32);
            let e = &*self.plan.add(i);
            ahead(ms, i, end, ctx.m, self.lines);
            if e.kind != K_P || i > self.fail.load(Relaxed) {
                continue;
            }
            let o = ms[i].as_obj().unwrap_unchecked() as *mut Obj;
            let mut rng = Slice { p: bp.add(e.off as usize), left: e.rc as usize, over: false };
            let r = exec(&mut Undo { log: w }, &mut rng, o, ctx);
            // (test: GCCS_PAR_FAIL=N puts back some runs as if they had
            // drawn another count)
            if self.fail_every > 0 && (e.off as usize + i) % self.fail_every == self.fail_every / 2 {
                self.fail.fetch_min(i, Relaxed);
                continue;
            }
            match r {
                Ok(gone) if !rng.over && rng.left == 0 => *self.res.add(i) = gone as u8,
                _ => {
                    self.fail.fetch_min(i, Relaxed);
                }
            }
        }
    }

    /// Until pieces 0..k are finished (running some here).
    unsafe fn wait(&self, k: usize) {
        let mut low = self.low.get();
        while low < k {
            if (*self.fin.add(low)).load(Acquire) {
                low += 1;
            } else if !self.one() {
                std::hint::spin_loop();
            }
        }
        self.low.set(low);
    }

    unsafe fn wait_all(&self) {
        self.wait(self.published.load(Relaxed));
    }

    /// A pool thread: runs pieces until the batch is over.
    fn helper(&self) {
        let mut idle = 0u32;
        while !self.stop.load(Relaxed) {
            if unsafe { self.one() } {
                idle = 0;
            } else {
                idle += 1;
                if idle < 512 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Forget the pieces from `k` on (none of them runs).
    fn back_to(&self, k: usize) {
        self.published.store(k, SeqCst);
        self.next.store(k, SeqCst);
        self.low.set(self.low.get().min(k));
    }
}

static RUN_TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOG_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LOG_M: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What an X that reaches its target node draws, after the draws the plan
/// saw before it: learned, by monster kind, step, steps and leg pulls
/// after it (-1: not seen yet).
static mut AFTER: [[[[i16; 8]; 8]; 8]; 3] = [[[[-1; 8]; 8]; 8]; 3];

/// The tower shots and bolts on the field and what they aim at (an X aimed
/// at runs those hits: game code that touches other monsters).
#[derive(Default)]
struct Shots {
    lists: [(u64, usize); 2],
    aimed: Vec<u64>,
    built: bool,
}
impl Shots {
    unsafe fn lists() -> Option<[(u64, usize); 2]> {
        let core = gv("ingameCore").ok()?;
        let mut out = [(0, 0); 2];
        for (k, name) in ["towerShots", "towerBolts"].iter().enumerate() {
            let l = get_field(core, name).ok()?;
            out[k] = (l.0, arr(l)?.len());
        }
        Some(out)
    }
    /// Whether nothing aims at `o` (false: unknown).
    unsafe fn clear(&mut self, o: u64) -> bool {
        let Some(ls) = Shots::lists() else { return false };
        if !self.built || ls != self.lists {
            self.aimed.clear();
            self.built = false;
            for &(l, _) in &ls {
                let Some(a) = arr(Val(l)) else { return false };
                for &s in a.iter() {
                    match get_field(s, "target") {
                        Ok(t) => self.aimed.push(t.0),
                        Err(_) => return false,
                    }
                }
            }
            self.aimed.sort_unstable();
            self.lists = ls;
            self.built = true;
        }
        self.aimed.binary_search(&o).is_err()
    }
}

/// An X run in the batch, once every monster before it is known to be
/// right: where the stream was (`sx`, at `bx`), where its guessed draws
/// leave it (`ax`), and how far the run and step 2 had come.
struct Pend {
    i: usize,
    sx: [u64; 2],
    ax: [u64; 2],
    bx: usize,
    pieces: usize,
    dmark: usize,
    len: usize,
    key: (usize, usize, usize, usize),
    base: usize,
}

fn ensure(run: &Run, buf: &mut Vec<f64>, need: usize) {
    if buf.capacity() < need {
        // (no piece may read the numbers while they move)
        unsafe { run.wait_all() };
        buf.reserve(need * 2 - buf.len());
        run.bp.store(buf.as_ptr() as usize, Relaxed);
    }
}

/// Do the monsters of `list` from `at` on, up to the first that needs the
/// game: the result of the one at `at`, None if it needs the game itself.
///
/// The plan is made once for the rest of the list and used by the batches
/// after it; an X monster run in between may change what a later one does
/// (or take itself off the list: the plan follows the objects). That is
/// safe because the plan only says how many numbers each monster draws:
/// every run is logged, and a monster that drew another count, or needed
/// the game, is put back with every monster after it in the batch (and
/// the generator with them); the batch ends before it and the rest is
/// planned again.
///
/// Monsters reaching the orb (X: game code) run inside the batch, in
/// their place in the stream of numbers, when nothing aims at them: that
/// code changes only the monster and the game's totals (mana, stats), which
/// no monster of the batch reads. Before it runs, every monster before it
/// has run and been checked; the monsters after it are placed with a guess
/// of how many numbers it draws (and run while it runs). A wrong guess:
/// those after it are put back and placed again.
unsafe fn batch(st: &mut State, list: &'static Vec<Val>, at: usize, n: i32, env: u64) -> Option<RF<bool>> {
    let first = list[at].as_obj()?;
    let Some(c) = context(first, n) else {
        why("par: no context");
        return None;
    };
    let ctx = &c;
    let tick = || if stats_on() { crate::clock::ticks() } else { 0 };
    let since = |t: u64| crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t));
    let t1 = tick();
    // where the loop is in the plan
    let mut k0 = None;
    if st.pvalid && st.pn == n && st.plist == st.list {
        let me = list[at].0;
        k0 = (st.pk..(st.pk + 4).min(st.pobj.len())).find(|&k| st.pobj[k] == me);
    }
    let k0 = match k0 {
        Some(k) => k,
        None => {
            st.pn = n;
            plan(st, list, at);
            0
        }
    };
    if stats_on() {
        STATS.plan_ms += since(t1);
        STATS.batches += 1;
    }
    let avail = (st.plan.len() - k0).min(list.len() - at).min(SEG);
    let buf = &mut *(&mut st.buf as *mut Vec<f64>);
    buf.clear();
    st.dlog.clear();
    st.dmark.clear();
    st.res.clear();
    st.res.resize(avail, 0);
    st.xerr = None;
    st.pieces.clear();
    st.pieces.reserve(avail);
    if st.logs.len() < avail {
        st.logs.resize_with(avail, Log::default);
    }
    if st.fin.len() < avail {
        st.fin.resize_with(avail, || AtomicBool::new(false));
    }
    ensure(&Run::dummy(), buf, avail * 8 + 4096);
    static FAIL: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let fail_every = *FAIL.get_or_init(|| std::env::var("GCCS_PAR_FAIL").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    let run = Run {
        next: AtomicUsize::new(0),
        published: AtomicUsize::new(0),
        fin: st.fin.as_ptr(),
        low: std::cell::Cell::new(0),
        stop: AtomicBool::new(false),
        fail: AtomicUsize::new(usize::MAX),
        bp: AtomicUsize::new(buf.as_ptr() as usize),
        pieces: st.pieces.as_ptr(),
        logs: st.logs.as_mut_ptr(),
        plan: st.plan.as_ptr().add(k0),
        res: st.res.as_mut_ptr(),
        ms: st.pobj.as_ptr().add(k0) as *const Val,
        ctx,
        lines: ctx.m.lines(),
        fail_every,
        pl: st.plan.as_mut_ptr(),
        pms: st.pobj.as_ptr() as *const Val,
        plen: st.plan.len(),
        pfin: st.pfin.as_ptr(),
        pnext: &st.pnext,
        plimit: AtomicUsize::new(0),
        pfront: AtomicUsize::new(k0 / PPIECE),
        pw: plan_ahead(),
    };
    let helper = || run.helper();
    let stop = crate::render::pool::pool().alongside(&helper, &run.stop, || drive(st, list, at, k0, avail, env, ctx, &run, buf));
    st.pk = k0 + stop;
    if stop == 0 {
        if crate::log::env_flag!("GCCS_PAR_WHY") {
            let o = list[at].as_obj().unwrap_unchecked();
            let mut dry = Dry::new();
            let r = exec(&mut dry, &mut Probe { n: 0, swarm: None }, o as *mut Obj, ctx);
            eprintln!("[par] first is {:?} (kind {}) line {}", r.err(), st.plan[k0].kind, XLINE.with(|c| c.get()));
        }
        return None;
    }
    if stats_on() {
        STATS.planned += stop as u32;
    }
    st.res.truncate(stop);
    st.start = at + 1;
    st.end = at + stop;
    st.n = n;
    st.active = st.start < st.end;
    if !st.active {
        st.expect = st.end;
    }
    if st.xerr == Some(0) {
        return Some(Err(Thrown));
    }
    Some(Ok(st.res[0] != 0))
}

impl Run {
    /// (only for `ensure` before the run starts)
    fn dummy() -> Run {
        Run {
            next: AtomicUsize::new(0),
            published: AtomicUsize::new(0),
            fin: std::ptr::null(),
            low: std::cell::Cell::new(0),
            stop: AtomicBool::new(false),
            fail: AtomicUsize::new(0),
            bp: AtomicUsize::new(0),
            pieces: std::ptr::null(),
            logs: std::ptr::null_mut(),
            plan: std::ptr::null(),
            res: std::ptr::null_mut(),
            ms: std::ptr::null(),
            ctx: std::ptr::null(),
            lines: 0,
            fail_every: 0,
            pl: std::ptr::null_mut(),
            pms: std::ptr::null(),
            plen: 0,
            pfin: std::ptr::null(),
            pnext: std::ptr::null(),
            plimit: AtomicUsize::new(0),
            pfront: AtomicUsize::new(0),
            pw: 1,
        }
    }
}

/// Steps 2 and 3 of a batch, on the game thread: where the batch stops.
#[allow(clippy::too_many_arguments)]
unsafe fn drive(st: &mut State, list: &'static Vec<Val>, at: usize, k0: usize, avail: usize, env: u64, ctx: &Ctx, run: &Run, buf: &mut Vec<f64>) -> usize {
    let tick = || if stats_on() { crate::clock::ticks() } else { 0 };
    let since = |t: u64| crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t));
    static NO_INLINE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let inline = !*NO_INLINE.get_or_init(|| crate::log::env_flag!("GCCS_PAR_NO_INLINE"));
    let m = ctx.m;
    let mut shots = Shots::default();
    // the stream as it was at the last point known to be right
    let mut ck = (crate::builtins::math::rng_state(), 0usize);
    let mut pend: Option<Pend> = None;
    let mut i = 0;
    let stop;
    'outer: loop {
        let (end, x) = order(st, list, at, k0, avail, i, ctx, run, buf, inline, &mut shots);
        if let Some(p) = pend.take() {
            // everything before p is run and right?
            let t = tick();
            run.wait(p.pieces);
            if stats_on() {
                STATS.wait_ms += since(t);
            }
            let f = run.fail.load(Acquire);
            if f < p.i {
                stop = rollback(st, run, k0, f, ck);
                return stop;
            }
            let o = st.pobj[k0 + p.i];
            let po = Val(o).as_obj().unwrap_unchecked() as *mut Obj;
            if list.get(at + p.i).map(|v| v.0) != Some(o) || list.len() != p.len || !shots.clear(o) {
                // (it can not run here after all: the batch ends before it)
                put_back(st, run, k0, &p);
                crate::builtins::math::set_rng_state(p.sx);
                if stats_on() {
                    STATS.abort += 1;
                }
                return p.i;
            }
            let cur = crate::builtins::math::rng_state();
            crate::builtins::math::set_rng_state(p.sx);
            let tx = tick();
            let r = super::do_enter_frame(env, Val(o), po, m, ctx.n);
            if stats_on() {
                STATS.x_ms += since(tx);
            }
            let actual = crate::builtins::math::rng_state();
            learn(&p, actual);
            st.plan[k0 + p.i].kind = K_DONE;
            match r {
                Ok(v) => st.res[p.i] = (v.0 == abi::TRUE) as u8,
                Err(_) => st.xerr = Some(p.i),
            }
            if stats_on() {
                STATS.inl += 1;
                STATS.x += 1;
            }
            if r.is_err() || list.len() != p.len || list.get(at + p.i).map(|v| v.0) != Some(o) {
                put_back(st, run, k0, &p);
                crate::builtins::math::set_rng_state(actual);
                return p.i + 1;
            }
            if actual == p.ax {
                crate::builtins::math::set_rng_state(cur);
                ck = (p.ax, p.bx);
            } else {
                // another count than guessed: the monsters after it again
                put_back(st, run, k0, &p);
                crate::builtins::math::set_rng_state(actual);
                ck = (actual, p.bx);
                if stats_on() {
                    STATS.miss += 1;
                }
                i = p.i + 1;
                continue 'outer;
            }
        }
        match x {
            Some(xi) => {
                pend = Some(guess(st, list, k0, xi, run, buf));
                i = xi + 1;
            }
            None => {
                stop = end;
                break;
            }
        }
    }
    let t = tick();
    run.wait_all();
    if stats_on() {
        STATS.wait_ms += since(t);
    }
    let f = run.fail.load(Acquire);
    if f < stop {
        return rollback(st, run, k0, f, ck);
    }
    stop
}

/// Step 2 from `i`: each P monster gets the place of its first number in
/// the stream (placed for the run in pieces), D monsters are run here. Ends
/// at the first X: Some(it) if it can run in the batch.
#[allow(clippy::too_many_arguments)]
unsafe fn order(st: &mut State, list: &'static Vec<Val>, at: usize, k0: usize, avail: usize, mut i: usize, ctx: &Ctx, run: &Run, buf: &mut Vec<f64>, inline: bool, shots: &mut Shots) -> (usize, Option<usize>) {
    let mut pa = i;
    let publish = |st: &mut State, pa: &mut usize, b: usize| {
        if b > *pa {
            st.pieces.push(Piece { a: *pa as u32, b: b as u32, end: avail as u32 });
            st.fin[st.pieces.len() - 1].store(false, Relaxed);
            run.published.store(st.pieces.len(), Release);
        }
        *pa = b;
    };
    let fill = |buf: &mut Vec<f64>, to: usize| {
        ensure(run, buf, to);
        crate::builtins::math::fill_random(buf, to);
    };
    let (mut np, mut nd) = (0u32, 0u32);
    let mut x = None;
    let mut pc_ok = usize::MAX;
    while i < avail {
        if list.get(at + i).map(|v| v.0) != Some(st.pobj[k0 + i]) {
            // (the list changed: planned again from there)
            st.pvalid = false;
            break;
        }
        let pc = (k0 + i) / PPIECE;
        if pc != pc_ok {
            run.need_plan(pc);
            pc_ok = pc;
        }
        let e = &mut st.plan[k0 + i];
        let cur = buf.len();
        match e.kind {
            K_P => {
                e.off = cur as u32;
                let mut cnt = e.cnt as usize;
                if e.spos > 0 {
                    let k = cur + e.spos as usize - 1;
                    fill(buf, k + 1);
                    if e.t > 1.0 + buf[k] * 2.0 {
                        cnt += 3;
                    }
                }
                e.rc = cnt as u8;
                fill(buf, cur + cnt);
                np += 1;
            }
            K_D => {
                let td = if stats_on() { crate::clock::ticks() } else { 0 };
                ensure(run, buf, cur + 4096);
                let rs = crate::builtins::math::rng_state();
                let o = Val(st.pobj[k0 + i]).as_obj().unwrap_unchecked() as *mut Obj;
                let mark = st.dlog.len();
                let mut live = Live { buf: &mut *buf, over: false };
                let r = exec(&mut Undo { log: &mut st.dlog }, &mut live, o, ctx);
                let over = live.over;
                match r {
                    Ok(gone) if !over => {
                        st.dmark.push((i as u32, mark as u32));
                        e.kind = K_DONE;
                        st.res[i] = gone as u8;
                        nd += 1;
                        if stats_on() {
                            STATS.d_ms += crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(td));
                        }
                    }
                    _ => {
                        // it needs the game after all: it ends the batch
                        undo(&st.dlog[mark..]);
                        st.dlog.truncate(mark);
                        crate::builtins::math::set_rng_state(rs);
                        buf.truncate(cur);
                        if stats_on() {
                            STATS.x += 1;
                        }
                        break;
                    }
                }
            }
            K_X if inline && e.reach && ctx.n > 0 && {
                let o = Val(st.pobj[k0 + i]).as_obj().unwrap_unchecked();
                let orb = o.slots[ctx.m.carried_orblet];
                (orb.is_null() || orb.is_undef()) && shots.clear(st.pobj[k0 + i])
            } =>
            {
                x = Some(i);
                break;
            }
            _ => {
                if stats_on() {
                    STATS.x += 1;
                }
                if crate::log::env_flag!("GCCS_PAR_WHY") {
                    eprintln!("[par] X at line {}", e.xline);
                }
                break;
            }
        }
        i += 1;
        if i - pa >= PIECE {
            publish(st, &mut pa, i);
        }
    }
    publish(st, &mut pa, i);
    if stats_on() {
        STATS.p += np;
        STATS.d += nd;
    }
    (i, x)
}

/// The kind of a monster: 0 reaver, 1 swarmling, 2 giant.
fn kind(o: &Obj, m: &Monster) -> usize {
    if o.slots[m.is_giant].0 == abi::TRUE {
        2
    } else if o.slots[m.is_swarmling].0 == abi::TRUE {
        1
    } else {
        0
    }
}

/// X `xi` will run in the batch: the stream skips the numbers it is
/// guessed to draw (the monsters after it are placed after those).
unsafe fn guess(st: &mut State, list: &Vec<Val>, k0: usize, xi: usize, run: &Run, buf: &Vec<f64>) -> Pend {
    use crate::builtins::math::{random, rng_state, set_rng_state};
    let e = st.plan[k0 + xi];
    let o = Val(st.pobj[k0 + xi]).as_obj().unwrap_unchecked();
    let m = mon_of(o).unwrap_unchecked();
    let sx = rng_state();
    let mut base = e.cnt as usize;
    if e.spos > 0 {
        // a swarmling's "change now?", with the number it will draw
        for _ in 0..e.spos - 1 {
            random();
        }
        if e.t > 1.0 + random() * 2.0 {
            base += 3;
        }
        set_rng_state(sx);
    }
    let key = (kind(o, m), (e.xj as usize).min(7), (st.pn as usize).min(7), (e.xk as usize).min(7));
    let after = AFTER[key.0][key.1][key.2][key.3];
    let g = base + if after >= 0 { after as usize } else { 18 };
    for _ in 0..g {
        random();
    }
    Pend { i: xi, sx, ax: rng_state(), bx: buf.len(), pieces: run.published.load(Relaxed), dmark: st.dmark.len(), len: list.len(), key, base }
}

/// What X `p` drew (from `sx` to `actual`): learned for the next guess.
unsafe fn learn(p: &Pend, actual: [u64; 2]) {
    use crate::builtins::math::{random, rng_state, set_rng_state};
    let now = rng_state();
    set_rng_state(p.sx);
    let mut d = 0usize;
    while rng_state() != actual && d < 1024 {
        random();
        d += 1;
    }
    set_rng_state(now);
    if d < 1024 && d >= p.base && d - p.base < i16::MAX as usize {
        let k = p.key;
        AFTER[k.0][k.1][k.2][k.3] = (d - p.base) as i16;
    }
}

/// Put back everything placed after X `p`: the runs of the pieces placed
/// since, the D monsters run since (they run again when placed again), and
/// the stream's numbers.
unsafe fn put_back(st: &mut State, run: &Run, k0: usize, p: &Pend) {
    run.wait_all();
    for c in (p.pieces..st.pieces.len()).rev() {
        undo(&st.logs[c].w);
    }
    st.pieces.truncate(p.pieces);
    run.back_to(p.pieces);
    if p.dmark < st.dmark.len() {
        let s = st.dmark[p.dmark].1 as usize;
        undo(&st.dlog[s..]);
        for &(i, _) in &st.dmark[p.dmark..] {
            st.plan[k0 + i as usize].kind = K_D;
        }
        st.dlog.truncate(s);
        st.dmark.truncate(p.dmark);
    }
    st.buf.truncate(p.bx);
    if run.fail.load(Acquire) > p.i {
        run.fail.store(usize::MAX, Release);
    }
}

/// Monster `f`'s run was not the serial one: put back it and every
/// monster after it, and the generator where `f` found it (from `ck`, the
/// stream at the last point known to be right). Where the batch stops.
unsafe fn rollback(st: &mut State, run: &Run, k0: usize, f: usize, ck: ([u64; 2], usize)) -> usize {
    run.wait_all();
    for c in (0..st.pieces.len()).rev() {
        let p = st.pieces[c];
        if p.b as usize <= f {
            break;
        }
        let lg = &st.logs[c];
        let from = if p.a as usize <= f { lg.at[f - p.a as usize] as usize } else { 0 };
        undo(&lg.w[from..]);
    }
    if let Some(&(_, s)) = st.dmark.iter().find(|&&(i, _)| i as usize > f) {
        undo(&st.dlog[s as usize..]);
        // (put back: they run again, in the next batch)
        for &(i, _) in st.dmark.iter().filter(|&&(i, _)| i as usize > f) {
            st.plan[k0 + i as usize].kind = K_D;
        }
    }
    crate::builtins::math::set_rng_state(ck.0);
    for _ in ck.1..st.plan[k0 + f].off as usize {
        crate::builtins::math::random();
    }
    // f runs as usual; past a few of those the rest is planned again
    // (something changed many monsters since the plan)
    st.plan[k0 + f].kind = K_X;
    st.plan[k0 + f].reach = false;
    st.fails += 1;
    if st.fails > 8 {
        st.fails = 0;
        st.pvalid = false;
    }
    if stats_on() {
        STATS.undone += 1;
    }
    if crate::log::env_flag!("GCCS_PAR_WHY") {
        eprintln!("[par] monster {} of a batch put back", f);
    }
    f
}
