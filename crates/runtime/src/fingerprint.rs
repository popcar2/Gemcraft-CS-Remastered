//! Is a method of the game the one a hand-written version (fast.rs) was made
//! from?
//!
//! A player may run a changed gc-cs-steam.swf (a mod). A hand-written
//! version of a method that was changed would quietly undo the change, so
//! each is used only while the methods it copies are the ones it was made
//! from. They are known by a fingerprint of their code: the operations with
//! the names, numbers and strings they use, not where those stand in the
//! file's tables, and without debugging information. So it stays the same
//! when a tool rewrites the file, or changes only other methods.

use swf::avm2::read::Reader;
use swf::avm2::types::{AbcFile, Index, Method, Multiname, Namespace, Op};
use swf::extensions::ReadSwfExt;

/// FNV-1a, which gives the same number everywhere.
struct Hash(u64);

impl Hash {
    fn bytes(&mut self, b: &[u8]) {
        for &b in b {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    fn num(&mut self, n: u64) {
        self.bytes(&n.to_le_bytes());
    }
    fn text(&mut self, s: &[u8]) {
        self.num(s.len() as u64);
        self.bytes(s);
    }
}

/// An entry of a constant table (they count from 1; 0 stands for "none").
fn entry<T>(table: &[T], index: u32) -> Option<&T> {
    table.get((index as usize).checked_sub(1)?)
}

pub struct Fingerprints<'a> {
    abc: &'a AbcFile,
}

impl<'a> Fingerprints<'a> {
    pub fn new(abc: &'a AbcFile) -> Fingerprints<'a> {
        Fingerprints { abc }
    }

    /// The only method of that name (None: there is none, or several).
    pub fn find(&self, name: &str) -> Option<usize> {
        let strings = &self.abc.constant_pool.strings;
        let mut found = self.abc.methods.iter().enumerate().filter(|(_, m)| entry(strings, m.name.0).is_some_and(|s| s == name.as_bytes()));
        let (i, _) = found.next()?;
        found.next().is_none().then_some(i)
    }

    /// The fingerprint of a method's parameters and code (None: it has no
    /// code, or code that cannot be read).
    pub fn of(&self, method: usize) -> Option<u64> {
        let mut h = Hash(0xcbf2_9ce4_8422_2325);
        self.method(&mut h, method, 0)?;
        Some(h.0)
    }

    fn method(&self, h: &mut Hash, method: usize, depth: u32) -> Option<()> {
        let m: &Method = self.abc.methods.get(method)?;
        let body = self.abc.method_bodies.get(m.body?.0 as usize)?;
        self.multiname(h, m.return_type, 0);
        h.num(m.params.len() as u64);
        for p in &m.params {
            self.multiname(h, p.kind, 0);
            h.num(p.default_value.is_some() as u64);
        }
        // the operations, and which one each place in the code is (a jump to
        // debugging information goes to what follows it)
        let mut r = Reader::new(&body.code);
        let mut ops = Vec::new();
        let mut at = vec![0u64; body.code.len() + 1];
        loop {
            let from = r.pos(&body.code);
            at[from] = ops.len() as u64;
            if from == body.code.len() {
                break;
            }
            let op = r.read_op().ok()?;
            let to = r.pos(&body.code);
            if !matches!(op, Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. }) {
                ops.push((from, to, op));
            }
        }
        let place = |p: i64| usize::try_from(p).ok().and_then(|p| at.get(p)).copied().unwrap_or(u64::MAX);
        h.num(ops.len() as u64);
        for (from, to, op) in &ops {
            self.op(h, op, depth, |offset| place(*to as i64 + offset as i64), |offset| place(*from as i64 + offset as i64))?;
        }
        for e in &body.exceptions {
            for p in [e.from_offset, e.to_offset, e.target_offset] {
                h.num(place(p as i64));
            }
            self.multiname(h, e.variable_name, 0);
            self.multiname(h, e.type_name, 0);
        }
        Some(())
    }

    /// One operation (`jump`, `case`: where a jump's or a switch's offset
    /// leads).
    fn op(&self, h: &mut Hash, op: &Op, depth: u32, jump: impl Fn(i32) -> u64, case: impl Fn(i32) -> u64) -> Option<()> {
        let pool = &self.abc.constant_pool;
        // the operation's name; its operands, where they are not places in a
        // table or in the code
        let text = format!("{op:?}");
        h.text(text.split([' ', '(']).next().unwrap_or("").as_bytes());
        match op {
            Op::CallProperty { index, num_args }
            | Op::CallPropLex { index, num_args }
            | Op::CallPropVoid { index, num_args }
            | Op::CallSuper { index, num_args }
            | Op::CallSuperVoid { index, num_args }
            | Op::ConstructProp { index, num_args } => {
                self.multiname(h, *index, 0);
                h.num(*num_args as u64);
            }
            Op::AsType { type_name: index }
            | Op::Coerce { index }
            | Op::DeleteProperty { index }
            | Op::FindDef { index }
            | Op::FindProperty { index }
            | Op::FindPropStrict { index }
            | Op::GetDescendants { index }
            | Op::GetLex { index }
            | Op::GetProperty { index }
            | Op::GetSuper { index }
            | Op::InitProperty { index }
            | Op::IsType { index }
            | Op::SetProperty { index }
            | Op::SetSuper { index } => self.multiname(h, *index, 0),
            Op::PushString { value: index } | Op::Dxns { index } => h.text(entry(&pool.strings, index.0)?),
            Op::PushInt { value } => h.num(*entry(&pool.ints, value.0)? as u64),
            Op::PushUint { value } => h.num(*entry(&pool.uints, value.0)? as u64),
            Op::PushDouble { value } => h.num(entry(&pool.doubles, value.0)?.to_bits()),
            Op::PushNamespace { value } => self.namespace(h, value.0),
            Op::IfEq { offset }
            | Op::IfFalse { offset }
            | Op::IfGe { offset }
            | Op::IfGt { offset }
            | Op::IfLe { offset }
            | Op::IfLt { offset }
            | Op::IfNe { offset }
            | Op::IfNge { offset }
            | Op::IfNgt { offset }
            | Op::IfNle { offset }
            | Op::IfNlt { offset }
            | Op::IfStrictEq { offset }
            | Op::IfStrictNe { offset }
            | Op::IfTrue { offset }
            | Op::Jump { offset } => h.num(jump(*offset)),
            Op::LookupSwitch(s) => {
                h.num(case(s.default_offset));
                h.num(s.case_offsets.len() as u64);
                s.case_offsets.iter().for_each(|&o| h.num(case(o)));
            }
            // a function inside the method
            Op::NewFunction { index } if depth < 8 => self.method(h, index.0 as usize, depth + 1)?,
            _ => h.text(text.as_bytes()),
        }
        Some(())
    }

    fn string(&self, h: &mut Hash, index: Index<String>) {
        h.text(entry(&self.abc.constant_pool.strings, index.0).map_or(b"*", |s| s));
    }

    fn namespace(&self, h: &mut Hash, index: u32) {
        let Some(ns) = entry(&self.abc.constant_pool.namespaces, index) else { return h.num(0) };
        let (kind, name) = match ns {
            Namespace::Namespace(n) => (1, n),
            Namespace::Package(n) => (2, n),
            Namespace::PackageInternal(n) => (3, n),
            Namespace::Protected(n) => (4, n),
            Namespace::Explicit(n) => (5, n),
            Namespace::StaticProtected(n) => (6, n),
            Namespace::Private(n) => (7, n),
        };
        h.num(kind);
        self.string(h, *name);
    }

    fn namespaces(&self, h: &mut Hash, set: u32) {
        let set = entry(&self.abc.constant_pool.namespace_sets, set).map_or(&[][..], |s| s);
        h.num(set.len() as u64);
        set.iter().for_each(|n| self.namespace(h, n.0));
    }

    fn multiname(&self, h: &mut Hash, index: Index<Multiname>, depth: u32) {
        let Some(m) = entry(&self.abc.constant_pool.multinames, index.0) else { return h.num(0) };
        let kind = match m {
            Multiname::QName { .. } => 1,
            Multiname::QNameA { .. } => 2,
            Multiname::RTQName { .. } => 3,
            Multiname::RTQNameA { .. } => 4,
            Multiname::RTQNameL => 5,
            Multiname::RTQNameLA => 6,
            Multiname::Multiname { .. } => 7,
            Multiname::MultinameA { .. } => 8,
            Multiname::MultinameL { .. } => 9,
            Multiname::MultinameLA { .. } => 10,
            Multiname::TypeName { .. } => 11,
        };
        h.num(kind);
        match m {
            Multiname::QName { namespace, name } | Multiname::QNameA { namespace, name } => {
                self.namespace(h, namespace.0);
                self.string(h, *name);
            }
            Multiname::RTQName { name } | Multiname::RTQNameA { name } => self.string(h, *name),
            Multiname::RTQNameL | Multiname::RTQNameLA => {}
            Multiname::Multiname { namespace_set, name } | Multiname::MultinameA { namespace_set, name } => {
                self.namespaces(h, namespace_set.0);
                self.string(h, *name);
            }
            Multiname::MultinameL { namespace_set } | Multiname::MultinameLA { namespace_set } => self.namespaces(h, namespace_set.0),
            Multiname::TypeName { base_type, parameters } if depth < 8 => {
                self.multiname(h, *base_type, depth + 1);
                h.num(parameters.len() as u64);
                parameters.iter().for_each(|&p| self.multiname(h, p, depth + 1));
            }
            Multiname::TypeName { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swf::avm2::types::{ConstantPool, MethodBody, MethodFlags};

    /// A game of one method, "m", with this code and these tables.
    fn print(code: &[u8], ints: &[i32], strings: &[&str]) -> Option<u64> {
        let abc = AbcFile {
            major_version: 46,
            minor_version: 16,
            constant_pool: ConstantPool {
                ints: ints.to_vec(),
                uints: vec![],
                doubles: vec![],
                strings: strings.iter().map(|s| s.as_bytes().to_vec()).collect(),
                namespaces: vec![],
                namespace_sets: vec![],
                multinames: vec![],
            },
            methods: vec![Method { name: Index::new(1), params: vec![], return_type: Index::new(0), flags: MethodFlags::empty(), body: Some(Index::new(0)) }],
            metadata: vec![],
            instances: vec![],
            classes: vec![],
            scripts: vec![],
            method_bodies: vec![MethodBody {
                method: Index::new(0),
                max_stack: 1,
                num_locals: 1,
                init_scope_depth: 0,
                max_scope_depth: 1,
                code: code.to_vec(),
                exceptions: vec![],
                traits: vec![],
            }],
        };
        let prints = Fingerprints::new(&abc);
        assert_eq!(prints.find("m"), Some(0));
        assert_eq!(prints.find("n"), None);
        prints.of(0)
    }

    #[test]
    fn knows_the_code_not_its_place() {
        // jump over a pushint and a pop; pushstring; returnvalue
        let code = [0x10, 3, 0, 0, 0x2D, 1, 0x29, 0x2C, 2, 0x48];
        let a = print(&code, &[7], &["m", "x"]);
        assert!(a.is_some());
        // other places in the tables
        let moved = [0x10, 3, 0, 0, 0x2D, 2, 0x29, 0x2C, 3, 0x48];
        assert_eq!(print(&moved, &[5, 7], &["m", "y", "x"]), a);
        // with a line number (debugline 9) the jump goes over too
        let lines = [0x10, 5, 0, 0, 0xF0, 9, 0x2D, 1, 0x29, 0x2C, 2, 0x48];
        assert_eq!(print(&lines, &[7], &["m", "x"]), a);
        // another number, name, jump or operation
        assert_ne!(print(&code, &[8], &["m", "x"]), a);
        assert_ne!(print(&code, &[7], &["m", "y"]), a);
        assert_ne!(print(&[0x10, 2, 0, 0, 0x2D, 1, 0x29, 0x2C, 2, 0x48], &[7], &["m", "x"]), a);
        assert_ne!(print(&[0x10, 3, 0, 0, 0x2D, 1, 0x29, 0x2C, 2, 0x47], &[7], &["m", "x"]), a);
        // not readable
        assert_eq!(print(&[0x2D, 9], &[7], &["m", "x"]), None);
    }
}
