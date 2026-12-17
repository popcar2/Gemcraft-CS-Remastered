//! Runtime view of the game's ABC: names, classes, scripts and methods.

use rustc_hash::FxHashMap;
use swf::avm2::types::{AbcFile, DefaultValue, Multiname, Namespace, Trait, TraitKind};

use crate::builtins::{make_class_object, vector::vector_class};
use crate::conv::RF;
use crate::errors::{throw_error, ErrKind};
use crate::gc::{Marker, Str, Val};
use crate::object::*;
use crate::props;
use crate::vm::vm;

pub struct ScriptRt {
    pub global: *mut Obj,
    pub init: u32,
    pub state: u8, // 0 not run, 1 running, 2 done
}

pub struct AbcRt {
    pub abc: AbcFile,
    pub string_vals: Vec<Val>,
    pub ns: Vec<NsId>,
    pub mns: Vec<Mn>,
    pub methods: Vec<Func>,
    pub classes: Vec<*mut ClassRt>,
    pub scripts: Vec<ScriptRt>,
    pub defs: FxHashMap<*mut Str, Vec<(NsId, u32)>>,
    pub types: Vec<Option<*mut ClassRt>>,
    pub activations: FxHashMap<u32, *mut ClassRt>,
    pub catches: FxHashMap<(u32, u32), *mut ClassRt>,
}

#[inline(always)]
pub fn abc() -> &'static mut AbcRt {
    unsafe { &mut *(vm().abc.as_deref_mut().unwrap_unchecked() as *mut AbcRt) }
}

impl AbcRt {
    pub fn trace(&self, m: &mut Marker) {
        for v in &self.string_vals {
            m.val(*v);
        }
        for s in &self.scripts {
            m.obj(s.global);
        }
    }

    pub fn qname(&self, mn: u32) -> (*mut Str, NsId) {
        let m = &self.mns[mn as usize];
        let ns = match &m.ns {
            NsSpec::One(n) => *n,
            NsSpec::Set(s) => s.first().copied().unwrap_or(NS_PUBLIC),
        };
        (m.name, ns)
    }

    /// Coercion kind of a type multiname (must agree with the code generator).
    pub fn type_kind(&self, mn: u32) -> u8 {
        if mn == 0 {
            return abi::K_ANY;
        }
        let m = &self.mns[mn as usize];
        if !m.ns.contains(NS_PUBLIC) || m.name.is_null() || m.type_base != 0 {
            return abi::K_OBJECT;
        }
        let n = unsafe { (*m.name).to_string_lossy() };
        match n.as_str() {
            "int" => abi::K_INT,
            "uint" => abi::K_UINT,
            "Number" => abi::K_NUMBER,
            "Boolean" => abi::K_BOOLEAN,
            "String" => abi::K_STRING,
            _ => abi::K_OBJECT,
        }
    }
}

fn utf16_of(bytes: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(bytes).encode_utf16().collect()
}

/// Build the runtime tables. `code` maps method index -> compiled entry point.
pub fn load(abc: AbcFile, code: Vec<Option<CompiledFn>>) -> Box<AbcRt> {
    let vm_ = vm();
    let pool = &abc.constant_pool;

    let mut strings = vec![vm_.names.empty];
    for s in &pool.strings {
        let u = utf16_of(s);
        strings.push(vm_.intern16(&u));
    }
    let string_vals = strings.iter().map(|&s| Val::str(s)).collect();

    let mut ns = vec![NS_PUBLIC];
    for n in &pool.namespaces {
        let (class, s) = match n {
            Namespace::Namespace(s) | Namespace::Package(s) | Namespace::Explicit(s) => (NsClass::Public, s),
            Namespace::PackageInternal(s) => (NsClass::Internal, s),
            Namespace::Protected(s) => (NsClass::Protected, s),
            Namespace::StaticProtected(s) => (NsClass::StaticProtected, s),
            Namespace::Private(s) => (NsClass::Private, s),
        };
        ns.push(vm_.ns_id(class, strings[s.0 as usize]));
    }
    let nsset = |i: u32| -> NsSpec {
        let set: Vec<NsId> = pool.namespace_sets[i as usize - 1].iter().map(|n| ns[n.0 as usize]).collect();
        if set.len() == 1 {
            NsSpec::One(set[0])
        } else {
            NsSpec::Set(set.into_boxed_slice())
        }
    };
    let name_of = |i: u32| if i == 0 { std::ptr::null_mut() } else { strings[i as usize] };

    let mut mns = vec![Mn { name: std::ptr::null_mut(), ns: NsSpec::One(NS_PUBLIC), type_base: 0, type_param: 0 }];
    for m in &pool.multinames {
        let mn = match m {
            Multiname::QName { namespace, name } | Multiname::QNameA { namespace, name } => {
                Mn { name: name_of(name.0), ns: NsSpec::One(ns[namespace.0 as usize]), type_base: 0, type_param: 0 }
            }
            Multiname::RTQName { name } | Multiname::RTQNameA { name } => {
                Mn { name: name_of(name.0), ns: NsSpec::One(NS_PUBLIC), type_base: 0, type_param: 0 }
            }
            Multiname::RTQNameL | Multiname::RTQNameLA => {
                Mn { name: std::ptr::null_mut(), ns: NsSpec::One(NS_PUBLIC), type_base: 0, type_param: 0 }
            }
            Multiname::Multiname { namespace_set, name } | Multiname::MultinameA { namespace_set, name } => {
                Mn { name: name_of(name.0), ns: nsset(namespace_set.0), type_base: 0, type_param: 0 }
            }
            Multiname::MultinameL { namespace_set } | Multiname::MultinameLA { namespace_set } => {
                Mn { name: std::ptr::null_mut(), ns: nsset(namespace_set.0), type_base: 0, type_param: 0 }
            }
            Multiname::TypeName { base_type, parameters } => Mn {
                name: std::ptr::null_mut(),
                ns: NsSpec::One(NS_PUBLIC),
                type_base: base_type.0,
                type_param: parameters.first().map(|p| p.0).unwrap_or(0),
            },
        };
        mns.push(mn);
    }

    let methods = (0..abc.methods.len())
        .map(|i| match code.get(i).copied().flatten() {
            Some(f) => Func::Compiled(f, i as u32),
            None => Func::Abstract(i as u32),
        })
        .collect();
    let nclasses = abc.classes.len();
    let ntypes = mns.len();
    let mut rt = Box::new(AbcRt {
        abc,
        string_vals,
        ns,
        mns,
        methods,
        classes: vec![std::ptr::null_mut(); nclasses],
        scripts: vec![],
        defs: FxHashMap::default(),
        types: vec![None; ntypes],
        activations: FxHashMap::default(),
        catches: FxHashMap::default(),
    });
    // TypeName bases resolve to their base's name for lookups
    for i in 0..rt.mns.len() {
        if rt.mns[i].type_base != 0 {
            let b = rt.mns[rt.mns[i].type_base as usize].clone();
            rt.mns[i].name = b.name;
            rt.mns[i].ns = b.ns;
        }
    }
    rt
}

/// Create script globals and the definition index. Call after `vm().abc` is set.
pub fn init_scripts() {
    let a = abc();
    for (si, s) in a.abc.scripts.iter().enumerate() {
        let vm_ = vm();
        let name = vm_.intern(&format!("global${}", si));
        let c = Box::into_raw(Box::new(ClassRt::new(name, format!("global${}", si), NS_PUBLIC, std::ptr::null_mut())));
        unsafe { (*c).sealed = false };
        vm_.all_classes.push(c);
        let g = vm_.alloc(c, ObjKind::Global);
        let scope = vm_.new_scope(Val::obj(g), std::ptr::null_mut(), false);
        apply_traits(&s.traits, unsafe { &mut (*c).itraits }, scope, 0);
        fit_slots(g, unsafe { &(*c).itraits });
        for t in &s.traits {
            let (n, ns) = a.qname(t.name.0);
            a.defs.entry(n).or_default().push((ns, si as u32));
        }
        a.scripts.push(ScriptRt { global: g, init: s.init_method.0, state: 0 });
    }
}

pub fn fit_slots(o: *mut Obj, t: &Traits) {
    unsafe {
        let mut s = std::mem::take(&mut (*o).slots).into_vec();
        let n = t.slot_defaults.len();
        if s.len() < n {
            s.extend_from_slice(&t.slot_defaults[s.len()..]);
        }
        (*o).slots = s.into_boxed_slice();
    }
}

pub fn run_script(si: usize) -> RF<()> {
    let a = abc();
    if a.scripts[si].state != 0 {
        return Ok(());
    }
    a.scripts[si].state = 1;
    let g = Val::obj(a.scripts[si].global);
    let m = MethodRef { f: a.methods[a.scripts[si].init as usize], scope: std::ptr::null_mut() };
    let r = props::call_method(&m, g, &[]);
    abc().scripts[si].state = 2;
    r.map(|_| ())
}

/// The global object of the script defining `name`, running its initializer first.
pub fn find_script_owner(name: *mut Str, ns: &NsSpec) -> RF<Option<Val>> {
    let a = match vm().abc.as_deref_mut() {
        Some(a) => a as *mut AbcRt,
        None => return Ok(None),
    };
    let a = unsafe { &mut *a };
    let si = match a.defs.get(&name).and_then(|d| d.iter().find(|(n, _)| ns.contains(*n))) {
        Some((_, si)) => *si as usize,
        None => return Ok(None),
    };
    run_script(si)?;
    Ok(Some(Val::obj(a.scripts[si].global)))
}

// ------------------------------------------------------------------ traits

fn default_for(a: &AbcRt, kind: u8, value: &Option<DefaultValue>) -> Val {
    let pool = &a.abc.constant_pool;
    let v = match value {
        Some(DefaultValue::Int(i)) => Val::int(pool.ints[i.0 as usize - 1]),
        Some(DefaultValue::Uint(i)) => Val::uint(pool.uints[i.0 as usize - 1]),
        Some(DefaultValue::Double(i)) => Val::num(pool.doubles[i.0 as usize - 1]),
        Some(DefaultValue::String(s)) => a.string_vals[s.0 as usize],
        Some(DefaultValue::True) => Val::TRUE,
        Some(DefaultValue::False) => Val::FALSE,
        Some(DefaultValue::Null) => Val::NULL,
        Some(DefaultValue::Undefined) => Val::UNDEF,
        Some(_) => Val::NULL,
        None => match kind {
            abi::K_INT | abi::K_UINT => Val::int(0),
            abi::K_NUMBER => Val::NAN,
            abi::K_BOOLEAN => Val::FALSE,
            abi::K_ANY => Val::UNDEF,
            _ => Val::NULL,
        },
    };
    crate::conv::coerce_kind(v, kind).unwrap_or(v)
}

fn same_method(a: &Option<MethodRef>, b: &Option<MethodRef>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => same_func(&x.f, &y.f),
        _ => false,
    }
}

fn same_func(a: &Func, b: &Func) -> bool {
    match (a, b) {
        (Func::Compiled(_, x), Func::Compiled(_, y)) | (Func::Abstract(x), Func::Abstract(y)) => x == y,
        (Func::Native(f, _), Func::Native(g, _)) => *f as usize == *g as usize,
        _ => false,
    }
}

fn same_binding(a: &Binding, b: &Binding) -> bool {
    match (a, b) {
        (Binding::Method(x), Binding::Method(y)) => same_func(&x.f, &y.f),
        (Binding::Accessor { get: g1, set: s1 }, Binding::Accessor { get: g2, set: s2 }) => {
            same_method(g1, g2) && same_method(s1, s2)
        }
        _ => false,
    }
}

/// Bind `b` at (name, ns); every alias of the binding it replaces (protected
/// and interface namespaces) is updated too, like a shared dispatch slot.
fn override_binding(t: &mut Traits, name: *mut Str, ns: NsId, b: Binding) {
    let old = t.find_ns(name, ns).copied();
    if let (Some(old), Some(entries)) = (old, t.by_name.get_mut(&name)) {
        for (_, e) in entries.iter_mut() {
            if same_binding(e, &old) {
                *e = b;
            }
        }
    }
    t.set(name, ns, b);
}

/// abi::HOT_SLOTS: lay the slots of class `name` out in that order (as
/// codegen Classes::hot_first does, which the slot sums check).
fn hot_first(t: &mut Traits, name: &str) {
    let n = t.slot_count();
    let mut names: Vec<Option<String>> = vec![None; n];
    for (k, v) in &t.by_name {
        for (_, b) in v {
            if let Binding::Slot { idx, .. } = b {
                names[*idx as usize].get_or_insert_with(|| unsafe { (**k).to_string_lossy() });
            }
        }
    }
    let refs: Vec<Option<&str>> = names.iter().map(|x| x.as_deref()).collect();
    let Some(at) = abi::slot_order(name, &refs) else { return };
    let (mut d, mut kinds) = (vec![Val::UNDEF; n], vec![0; n]);
    for i in 0..n {
        d[at[i] as usize] = t.slot_defaults[i];
        kinds[at[i] as usize] = t.slot_kinds[i];
    }
    t.slot_defaults = d;
    t.slot_kinds = kinds;
    for v in t.by_name.values_mut() {
        for (_, b) in v.iter_mut() {
            if let Binding::Slot { idx, .. } = b {
                *idx = at[*idx as usize];
            }
        }
    }
    t.perm = at;
}

/// Apply ABC traits. `base_slots`: slots inherited from the superclass.
pub fn apply_traits(traits: &[Trait], t: &mut Traits, scope: *mut Obj, base_slots: usize) {
    let a = abc();
    // explicit slot ids first, then automatic ones
    let mut pending_auto = vec![];
    for (k, tr) in traits.iter().enumerate() {
        let (name, ns) = a.qname(tr.name.0);
        match &tr.kind {
            TraitKind::Slot { slot_id, type_name, value } | TraitKind::Const { slot_id, type_name, value } => {
                let kind = a.type_kind(type_name.0);
                let cnst = matches!(tr.kind, TraitKind::Const { .. });
                let d = default_for(a, kind, value);
                let want = *slot_id as usize;
                if want > base_slots && (want - 1 >= t.slot_defaults.len() || t.slot_kinds[want - 1] == u8::MAX) {
                    let idx = want - 1;
                    if t.slot_defaults.len() <= idx {
                        t.slot_defaults.resize(idx + 1, Val::UNDEF);
                        t.slot_kinds.resize(idx + 1, u8::MAX);
                    }
                    t.slot_defaults[idx] = d;
                    t.slot_kinds[idx] = kind;
                    t.set(name, ns, Binding::Slot { idx: idx as u32, kind, cnst });
                } else {
                    pending_auto.push((k, name, ns, d, kind, cnst));
                }
            }
            TraitKind::Class { slot_id, .. } | TraitKind::Function { slot_id, .. } => {
                let want = *slot_id as usize;
                if want > base_slots && (want - 1 >= t.slot_defaults.len() || t.slot_kinds[want - 1] == u8::MAX) {
                    let idx = want - 1;
                    if t.slot_defaults.len() <= idx {
                        t.slot_defaults.resize(idx + 1, Val::UNDEF);
                        t.slot_kinds.resize(idx + 1, u8::MAX);
                    }
                    t.slot_defaults[idx] = Val::NULL;
                    t.slot_kinds[idx] = abi::K_ANY;
                    t.set(name, ns, Binding::Slot { idx: idx as u32, kind: abi::K_ANY, cnst: true });
                } else {
                    pending_auto.push((k, name, ns, Val::NULL, abi::K_ANY, true));
                }
            }
            TraitKind::Method { method, .. } => {
                let m = MethodRef { f: a.methods[method.0 as usize], scope };
                override_binding(t, name, ns, Binding::Method(m));
            }
            TraitKind::Getter { method, .. } | TraitKind::Setter { method, .. } => {
                let m = MethodRef { f: a.methods[method.0 as usize], scope };
                let (mut g, mut s) = match t.find_ns(name, ns) {
                    Some(Binding::Accessor { get, set }) => (*get, *set),
                    _ => (None, None),
                };
                if matches!(tr.kind, TraitKind::Getter { .. }) {
                    g = Some(m);
                } else {
                    s = Some(m);
                }
                override_binding(t, name, ns, Binding::Accessor { get: g, set: s });
            }
        }
    }
    for (_, name, ns, d, kind, cnst) in pending_auto {
        let idx = t.add_slot(d, kind);
        t.set(name, ns, Binding::Slot { idx, kind, cnst });
    }
    // unused explicit-gap markers become plain untyped slots
    for k in t.slot_kinds.iter_mut() {
        if *k == u8::MAX {
            *k = abi::K_ANY;
        }
    }
    // function traits hold closures over the defining scope
    for tr in traits {
        if let TraitKind::Function { function, .. } = &tr.kind {
            let (name, ns) = a.qname(tr.name.0);
            if let Some(Binding::Slot { idx, .. }) = t.find_ns(name, ns).copied() {
                let m = MethodRef { f: a.methods[function.0 as usize], scope };
                t.slot_defaults[idx as usize] = Val::obj(props::make_closure(m, None));
            }
        }
    }
}

// ------------------------------------------------------------------ scope chains

pub fn chain(env: *mut Obj, vals: &[u64]) -> *mut Obj {
    let vm_ = vm();
    let mut p = env;
    for &v in vals {
        p = vm_.new_scope(Val(v), p, false);
    }
    p
}

// ------------------------------------------------------------------ classes

pub fn new_class(ci: u32, base: Val, scope: *mut Obj) -> RF<Val> {
    let a = abc();
    let inst = &a.abc.instances[ci as usize];
    let cls = &a.abc.classes[ci as usize];
    let (name, ns) = a.qname(inst.name.0);
    let vm_ = vm();
    let mut sup = props::class_of_value(base);
    if sup.is_null() && !base.is_nullish() {
        return Err(throw_error(ErrKind::Verify, "Error #1103: Class cannot extend a non-class value."));
    }
    if sup.is_null() && !inst.is_interface {
        sup = vm_.core.object;
    }
    let uri = unsafe { (*vm_.ns[ns as usize].uri).to_string_lossy() };
    let nm = unsafe { (*name).to_string_lossy() };
    let full = crate::builtins::full_name(&uri, &nm);
    let mut c = ClassRt::new(name, full.clone(), ns, sup);
    c.is_interface = inst.is_interface;
    c.sealed = inst.is_sealed || inst.is_interface;
    c.abc_index = Some(ci);
    c.protected_ns = inst.protected_namespace.as_ref().map(|p| a.ns[p.0 as usize]);
    let base_slots = c.itraits.slot_count();
    if !sup.is_null() {
        // protected members of the base are also reachable through this class's protected namespace
        if let (Some(pn), Some(spn)) = (c.protected_ns, unsafe { (*sup).protected_ns }) {
            let copies: Vec<(*mut Str, Binding)> = c
                .itraits
                .by_name
                .iter()
                .flat_map(|(n, v)| v.iter().filter(|(x, _)| *x == spn).map(move |(_, b)| (*n, *b)))
                .collect();
            for (n, b) in copies {
                c.itraits.set(n, pn, b);
            }
        }
    }
    for i in &inst.interfaces {
        let ic = resolve_class(i.0)?;
        if !ic.is_null() {
            let mut all = vec![ic];
            all.extend(unsafe { (*ic).interfaces.iter().copied() });
            for x in all {
                if !c.interfaces.contains(&x) {
                    c.interfaces.push(x);
                }
            }
        }
    }
    let c = Box::into_raw(Box::new(c));
    vm_.all_classes.push(c);
    vm_.classes_by_name.insert(full, c);
    a.classes[ci as usize] = c;
    make_class_object(c);
    let cobj = unsafe { (*c).class_obj };
    let class_scope = vm_.new_scope(Val::obj(cobj), scope, false);
    unsafe {
        (*c).scope = class_scope;
        apply_traits(&cls.traits, &mut (*c).ctraits, class_scope, 0);
        fit_slots(cobj, &(*c).ctraits);
        apply_traits(&inst.traits, &mut (*c).itraits, class_scope, base_slots);
        if base_slots == 0 {
            hot_first(&mut (*c).itraits, &nm);
        }
        (*c).iinit = Some(MethodRef { f: a.methods[inst.init_method.0 as usize], scope: class_scope });
        // interface methods are reachable through the interface's namespace
        let ifaces = (*c).interfaces.clone();
        for ic in ifaces {
            let names: Vec<(*mut Str, NsId)> =
                (*ic).itraits.by_name.iter().flat_map(|(n, v)| v.iter().map(move |(x, _)| (*n, *x))).collect();
            for (n, ins) in names {
                if let Some(b) = (*c).itraits.find_ns(n, NS_PUBLIC).copied() {
                    (*c).itraits.set(n, ins, b);
                }
            }
        }
    }
    // what translated code relies on, from here on
    let sums = unsafe { (slot_sum(&(*c).itraits), slot_sum(&(*c).ctraits)) };
    let want = vm_.slot_sums.get(ci as usize).copied().unwrap_or((0, 0));
    if (want.0 != 0 && want.0 != sums.0) || want.1 != sums.1 {
        eprintln!("error: class {} has other fields than the translated code expects", unsafe { &(*c).full_name });
        std::process::exit(1);
    }
    vm_.class_info[ci as usize] =
        crate::vm::ClassInfo { class: c as u64, obj: Val::obj(cobj).0, lex: abi::EXC, scope: class_scope as u64 };
    // static initializer
    let cinit = MethodRef { f: a.methods[cls.init_method.0 as usize], scope: class_scope };
    props::call_method(&cinit, Val::obj(cobj), &[])?;
    Ok(Val::obj(cobj))
}

/// The sum of a class's slots (see abi::slot_sum).
fn slot_sum(t: &Traits) -> u64 {
    let mut s = abi::kinds_sum(&t.slot_kinds);
    for (n, v) in &t.by_name {
        for (_, b) in v {
            if let Binding::Slot { idx, kind, cnst } = b {
                s = s.wrapping_add(abi::slot_sum(&unsafe { (**n).to_string_lossy() }, *idx, *kind, *cnst));
            }
        }
    }
    s
}

/// Class named by a type multiname (null for `*`).
pub fn resolve_class(mn: u32) -> RF<*mut ClassRt> {
    if mn == 0 {
        return Ok(std::ptr::null_mut());
    }
    let a = abc();
    if let Some(c) = a.types[mn as usize] {
        return Ok(c);
    }
    let m = a.mns[mn as usize].clone();
    let c = if m.type_base != 0 {
        let p = resolve_class(m.type_param)?;
        vector_class(p)
    } else {
        if m.name.is_null() {
            return Ok(std::ptr::null_mut());
        }
        let mut v = props::get_global(m.name, &m.ns)?;
        if v.is_none() && crate::builtins::stub::try_stub(m.name, &m.ns) {
            v = props::get_global(m.name, &m.ns)?;
        }
        match v {
            Some(v) => props::class_of_value(v),
            None => {
                return Err(throw_error(
                    ErrKind::Reference,
                    &format!("Error #1065: Variable {} is not defined.", m.name_str()),
                ))
            }
        }
    };
    if !c.is_null() {
        a.types[mn as usize] = Some(c);
    }
    Ok(c)
}

// ------------------------------------------------------------------ activations

pub fn activation_class(method: u32) -> *mut ClassRt {
    let a = abc();
    if let Some(&c) = a.activations.get(&method) {
        return c;
    }
    let vm_ = vm();
    let name = vm_.intern("activation");
    let c = Box::into_raw(Box::new(ClassRt::new(name, "activation".into(), NS_PUBLIC, std::ptr::null_mut())));
    vm_.all_classes.push(c);
    if let Some(b) = a.abc.methods[method as usize].body {
        let traits = a.abc.method_bodies[b.0 as usize].traits.clone();
        apply_traits(&traits, unsafe { &mut (*c).itraits }, std::ptr::null_mut(), 0);
    }
    a.activations.insert(method, c);
    c
}

pub fn catch_class(method: u32, exc: u32) -> *mut ClassRt {
    let a = abc();
    if let Some(&c) = a.catches.get(&(method, exc)) {
        return c;
    }
    let vm_ = vm();
    let name = vm_.intern("catch");
    let mut c = ClassRt::new(name, "catch".into(), NS_PUBLIC, std::ptr::null_mut());
    if let Some(b) = a.abc.methods[method as usize].body {
        let e = &a.abc.method_bodies[b.0 as usize].exceptions[exc as usize];
        if e.variable_name.0 != 0 {
            let (n, ns) = a.qname(e.variable_name.0);
            let idx = c.itraits.add_slot(Val::UNDEF, abi::K_ANY);
            c.itraits.set(n, ns, Binding::Slot { idx, kind: abi::K_ANY, cnst: false });
        }
    }
    let c = Box::into_raw(Box::new(c));
    vm_.all_classes.push(c);
    a.catches.insert((method, exc), c);
    c
}

/// GCCS_PERF_MAP: list the translated methods for `perf` (Linux: it reads
/// /tmp/perf-PID.map), so that a profile names them.
pub fn perf_map(a: &AbcRt, code_end: u64) {
    if std::env::var_os("GCCS_PERF_MAP").is_none() {
        return;
    }
    let mut names = vec![String::new(); a.methods.len()];
    let name = |m: u32| a.mns[m as usize].name_str();
    for (inst, cls) in a.abc.instances.iter().zip(&a.abc.classes) {
        let owner = name(inst.name.0);
        names[inst.init_method.0 as usize] = format!("{owner}::{owner}");
        names[cls.init_method.0 as usize] = format!("{owner}$::init");
        for (t, sep) in inst.traits.iter().map(|t| (t, "::")).chain(cls.traits.iter().map(|t| (t, "$::"))) {
            if let TraitKind::Method { method, .. } | TraitKind::Getter { method, .. } | TraitKind::Setter { method, .. } = &t.kind {
                names[method.0 as usize] = format!("{owner}{sep}{}", name(t.name.0));
            }
        }
    }
    // the translated code of every method, also of those fast.rs replaced
    // (the replacements are named by the binary's own symbols)
    let mut at: Vec<(u64, usize)> = match crate::loader::TRANSLATED.get() {
        Some(t) => t.iter().enumerate().filter(|(_, &f)| f != 0).map(|(i, &f)| (f, i)).collect(),
        None => a.methods.iter().enumerate().filter_map(|(i, m)| if let Func::Compiled(f, _) = m { Some((*f as usize as u64, i)) } else { None }).collect(),
    };
    at.sort();
    let mut out = String::new();
    for (k, &(p, i)) in at.iter().enumerate() {
        let end = at.get(k + 1).map_or(code_end, |n| n.0);
        out += &format!("{p:x} {:x} as3:{}#{i}\n", end - p, names[i]);
    }
    let _ = std::fs::write(format!("/tmp/perf-{}.map", std::process::id()), out);
    // the code itself, to disassemble at the addresses a profile names
    // (file name holds the first address, in hex)
    if let (Some(&(start, _)), Some(&(last, _))) = (at.first(), at.last()) {
        let end = code_end.min(last + 0x10000);
        if end > start {
            let bytes = unsafe { std::slice::from_raw_parts(start as usize as *const u8, (end - start) as usize) };
            let _ = std::fs::write(format!("/tmp/perf-{}.code-{start:x}", std::process::id()), bytes);
        }
    }
}
