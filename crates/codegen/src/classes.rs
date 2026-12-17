//! What the game's classes look like, known before the game runs: which
//! slot each field gets, which method a name means, what a name in a
//! method refers to. It follows the runtime's rules (abcrt::apply_traits,
//! props::find_property); the runtime checks the slots of every class it
//! makes against the sums computed here (`slot_sum`).

use std::collections::HashMap;

use swf::avm2::types::{AbcFile, Multiname, Namespace, Trait, TraitKind};

/// Names and namespaces numbered by content (pools may repeat strings).
type Name = u32;
type Ns = u32;
const PUBLIC: Ns = 0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Field {
    pub slot: u32,
    pub kind: u8,
    pub cnst: bool,
    /// the class its declared type names, if it is one of the game's
    pub class: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Member {
    Slot(Field),
    /// method index, and the class that declares it
    Method(u32, u32),
    Accessor { get: Option<u32>, set: Option<u32> },
    /// a class or function in a slot: left to the runtime
    Other(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Found {
    Yes(Member),
    No,
    /// a built-in base class may have it
    Unsure,
}

#[derive(Clone, Default)]
struct Traits {
    by_name: HashMap<Name, Vec<(Ns, Member)>>,
    kinds: Vec<u8>,
}

impl Traits {
    fn find_ns(&self, n: Name, ns: Ns) -> Option<Member> {
        self.by_name.get(&n)?.iter().find(|e| e.0 == ns).map(|e| e.1)
    }
    fn set(&mut self, n: Name, ns: Ns, m: Member) {
        let v = self.by_name.entry(n).or_default();
        match v.iter_mut().find(|e| e.0 == ns) {
            Some(e) => e.1 = m,
            None => v.push((ns, m)),
        }
    }
    fn override_with(&mut self, n: Name, ns: Ns, m: Member) {
        if let Some(old) = self.find_ns(n, ns).filter(|o| !matches!(o, Member::Slot(_) | Member::Other(_))) {
            for e in self.by_name.get_mut(&n).unwrap() {
                if e.1 == old {
                    e.1 = m;
                }
            }
        }
        self.set(n, ns, m);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Base {
    /// the game's own classes down to Object
    Object,
    /// a built-in class without slots
    Native,
    /// a built-in class the translator knows nothing about
    Unknown,
}

struct Class {
    sup: Option<u32>,
    base: Base,
    /// what implements it is not listed in `below`
    interface: bool,
    inst: Traits,
    stat: Traits,
    /// every class that extends this one
    below: Vec<u32>,
}

/// Where a name used in a class's method leads.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lex {
    /// a member of `this`
    This(Member),
    /// a static member of this class
    Static(u32, Member),
    /// one of the game's classes
    Class(u32),
    Math,
    Number,
    /// a built-in function or conversion (the name is in GLOBALS)
    Global,
    Unknown,
}

/// Built-in functions called by name that are translated in place.
pub const GLOBALS: &[&str] = &["isNaN", "int", "uint", "Number", "Boolean"];

/// Members of Object.
const OBJECT: &[&str] = &[
    "constructor", "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "prototype", "setPropertyIsEnumerable", "toLocaleString", "toString", "valueOf",
];

/// Built-in classes without slots of their own or inherited.
const SLOTLESS: &[&str] = &[
    "flash.display::Bitmap", "flash.display::BitmapData", "flash.display::DisplayObject", "flash.display::DisplayObjectContainer",
    "flash.display::InteractiveObject", "flash.display::MovieClip", "flash.display::Shape", "flash.display::SimpleButton",
    "flash.display::Sprite", "flash.events::Event", "flash.events::EventDispatcher", "flash.media::Sound", "flash.text::Font",
    "flash.text::TextField", "flash.utils::ByteArray",
];

pub struct Classes {
    names: HashMap<Vec<u8>, Name>,
    /// pool string index -> name
    name_of: Vec<Name>,
    /// pool namespace index -> number
    ns_of: Vec<Ns>,
    /// script-level definitions: class index if it is a class
    defs: HashMap<Name, Vec<(Ns, Option<u32>)>>,
    /// the AS3 namespace
    as3: Option<Ns>,
    classes: Vec<Class>,
}

/// A multiname with a fixed name.
pub struct Mn {
    name: Name,
    ns: Vec<Ns>,
}

impl Classes {
    pub fn new(abc: &AbcFile, kind_of: &dyn Fn(u32) -> u8) -> Classes {
        let pool = &abc.constant_pool;
        let mut names: HashMap<Vec<u8>, Name> = HashMap::new();
        names.insert(Vec::new(), 0);
        let mut name_of = vec![0];
        for s in &pool.strings {
            let n = names.len() as Name;
            name_of.push(*names.entry(s.to_vec()).or_insert(n));
        }
        // namespace 0 is the public one
        let mut spaces: HashMap<(u8, Name), Ns> = HashMap::new();
        spaces.insert((0, 0), PUBLIC);
        let mut next = 1;
        let mut ns_of = vec![PUBLIC];
        for n in &pool.namespaces {
            let (class, s) = match n {
                Namespace::Namespace(s) | Namespace::Package(s) | Namespace::Explicit(s) => (0, s),
                Namespace::PackageInternal(s) => (1, s),
                Namespace::Protected(s) => (2, s),
                Namespace::StaticProtected(s) => (3, s),
                Namespace::Private(_) => {
                    ns_of.push(next);
                    next += 1;
                    continue;
                }
            };
            let id = *spaces.entry((class, name_of[s.0 as usize])).or_insert(next);
            if id == next {
                next += 1;
            }
            ns_of.push(id);
        }
        let as3 = names.get(&b"http://adobe.com/AS3/2006/builtin"[..]).and_then(|n| spaces.get(&(0, *n))).copied();
        let mut c = Classes { names, name_of, ns_of, defs: HashMap::new(), as3, classes: Vec::new() };
        for s in &abc.scripts {
            for t in &s.traits {
                let (n, ns) = c.qname(abc, t.name.0);
                let class = if let TraitKind::Class { class, .. } = &t.kind { Some(class.0) } else { None };
                c.defs.entry(n).or_default().push((ns, class));
            }
        }
        let n = abc.instances.len();
        let mut made: Vec<Option<Class>> = (0..n).map(|_| None).collect();
        for ci in 0..n as u32 {
            c.make(abc, kind_of, ci, &mut made, 0);
        }
        c.classes = made.into_iter().map(|c| c.unwrap()).collect();
        for ci in 0..n as u32 {
            let mut s = c.classes[ci as usize].sup;
            while let Some(p) = s {
                c.classes[p as usize].below.push(ci);
                s = c.classes[p as usize].sup;
            }
        }
        c
    }

    fn make(&self, abc: &AbcFile, kind_of: &dyn Fn(u32) -> u8, ci: u32, made: &mut Vec<Option<Class>>, depth: u32) {
        if made[ci as usize].is_some() {
            return;
        }
        let (inst, cls) = (&abc.instances[ci as usize], &abc.classes[ci as usize]);
        // (a class that extends itself would be refused by the runtime)
        let sup = self.class_named(abc, inst.super_name.0).filter(|&s| s != ci && depth < 64);
        if let Some(s) = sup {
            self.make(abc, kind_of, s, made, depth + 1);
        }
        let (mut it, base) = match sup.and_then(|s| made[s as usize].as_ref().map(|c| (s, c))) {
            Some((s, c)) => {
                let mut t = c.inst.clone();
                // protected members are also reachable through this class's
                // own protected namespace
                let prot = |i: u32| abc.instances[i as usize].protected_namespace.as_ref().map(|n| self.ns_of[n.0 as usize]);
                if let (Some(to), Some(from)) = (prot(ci), prot(s)) {
                    let copies: Vec<(Name, Member)> =
                        t.by_name.iter().flat_map(|(n, v)| v.iter().filter(|e| e.0 == from).map(move |e| (*n, e.1))).collect();
                    for (n, m) in copies {
                        t.set(n, to, m);
                    }
                }
                (t, c.base)
            }
            None => {
                let full = self.full_name(abc, inst.super_name.0);
                let base = match full.as_deref() {
                    None if inst.is_interface => Base::Object,
                    Some("Object") => Base::Object,
                    Some(f) if SLOTLESS.contains(&f) => Base::Native,
                    _ => Base::Unknown,
                };
                (Traits::default(), base)
            }
        };
        let inherited = it.kinds.len();
        self.apply(abc, kind_of, &inst.traits, &mut it, inherited, ci);
        if inherited == 0 {
            self.hot_first(abc, ci, &mut it);
        }
        let mut st = Traits::default();
        self.apply(abc, kind_of, &cls.traits, &mut st, 0, ci);
        made[ci as usize] = Some(Class { sup, base, interface: inst.is_interface, inst: it, stat: st, below: Vec::new() });
    }

    /// As abcrt::hot_first: abi::HOT_SLOTS.
    fn hot_first(&self, abc: &AbcFile, ci: u32, t: &mut Traits) {
        let text: HashMap<Name, String> = self.names.iter().map(|(k, v)| (*v, String::from_utf8_lossy(k).into_owned())).collect();
        let mut names: Vec<Option<&str>> = vec![None; t.kinds.len()];
        for (n, v) in &t.by_name {
            for (_, m) in v {
                if let Member::Slot(Field { slot, .. }) | Member::Other(slot) = m {
                    names[*slot as usize].get_or_insert(text[n].as_str());
                }
            }
        }
        let Some(name) = self.mn(abc, abc.instances[ci as usize].name.0) else { return };
        let Some(at) = abi::slot_order(&text[&name.name], &names) else { return };
        let mut kinds = vec![0; t.kinds.len()];
        for (i, k) in t.kinds.iter().enumerate() {
            kinds[at[i] as usize] = *k;
        }
        t.kinds = kinds;
        for v in t.by_name.values_mut() {
            for (_, m) in v.iter_mut() {
                match m {
                    Member::Slot(f) => f.slot = at[f.slot as usize],
                    Member::Other(slot) => *slot = at[*slot as usize],
                    _ => {}
                }
            }
        }
    }

    /// As abcrt::apply_traits.
    fn apply(&self, abc: &AbcFile, kind_of: &dyn Fn(u32) -> u8, traits: &[Trait], t: &mut Traits, base_slots: usize, ci: u32) {
        let mut auto = vec![];
        for tr in traits {
            let (name, ns) = self.qname(abc, tr.name.0);
            let (slot_id, kind, cnst, class, func) = match &tr.kind {
                TraitKind::Slot { slot_id, type_name, .. } => (*slot_id, kind_of(type_name.0), false, self.class_named(abc, type_name.0), false),
                TraitKind::Const { slot_id, type_name, .. } => (*slot_id, kind_of(type_name.0), true, self.class_named(abc, type_name.0), false),
                TraitKind::Class { slot_id, .. } | TraitKind::Function { slot_id, .. } => (*slot_id, abi::K_ANY, true, None, true),
                TraitKind::Method { method, .. } => {
                    t.override_with(name, ns, Member::Method(method.0, ci));
                    continue;
                }
                TraitKind::Getter { method, .. } | TraitKind::Setter { method, .. } => {
                    let (mut get, mut set) = match t.find_ns(name, ns) {
                        Some(Member::Accessor { get, set }) => (get, set),
                        _ => (None, None),
                    };
                    *(if matches!(tr.kind, TraitKind::Getter { .. }) { &mut get } else { &mut set }) = Some(method.0);
                    t.override_with(name, ns, Member::Accessor { get, set });
                    continue;
                }
            };
            let member = |slot: usize| if func { Member::Other(slot as u32) } else { Member::Slot(Field { slot: slot as u32, kind, cnst, class }) };
            let want = slot_id as usize;
            if want > base_slots && (want > t.kinds.len() || t.kinds[want - 1] == u8::MAX) {
                if t.kinds.len() < want {
                    t.kinds.resize(want, u8::MAX);
                }
                t.kinds[want - 1] = kind;
                t.set(name, ns, member(want - 1));
            } else {
                auto.push((name, ns, kind, cnst, class, func));
            }
        }
        for (name, ns, kind, cnst, class, func) in auto {
            let slot = t.kinds.len() as u32;
            t.kinds.push(kind);
            t.set(name, ns, if func { Member::Other(slot) } else { Member::Slot(Field { slot, kind, cnst, class }) });
        }
        for k in t.kinds.iter_mut() {
            if *k == u8::MAX {
                *k = abi::K_ANY;
            }
        }
    }

    fn qname(&self, abc: &AbcFile, mn: u32) -> (Name, Ns) {
        match self.mn(abc, mn) {
            Some(m) => (m.name, m.ns.first().copied().unwrap_or(PUBLIC)),
            None => (0, PUBLIC),
        }
    }

    /// The multiname, if its name and namespaces are fixed.
    pub fn mn(&self, abc: &AbcFile, mn: u32) -> Option<Mn> {
        let pool = &abc.constant_pool;
        match pool.multinames.get((mn as usize).wrapping_sub(1))? {
            Multiname::QName { namespace, name } if name.0 != 0 => {
                Some(Mn { name: self.name_of[name.0 as usize], ns: vec![self.ns_of[namespace.0 as usize]] })
            }
            Multiname::Multiname { namespace_set, name } if name.0 != 0 => Some(Mn {
                name: self.name_of[name.0 as usize],
                ns: pool.namespace_sets.get((namespace_set.0 as usize).wrapping_sub(1))?.iter().map(|n| self.ns_of[n.0 as usize]).collect(),
            }),
            _ => None,
        }
    }

    /// "package::Name" of a multiname naming a class.
    fn full_name(&self, abc: &AbcFile, mn: u32) -> Option<String> {
        let pool = &abc.constant_pool;
        let Some(Multiname::QName { namespace, name }) = pool.multinames.get((mn as usize).wrapping_sub(1)) else { return None };
        let s = |i: u32| if i == 0 { String::new() } else { String::from_utf8_lossy(&pool.strings[i as usize - 1]).into_owned() };
        let pkg = match pool.namespaces.get((namespace.0 as usize).wrapping_sub(1)) {
            Some(Namespace::Package(p) | Namespace::Namespace(p)) => s(p.0),
            _ => return None,
        };
        Some(if pkg.is_empty() { s(name.0) } else { format!("{pkg}::{}", s(name.0)) })
    }

    /// The game's class a multiname names, if it can only be that.
    pub fn class_named(&self, abc: &AbcFile, mn: u32) -> Option<u32> {
        match self.defined(&self.mn(abc, mn)?) {
            (1, class) => class,
            _ => None,
        }
    }

    /// How many definitions fit the name, and the class one is.
    fn defined(&self, m: &Mn) -> (usize, Option<u32>) {
        let Some(d) = self.defs.get(&m.name) else { return (0, None) };
        let fit: Vec<_> = d.iter().filter(|e| m.ns.contains(&e.0)).collect();
        (fit.len(), fit.first().and_then(|e| e.1))
    }

    fn is(&self, m: &Mn, names: &[&str]) -> bool {
        names.iter().any(|n| self.names.get(n.as_bytes()) == Some(&m.name))
    }

    fn look(&self, t: &Traits, base: Base, m: &Mn) -> Found {
        // built-in members are public (or in the AS3 namespace)
        let native = base != Base::Object || self.is(m, OBJECT);
        for &ns in &m.ns {
            if let Some(x) = t.find_ns(m.name, ns) {
                return Found::Yes(x);
            }
            if native && self.is_builtin(ns) {
                return Found::Unsure;
            }
        }
        if native && m.ns.is_empty() {
            return Found::Unsure;
        }
        Found::No
    }

    fn is_builtin(&self, ns: Ns) -> bool {
        ns == PUBLIC || self.as3 == Some(ns)
    }

    /// Member `mn` of an object of class `ci`, or of a class below it, if
    /// it is the same for all of them (a method: perhaps overridden, then
    /// with false).
    pub fn member(&self, abc: &AbcFile, ci: u32, mn: u32) -> Option<(Member, bool)> {
        let m = self.mn(abc, mn)?;
        let c = &self.classes[ci as usize];
        if c.interface {
            return None;
        }
        let Found::Yes(x) = self.look(&c.inst, c.base, &m) else { return None };
        let mut only = true;
        for &b in &c.below {
            let b = &self.classes[b as usize];
            match (self.look(&b.inst, b.base, &m), x) {
                (Found::Yes(y), _) if y == x => {}
                (Found::Yes(Member::Method(..)), Member::Method(..)) => only = false,
                _ => return None,
            }
        }
        Some((x, only))
    }

    /// The methods `mn` may mean for an object of class `ci` or below.
    pub fn overrides(&self, abc: &AbcFile, ci: u32, mn: u32) -> Vec<u32> {
        let Some(m) = self.mn(abc, mn) else { return vec![] };
        let c = &self.classes[ci as usize];
        std::iter::once(&ci)
            .chain(&c.below)
            .filter_map(|&b| match self.look(&self.classes[b as usize].inst, self.classes[b as usize].base, &m) {
                Found::Yes(Member::Method(i, _)) => Some(i),
                _ => None,
            })
            .collect()
    }

    /// Static member `mn` of class `ci`.
    pub fn static_member(&self, abc: &AbcFile, ci: u32, mn: u32) -> Option<Member> {
        match self.look(&self.classes[ci as usize].stat, Base::Object, &self.mn(abc, mn)?) {
            Found::Yes(x) => Some(x),
            _ => None,
        }
    }

    /// Slot numbers of instances are known.
    pub fn slots_known(&self, ci: u32) -> bool {
        self.classes[ci as usize].base != Base::Unknown
    }

    /// No class extends it.
    pub fn is_final(&self, ci: u32) -> bool {
        self.classes[ci as usize].below.is_empty()
    }

    pub fn len(&self) -> usize {
        self.classes.len()
    }

    /// What `mn` means in a method of class `owner`, whose own scopes hold
    /// `this` (`with_this`) or the class.
    pub fn lex(&self, abc: &AbcFile, owner: u32, with_this: bool, mn: u32) -> Lex {
        let Some(m) = self.mn(abc, mn) else { return Lex::Unknown };
        if with_this {
            let c = &self.classes[owner as usize];
            match self.look(&c.inst, c.base, &m) {
                Found::Yes(_) => return self.member(abc, owner, mn).map_or(Lex::Unknown, |x| Lex::This(x.0)),
                Found::Unsure => return Lex::Unknown,
                Found::No => {
                    // a class below may have it
                    if c.below.iter().any(|&b| self.look(&self.classes[b as usize].inst, self.classes[b as usize].base, &m) != Found::No) {
                        return Lex::Unknown;
                    }
                }
            }
        }
        // the class, and the classes it extends
        let mut at = Some(owner);
        while let Some(ci) = at {
            let c = &self.classes[ci as usize];
            match self.look(&c.stat, Base::Object, &m) {
                Found::Yes(x) => return if ci == owner { Lex::Static(ci, x) } else { Lex::Unknown },
                Found::Unsure => return Lex::Unknown,
                Found::No => {}
            }
            at = c.sup;
        }
        match self.defined(&m) {
            (1, Some(ci)) => Lex::Class(ci),
            (0, _) if m.ns.contains(&PUBLIC) => match () {
                _ if self.is(&m, &["Math"]) => Lex::Math,
                _ if self.is(&m, &["Number"]) => Lex::Number,
                _ if self.is(&m, GLOBALS) => Lex::Global,
                _ => Lex::Unknown,
            },
            _ => Lex::Unknown,
        }
    }

    /// The plain public name of `mn`.
    pub fn public_name<'a>(&self, abc: &'a AbcFile, mn: u32) -> Option<&'a str> {
        let m = self.mn(abc, mn)?;
        if !m.ns.contains(&PUBLIC) {
            return None;
        }
        match abc.constant_pool.multinames.get((mn as usize).wrapping_sub(1))? {
            Multiname::QName { name, .. } | Multiname::Multiname { name, .. } => {
                std::str::from_utf8(&abc.constant_pool.strings[name.0 as usize - 1]).ok()
            }
            _ => None,
        }
    }

    /// Sums of every class's slots, of instances and of the class itself
    /// (see abi::slot_sum); 0 if not known.
    pub fn slot_sums(&self) -> Vec<(u64, u64)> {
        let text: HashMap<Name, String> = self.names.iter().map(|(k, v)| (*v, String::from_utf8_lossy(k).into_owned())).collect();
        let sum = |t: &Traits| {
            let mut s = abi::kinds_sum(&t.kinds);
            for (n, v) in &t.by_name {
                for (_, m) in v {
                    let (slot, kind, cnst) = match m {
                        Member::Slot(f) => (f.slot, f.kind, f.cnst),
                        Member::Other(slot) => (*slot, abi::K_ANY, true),
                        _ => continue,
                    };
                    s = s.wrapping_add(abi::slot_sum(&text[n], slot, kind, cnst));
                }
            }
            s
        };
        self.classes.iter().map(|c| (if c.base == Base::Unknown { 0 } else { sum(&c.inst) }, sum(&c.stat))).collect()
    }
}
