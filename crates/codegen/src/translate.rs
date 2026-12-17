//! AVM2 method body -> Cranelift IR.

use std::collections::BTreeMap;

use abi::Import;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I32, I64, I8};
use cranelift_codegen::ir::{
    AbiParam, Block, ExtFuncData, ExternalName, FuncRef, Function, GlobalValueData, InstBuilder, MemFlagsData, SigRef,
    Signature,
    StackSlot, StackSlotData, StackSlotKind, UserExternalName, UserFuncName, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use swf::avm2::types::{AbcFile, DefaultValue, Multiname, Namespace, Op};

use crate::analyze::{self, Analysis};
use crate::classes::{Classes, Field, Lex, Member};
use crate::types::{self, Builtin, Ctx, State, Ty};
use abi::layout;

/// Namespaces of external names: runtime functions (by index), and the
/// tables of inline caches.
pub const NS_IMPORT: u32 = 0;
/// translated methods (by index)
pub const NS_METHOD: u32 = 1;
pub const NS_PROP_CACHE: u32 = 2;
pub const NS_FIND_CACHE: u32 = 3;
/// what the runtime knows of each class (abi::layout CI_*)
pub const NS_CLASS: u32 = 4;

/// Per-module facts the translator needs about methods.
pub struct ModuleInfo<'a> {
    pub abc: &'a AbcFile,
    /// ABC method index -> owning class index (for super calls)
    pub owner_class: Vec<Option<u32>>,
    /// methods whose `this` is the class itself (static ones)
    pub is_static: Vec<bool>,
    pub classes: Classes,
    /// every method's decoded body
    pub analyses: Vec<Option<Analysis>>,
}

impl<'a> ModuleInfo<'a> {
    pub fn new(abc: &'a AbcFile, analyses: Vec<Option<Analysis>>) -> Self {
        let mut owner_class = vec![None; abc.methods.len()];
        let mut set = |m: u32, c: u32| {
            if let Some(slot) = owner_class.get_mut(m as usize) {
                slot.get_or_insert(c);
            }
        };
        for (ci, (inst, cls)) in abc.instances.iter().zip(abc.classes.iter()).enumerate() {
            set(inst.init_method.0, ci as u32);
            set(cls.init_method.0, ci as u32);
            for t in inst.traits.iter().chain(cls.traits.iter()) {
                if let Some(m) = trait_method(t) {
                    set(m, ci as u32);
                }
            }
        }
        let mut is_static = vec![false; abc.methods.len()];
        for cls in &abc.classes {
            for m in cls.traits.iter().filter_map(trait_method).chain([cls.init_method.0]) {
                if let Some(s) = is_static.get_mut(m as usize) {
                    *s = true;
                }
            }
        }
        let classes = Classes::new(abc, &|mn| type_kind(abc, mn));
        ModuleInfo { abc, owner_class, is_static, classes, analyses }
    }

    pub fn type_kind(&self, mn: u32) -> u8 {
        type_kind(self.abc, mn)
    }

    /// What `this` is in a method.
    fn this_type(&self, method: u32) -> Ty {
        match self.owner_class[method as usize] {
            // the class itself in static methods, else an object of the class
            Some(c) if self.is_static[method as usize] => Ty::Cls(c),
            Some(c) => Ty::Inst(c),
            None => Ty::Any,
        }
    }

    /// The multiname is the plain name `length`.
    fn is_length(&self, mn: u32) -> bool {
        let pool = &self.abc.constant_pool;
        match pool.multinames.get((mn as usize).wrapping_sub(1)) {
            Some(Multiname::QName { name, .. } | Multiname::Multiname { name, .. }) => {
                name.0 != 0 && pool.strings.get(name.0 as usize - 1).is_some_and(|n| &n[..] == b"length")
            }
            _ => false,
        }
    }

    pub fn rt_name(&self, mn: u32) -> bool {
        matches!(
            self.abc.constant_pool.multinames.get(mn as usize - 1),
            Some(Multiname::MultinameL { .. }) | Some(Multiname::MultinameLA { .. })
        )
    }

    pub fn rt_ns(&self, mn: u32) -> bool {
        matches!(
            self.abc.constant_pool.multinames.get(mn as usize - 1),
            Some(Multiname::RTQName { .. })
                | Some(Multiname::RTQNameA { .. })
                | Some(Multiname::RTQNameL)
                | Some(Multiname::RTQNameLA)
        )
    }
}

/// Coercion kind for a type multiname (see abi::K_*).
fn type_kind(abc: &AbcFile, mn: u32) -> u8 {
    if mn == 0 {
        return abi::K_ANY;
    }
    let pool = &abc.constant_pool;
    if let Some(Multiname::QName { namespace, name }) = pool.multinames.get(mn as usize - 1) {
        let public = match pool.namespaces.get((namespace.0 as usize).wrapping_sub(1)) {
            Some(Namespace::Package(s)) | Some(Namespace::Namespace(s)) => {
                s.0 == 0 || pool.strings.get(s.0 as usize - 1).map(|v| v.is_empty()).unwrap_or(false)
            }
            _ => false,
        };
        if public && name.0 != 0 {
            return match &pool.strings[name.0 as usize - 1][..] {
                b"int" => abi::K_INT,
                b"uint" => abi::K_UINT,
                b"Number" => abi::K_NUMBER,
                b"Boolean" => abi::K_BOOLEAN,
                b"String" => abi::K_STRING,
                _ => abi::K_OBJECT,
            };
        }
    }
    abi::K_OBJECT
}

fn trait_method(t: &swf::avm2::types::Trait) -> Option<u32> {
    use swf::avm2::types::TraitKind::*;
    match &t.kind {
        Method { method, .. } | Getter { method, .. } | Setter { method, .. } | Function { function: method, .. } => {
            Some(method.0)
        }
        _ => None,
    }
}

/// Number of inline-cache sites (property caches, find caches) in a body.
pub fn count_caches(a: &Analysis) -> (u32, u32) {
    let (mut p, mut f) = (0, 0);
    for (i, ins) in a.insns.iter().enumerate() {
        if a.depth[i].is_none() {
            continue;
        }
        match &ins.op {
            Op::GetProperty { .. }
            | Op::SetProperty { .. }
            | Op::InitProperty { .. }
            | Op::CallProperty { .. }
            | Op::CallPropLex { .. }
            | Op::CallPropVoid { .. }
            | Op::ConstructProp { .. } => p += 1,
            Op::FindProperty { .. } | Op::FindPropStrict { .. } | Op::GetLex { .. } => f += 1,
            _ => {}
        }
    }
    (p, f)
}

pub fn method_signature(cc: CallConv) -> Signature {
    let mut s = Signature::new(cc);
    for _ in 0..4 {
        s.params.push(AbiParam::new(I64));
    }
    s.returns.push(AbiParam::new(I64));
    s
}

const EXC: i64 = abi::EXC as i64;
const UNDEF: i64 = abi::UNDEFINED as i64;
const NULL: i64 = abi::NULL as i64;
const TRUE: i64 = abi::TRUE as i64;
const FALSE: i64 = abi::FALSE as i64;
const FIRST_TAGGED: i64 = abi::FIRST_TAGGED as i64;
const INT_TAG_BITS: i64 = (abi::TAG_INT << abi::TAG_SHIFT) as i64;

struct Tx<'a, 'b> {
    b: FunctionBuilder<'b>,
    info: &'a ModuleInfo<'a>,
    an: &'a Analysis,
    method_index: u32,
    exceptions: &'a [swf::avm2::types::Exception],
    cc: CallConv,
    locals: Vec<Variable>,
    stack: Vec<Variable>,
    sc_slot: StackSlot,
    arg_slot: StackSlot,
    tmp_slot: StackSlot,
    env: Value,
    imports: BTreeMap<u32, FuncRef>,
    /// other translated methods called directly
    methods: BTreeMap<u32, FuncRef>,
    sigs: BTreeMap<usize, SigRef>,
    method_sig: Option<SigRef>,
    /// the inline cache tables
    tables: BTreeMap<u32, cranelift_codegen::ir::GlobalValue>,
    blocks: BTreeMap<usize, Block>,
    /// exception dispatch blocks by handler-set
    dispatch: BTreeMap<Vec<usize>, Block>,
    no_handler_block: Option<Block>,
    cur_pos: u32,
    prop_cache: u32,
    find_cache: u32,
    ret_kind: u8,
    /// what the locals and stack entries hold before the instruction
    /// being translated
    ty: State,
    /// where a method translated in place goes on with its result
    inline_to: Option<Block>,
}

#[derive(Clone, Copy)]
struct Cache {
    table: Value,
    at: i32,
}

/// Instructions (without moves) a method translated in place may have.
const MAX_INLINE: usize = 40;

/// Types below this tag are numbers (doubles and ints).
const NOT_NUMBER: i64 = (abi::TAG_BOOL << abi::TAG_SHIFT) as i64;

impl<'a, 'b> Tx<'a, 'b> {
    fn import(&mut self, imp: Import) -> FuncRef {
        let idx = imp as u32;
        if let Some(&f) = self.imports.get(&idx) {
            return f;
        }
        let arity = abi::imp::ARITY[idx as usize];
        let sig = match self.sigs.get(&arity) {
            Some(&s) => s,
            None => {
                let mut s = Signature::new(self.cc);
                for _ in 0..arity {
                    s.params.push(AbiParam::new(I64));
                }
                s.returns.push(AbiParam::new(I64));
                let r = self.b.import_signature(s);
                self.sigs.insert(arity, r);
                r
            }
        };
        let name = self.b.func.declare_imported_user_function(UserExternalName::new(NS_IMPORT, idx));
        let f = self.b.import_function(ExtFuncData {
            name: ExternalName::user(name),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        self.imports.insert(idx, f);
        f
    }

    fn iconst(&mut self, v: i64) -> Value {
        self.b.ins().iconst(I64, v)
    }

    /// Call a runtime import that never throws.
    fn call(&mut self, imp: Import, args: &[Value]) -> Value {
        let f = self.import(imp);
        let inst = self.b.ins().call(f, args);
        self.b.inst_results(inst)[0]
    }

    /// Call a runtime import and branch to the exception path on EXC.
    fn call_checked(&mut self, imp: Import, args: &[Value]) -> Value {
        let v = self.call(imp, args);
        self.check(v);
        v
    }

    fn check(&mut self, v: Value) {
        let exc_block = self.exc_block();
        let cont = self.b.create_block();
        let is_exc = self.b.ins().icmp_imm_s(IntCC::Equal, v, EXC);
        self.b.ins().brif(is_exc, exc_block, &[], cont, &[]);
        self.b.switch_to_block(cont);
        self.b.seal_block(cont);
    }

    fn exc_block(&mut self) -> Block {
        let pos = self.cur_pos;
        let set: Vec<usize> = self
            .exceptions
            .iter()
            .enumerate()
            .filter(|(_, e)| e.from_offset <= pos && pos < e.to_offset)
            .map(|(i, _)| i)
            .collect();
        if set.is_empty() {
            if let Some(b) = self.no_handler_block {
                return b;
            }
            let b = self.b.create_block();
            self.no_handler_block = Some(b);
            return b;
        }
        if let Some(&b) = self.dispatch.get(&set) {
            return b;
        }
        let b = self.b.create_block();
        self.dispatch.insert(set, b);
        b
    }

    fn emit_exception_blocks(&mut self) {
        if let Some(b) = self.no_handler_block {
            self.b.switch_to_block(b);
            let e = self.iconst(EXC);
            self.b.ins().return_(&[e]);
        }
        let dispatch: Vec<(Vec<usize>, Block)> = self.dispatch.iter().map(|(k, v)| (k.clone(), *v)).collect();
        for (set, blk) in dispatch {
            self.b.switch_to_block(blk);
            let mut ended = false;
            for &h in &set {
                let e = &self.exceptions[h];
                let target = self.an.index_of[&e.target_offset];
                let tb = self.blocks[&target];
                if e.type_name.0 == 0 {
                    let v = self.call(Import::take_exception, &[]);
                    self.b.def_var(self.stack[0], v);
                    self.b.ins().jump(tb, &[]);
                    ended = true;
                    break;
                }
                let mn = self.iconst(e.type_name.0 as i64);
                let m = self.call(Import::exc_matches, &[mn]);
                let take = self.b.create_block();
                let next = self.b.create_block();
                self.b.ins().brif(m, take, &[], next, &[]);
                self.b.switch_to_block(take);
                let v = self.call(Import::take_exception, &[]);
                self.b.def_var(self.stack[0], v);
                self.b.ins().jump(tb, &[]);
                self.b.switch_to_block(next);
            }
            if !ended {
                let e = self.iconst(EXC);
                self.b.ins().return_(&[e]);
            }
        }
    }

    // ------------------------------------------------------------ value helpers

    fn get(&mut self, k: u32) -> Value {
        self.b.use_var(self.stack[k as usize])
    }
    fn set(&mut self, k: u32, v: Value) {
        self.b.def_var(self.stack[k as usize], v);
    }

    fn is_double(&mut self, v: Value) -> Value {
        self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, v, FIRST_TAGGED)
    }

    fn tag_is(&mut self, v: Value, tag: u64) -> Value {
        let t = self.b.ins().ushr_imm_s(v, abi::TAG_SHIFT as i64);
        self.b.ins().icmp_imm_s(IntCC::Equal, t, tag as i64)
    }

    fn box_int(&mut self, i: Value) -> Value {
        let u = self.b.ins().uextend(I64, i);
        self.b.ins().bor_imm_s(u, INT_TAG_BITS)
    }

    fn box_f64(&mut self, f: Value) -> Value {
        self.b.ins().bitcast(I64, MemFlagsData::new(), f)
    }

    fn box_bool(&mut self, c: Value) -> Value {
        // c: i8 0/1
        let w = self.b.ins().uextend(I64, c);
        self.b.ins().bor_imm_s(w, FALSE)
    }

    fn local(&mut self, index: u32) -> Value {
        self.b.use_var(self.locals[index as usize])
    }

    fn set_local(&mut self, index: u32, v: Value) {
        self.b.def_var(self.locals[index as usize], v);
    }

    /// What stack entry k holds.
    fn st(&self, k: u32) -> Ty {
        self.ty.stack.get(k as usize).copied().unwrap_or(Ty::Any)
    }

    fn lt(&self, index: u32) -> Ty {
        self.ty.locals.get(index as usize).copied().unwrap_or(Ty::Any)
    }

    /// A block for code that rarely runs (kept out of the way).
    fn cold_block(&mut self) -> Block {
        let b = self.b.create_block();
        self.b.set_cold_block(b);
        b
    }

    fn enter(&mut self, b: Block) {
        self.b.switch_to_block(b);
        self.b.seal_block(b);
    }

    /// The double in a value known to be a number.
    fn num_f64(&mut self, v: Value, t: Ty) -> Value {
        if t == Ty::Dbl {
            return self.b.ins().bitcast(F64, MemFlagsData::new(), v);
        }
        let lo = self.b.ins().ireduce(I32, v);
        let fi = self.b.ins().fcvt_from_sint(F64, lo);
        if t == Ty::Int {
            return fi;
        }
        let fd = self.b.ins().bitcast(F64, MemFlagsData::new(), v);
        let isd = self.is_double(v);
        self.b.ins().select(isd, fd, fi)
    }

    /// Both values are numbers (i8).
    fn both_num(&mut self, a: Value, ta: Ty, b: Value, tb: Ty) -> Value {
        let one = |s: &mut Self, v: Value| s.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, v, NOT_NUMBER);
        match (ta.is_num(), tb.is_num()) {
            (true, true) => self.b.ins().iconst(I8, 1),
            (true, false) => one(self, b),
            (false, true) => one(self, a),
            _ => {
                let x = one(self, a);
                let y = one(self, b);
                self.b.ins().band(x, y)
            }
        }
    }

    /// The address in a value that is an object if the returned condition
    /// (i8) holds (None: it is known to be one).
    fn obj_addr(&mut self, v: Value, t: Ty) -> (Value, Option<Value>) {
        let tag = self.iconst((abi::TAG_OBJ << abi::TAG_SHIFT) as i64);
        let p = self.b.ins().bxor(v, tag);
        if matches!(t, Ty::Inst(_) | Ty::Math | Ty::Number | Ty::Global) {
            return (p, None);
        }
        let hi = self.b.ins().ushr_imm_s(p, abi::TAG_SHIFT as i64);
        let ok = self.b.ins().icmp_imm_s(IntCC::Equal, hi, 0);
        (p, Some(ok))
    }

    fn load(&mut self, p: Value, off: i32) -> Value {
        self.b.ins().load(I64, MemFlagsData::trusted(), p, off)
    }

    /// Inline cache number `index` of a table: the table's address (the
    /// same value for all of them: thousands of addresses would be as many
    /// constants to keep in registers across loops) and where in it.
    fn cache(&mut self, ns: u32, index: u32, size: i32) -> Cache {
        // (each address takes a constant of its own in the code)
        let name = self.b.func.declare_imported_user_function(UserExternalName::new(ns, 0));
        let gv = *self.tables.entry(ns).or_insert_with(|| {
            self.b.create_global_value(GlobalValueData::Symbol {
                name: ExternalName::user(name),
                offset: 0.into(),
                colocated: false,
                tls: false,
            })
        });
        Cache { table: self.b.ins().symbol_value(I64, gv), at: index as i32 * size }
    }

    fn cached(&mut self, c: Cache, field: i32) -> Value {
        self.load(c.table, c.at + field)
    }

    /// Go on in a new block if the receiver `o` fits the cache key at
    /// `key` of cache `pc`, else in `slow`. Returns the receiver's address.
    fn receiver(&mut self, o: Value, t: Ty, pc: Cache, key: i32, slow: Block) -> Value {
        let want = self.cached(pc, key);
        if matches!(t, Ty::Lex | Ty::Cls(_) | Ty::Math | Ty::Number) {
            // static members: the class object itself
            let hit = self.b.create_block();
            let same = self.b.ins().icmp(IntCC::Equal, o, want);
            let other = self.b.create_block();
            self.b.ins().brif(same, hit, &[], other, &[]);
            self.enter(other);
            let (p, is_obj) = self.obj_addr(o, Ty::Any);
            let check = self.b.create_block();
            self.b.ins().brif(is_obj.unwrap(), check, &[], slow, &[]);
            self.enter(check);
            let class = self.load(p, layout::OBJ_CLASS);
            let ok = self.b.ins().icmp(IntCC::Equal, class, want);
            self.b.ins().brif(ok, hit, &[], slow, &[]);
            self.enter(hit);
            return self.obj_addr(o, Ty::Global).0;
        }
        let (p, is_obj) = self.obj_addr(o, t);
        if let Some(is_obj) = is_obj {
            let check = self.b.create_block();
            self.b.ins().brif(is_obj, check, &[], slow, &[]);
            self.enter(check);
        }
        let class = self.load(p, layout::OBJ_CLASS);
        let ok = self.b.ins().icmp(IntCC::Equal, class, want);
        let hit = self.b.create_block();
        self.b.ins().brif(ok, hit, &[], slow, &[]);
        self.enter(hit);
        p
    }

    /// Go on in a new block if `o` is an Array (or, `vectors`, a Vector),
    /// else in `slow`. Returns its address.
    fn list(&mut self, o: Value, t: Ty, vectors: bool, slow: Block) -> Value {
        let (p, is_obj) = self.obj_addr(o, t);
        if let Some(is_obj) = is_obj {
            let check = self.b.create_block();
            self.b.ins().brif(is_obj, check, &[], slow, &[]);
            self.enter(check);
        }
        let kind = self.b.ins().load(I32, MemFlagsData::trusted(), p, layout::OBJ_KIND);
        let k = self.b.ins().iadd_imm_s(kind, -layout::KIND_ARRAY);
        let ok = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, k, 1 + vectors as i64);
        let hit = self.b.create_block();
        self.b.ins().brif(ok, hit, &[], slow, &[]);
        self.enter(hit);
        p
    }

    /// The address of element `i` (a value) of the list at `p`; `slow` if
    /// it is not a whole number within it.
    fn element(&mut self, p: Value, i: Value, t: Ty, slow: Block) -> Value {
        let ix = match t {
            Ty::Int => self.b.ins().ireduce(I32, i),
            Ty::Dbl => {
                let f = self.b.ins().bitcast(F64, MemFlagsData::new(), i);
                let ix = self.b.ins().fcvt_to_sint_sat(I32, f);
                let back = self.b.ins().fcvt_from_sint(F64, ix);
                let whole = self.b.ins().fcmp(FloatCC::Equal, f, back);
                let next = self.b.create_block();
                self.b.ins().brif(whole, next, &[], slow, &[]);
                self.enter(next);
                ix
            }
            _ => {
                let is_int = self.tag_is(i, abi::TAG_INT);
                let next = self.b.create_block();
                self.b.ins().brif(is_int, next, &[], slow, &[]);
                self.enter(next);
                self.b.ins().ireduce(I32, i)
            }
        };
        // negative ones are past the end as unsigned
        let ix = self.b.ins().uextend(I64, ix);
        let n = self.load(p, layout::OBJ_COUNT);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, ix, n);
        let next = self.b.create_block();
        self.b.ins().brif(inside, next, &[], slow, &[]);
        self.enter(next);
        let base = self.load(p, layout::OBJ_ELEMS);
        let off = self.b.ins().ishl_imm_s(ix, 3);
        self.b.ins().iadd(base, off)
    }

    /// A merge block taking one value, and a cold block for the slow path.
    fn fast_slow(&mut self) -> (Block, Block) {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I64);
        (merge, self.cold_block())
    }

    /// End the fast path with `v`, emit the slow one (an import call), and
    /// go on with the value of either.
    fn finish(&mut self, merge: Block, slow: Block, v: Value, imp: Import, args: &[Value]) -> Value {
        self.b.ins().jump(merge, &[v.into()]);
        self.enter(slow);
        let r = self.call_checked(imp, args);
        self.b.ins().jump(merge, &[r.into()]);
        self.enter(merge);
        self.b.block_params(merge)[0]
    }

    /// AS3 ToNumber of a value of type `t`.
    fn to_f64(&mut self, v: Value, t: Ty) -> Value {
        if t.is_num() {
            return self.num_f64(v, t);
        }
        let merge = self.b.create_block();
        self.b.append_block_param(merge, F64);
        let not_double = self.b.create_block();
        let not_int = self.b.create_block();
        let isd = self.is_double(v);
        let as_f = self.b.ins().bitcast(F64, MemFlagsData::new(), v);
        self.b.ins().brif(isd, merge, &[as_f.into()], not_double, &[]);
        self.b.switch_to_block(not_double);
        self.b.seal_block(not_double);
        let is_int = self.tag_is(v, abi::TAG_INT);
        let lo = self.b.ins().ireduce(I32, v);
        let fi = self.b.ins().fcvt_from_sint(F64, lo);
        self.b.ins().brif(is_int, merge, &[fi.into()], not_int, &[]);
        self.b.switch_to_block(not_int);
        self.b.seal_block(not_int);
        let r = self.call_checked(Import::to_number, &[v]);
        let rf = self.b.ins().bitcast(F64, MemFlagsData::new(), r);
        self.b.ins().jump(merge, &[rf.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    /// AS3 ToInt32 with inline fast paths. Returns an i32.
    fn to_i32(&mut self, v: Value, t: Ty) -> Value {
        if t == Ty::Int {
            return self.b.ins().ireduce(I32, v);
        }
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I32);
        let slow = self.cold_block();
        if t != Ty::Dbl {
            let not_int = self.b.create_block();
            let dbl = self.b.create_block();
            let is_int = self.tag_is(v, abi::TAG_INT);
            let lo = self.b.ins().ireduce(I32, v);
            self.b.ins().brif(is_int, merge, &[lo.into()], not_int, &[]);
            self.enter(not_int);
            let isd = self.is_double(v);
            self.b.ins().brif(isd, dbl, &[], slow, &[]);
            self.enter(dbl);
        }
        let f = self.b.ins().bitcast(F64, MemFlagsData::new(), v);
        // in range (-2^31-1, 2^31): truncation is exact ToInt32
        let lo_b = self.b.ins().f64const(-2147483649.0);
        let hi_b = self.b.ins().f64const(2147483648.0);
        let gt = self.b.ins().fcmp(FloatCC::GreaterThan, f, lo_b);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, f, hi_b);
        let ok = self.b.ins().band(gt, lt);
        let fast = self.b.create_block();
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let t = self.b.ins().fcvt_to_sint_sat(I32, f);
        self.b.ins().jump(merge, &[t.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let r = self.call_checked(Import::to_int, &[v]);
        let r32 = self.b.ins().ireduce(I32, r);
        self.b.ins().jump(merge, &[r32.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    /// ToBoolean, returns i8 0/1.
    fn truthy(&mut self, v: Value, t: Ty) -> Value {
        match t {
            Ty::Bool => {
                let bit = self.b.ins().ireduce(I8, v);
                return self.b.ins().band_imm_s(bit, 1);
            }
            Ty::Int => {
                let i = self.b.ins().ireduce(I32, v);
                return self.b.ins().icmp_imm_s(IntCC::NotEqual, i, 0);
            }
            Ty::Dbl | Ty::Num => {
                let f = self.num_f64(v, t);
                let z = self.b.ins().f64const(0.0);
                return self.b.ins().fcmp(FloatCC::OrderedNotEqual, f, z);
            }
            Ty::Null => return self.b.ins().iconst(I8, 0),
            Ty::Inst(_) | Ty::Math | Ty::Number | Ty::Global => return self.b.ins().iconst(I8, 1),
            _ => {}
        }
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I8);
        if matches!(t, Ty::Of(_) | Ty::Cls(_)) {
            // an object or null
            let other = self.cold_block();
            let (_, is_obj) = self.obj_addr(v, t);
            let is_obj = is_obj.unwrap();
            let null = self.b.ins().icmp_imm_s(IntCC::Equal, v, NULL);
            let either = self.b.ins().bor(is_obj, null);
            self.b.ins().brif(either, merge, &[is_obj.into()], other, &[]);
            self.enter(other);
            let r = self.call(Import::to_bool, &[v]);
            let r8 = self.b.ins().ireduce(I8, r);
            self.b.ins().jump(merge, &[r8.into()]);
            self.enter(merge);
            return self.b.block_params(merge)[0];
        }
        let not_bool = self.b.create_block();
        let is_bool = self.tag_is(v, abi::TAG_BOOL);
        let bit = self.b.ins().ireduce(I8, v);
        let bit = self.b.ins().band_imm_s(bit, 1);
        self.b.ins().brif(is_bool, merge, &[bit.into()], not_bool, &[]);
        self.b.switch_to_block(not_bool);
        self.b.seal_block(not_bool);
        let r = self.call(Import::to_bool, &[v]);
        let r8 = self.b.ins().ireduce(I8, r);
        self.b.ins().jump(merge, &[r8.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    fn coerce_kind(&mut self, v: Value, t: Ty, kind: u8) -> Value {
        match kind {
            abi::K_ANY => v,
            abi::K_INT if t == Ty::Int => v,
            abi::K_INT => {
                let i = self.to_i32(v, t);
                self.box_int(i)
            }
            abi::K_NUMBER if t == Ty::Dbl => v,
            abi::K_NUMBER => {
                let f = self.to_f64(v, t);
                self.box_f64(f)
            }
            abi::K_BOOLEAN if t == Ty::Bool => v,
            abi::K_BOOLEAN => {
                let b = self.truthy(v, t);
                self.box_bool(b)
            }
            abi::K_OBJECT if !matches!(t, Ty::Any | Ty::Lex | Ty::Of(_) | Ty::Cls(_) | Ty::Owner(_)) => v,
            abi::K_OBJECT => {
                let is_undef = self.b.ins().icmp_imm_s(IntCC::Equal, v, UNDEF);
                let n = self.iconst(NULL);
                self.b.ins().select(is_undef, n, v)
            }
            abi::K_STRING if matches!(t, Ty::Str | Ty::Null) => v,
            k => {
                let kc = self.iconst(k as i64);
                self.call_checked(Import::coerce_kind, &[v, kc])
            }
        }
    }

    /// Integer operation on stack entries a and b.
    fn int_binop(&mut self, a: u32, b: u32, op: fn(&mut FunctionBuilder, Value, Value) -> Value) -> Value {
        let ia = self.stack_i32(a);
        let ib = self.stack_i32(b);
        let r = op(&mut self.b, ia, ib);
        self.box_int(r)
    }

    /// Stack entry k as a double / an i32.
    fn stack_f64(&mut self, k: u32) -> Value {
        let (v, t) = (self.get(k), self.st(k));
        self.to_f64(v, t)
    }

    fn stack_i32(&mut self, k: u32) -> Value {
        let (v, t) = (self.get(k), self.st(k));
        self.to_i32(v, t)
    }

    fn uint_box(&mut self, u: Value) -> Value {
        // u: i32 interpreted as unsigned -> int if <= INT_MAX else double
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I64);
        let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, u, 0);
        let as_int = self.box_int(u);
        let big = self.b.create_block();
        self.b.ins().brif(neg, big, &[], merge, &[as_int.into()]);
        self.b.switch_to_block(big);
        self.b.seal_block(big);
        let f = self.b.ins().fcvt_from_uint(F64, u);
        let bf = self.box_f64(f);
        self.b.ins().jump(merge, &[bf.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    /// `add`: numbers in line, otherwise runtime (string concat etc).
    fn add(&mut self, a: Value, ta: Ty, b: Value, tb: Ty) -> Value {
        if ta.is_num() && tb.is_num() {
            let (fa, fb) = (self.num_f64(a, ta), self.num_f64(b, tb));
            let r = self.b.ins().fadd(fa, fb);
            return self.box_f64(r);
        }
        if ta == Ty::Str || tb == Ty::Str {
            return self.call_checked(Import::add, &[a, b]);
        }
        let (merge, slow) = self.fast_slow();
        let fast = self.b.create_block();
        let both = self.both_num(a, ta, b, tb);
        self.b.ins().brif(both, fast, &[], slow, &[]);
        self.enter(fast);
        let n = |t: Ty| if t.is_num() { t } else { Ty::Num };
        let (fa, fb) = (self.num_f64(a, n(ta)), self.num_f64(b, n(tb)));
        let r = self.b.ins().fadd(fa, fb);
        let r = self.box_f64(r);
        self.finish(merge, slow, r, Import::add, &[a, b])
    }

    /// a < b (`want`), or a >= b (not `want`); false when not comparable
    /// (NaN). Returns i8.
    fn compare(&mut self, a: Value, ta: Ty, b: Value, tb: Ty, want: bool) -> Value {
        if ta == Ty::Int && tb == Ty::Int {
            let (x, y) = (self.b.ins().ireduce(I32, a), self.b.ins().ireduce(I32, b));
            let cc = if want { IntCC::SignedLessThan } else { IntCC::SignedGreaterThanOrEqual };
            return self.b.ins().icmp(cc, x, y);
        }
        let fcc = if want { FloatCC::LessThan } else { FloatCC::GreaterThanOrEqual };
        if ta.is_num() && tb.is_num() {
            let (x, y) = (self.num_f64(a, ta), self.num_f64(b, tb));
            return self.b.ins().fcmp(fcc, x, y);
        }
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I8);
        let slow = self.cold_block();
        let fast = self.b.create_block();
        let both = self.both_num(a, ta, b, tb);
        self.b.ins().brif(both, fast, &[], slow, &[]);
        self.enter(fast);
        let n = |t: Ty| if t.is_num() { t } else { Ty::Num };
        let (x, y) = (self.num_f64(a, n(ta)), self.num_f64(b, n(tb)));
        let c = self.b.ins().fcmp(fcc, x, y);
        self.b.ins().jump(merge, &[c.into()]);
        self.enter(slow);
        // 0: not less, 1: less, 2: not comparable
        let r = self.call_checked(Import::less_than, &[a, b]);
        let c = self.b.ins().icmp_imm_s(IntCC::Equal, r, want as i64);
        self.b.ins().jump(merge, &[c.into()]);
        self.enter(merge);
        self.b.block_params(merge)[0]
    }

    /// equality: returns i8
    fn equals(&mut self, a: Value, ta: Ty, b: Value, tb: Ty, strict: bool) -> Value {
        if ta == Ty::Int && tb == Ty::Int || ta == Ty::Bool && tb == Ty::Bool {
            return self.b.ins().icmp(IntCC::Equal, a, b);
        }
        if ta.is_num() && tb.is_num() {
            let (x, y) = (self.num_f64(a, ta), self.num_f64(b, tb));
            return self.b.ins().fcmp(FloatCC::Equal, x, y);
        }
        // null equals null, and undefined unless strict
        if ta == Ty::Null || tb == Ty::Null {
            let v = if ta == Ty::Null { b } else { a };
            let n = self.b.ins().icmp_imm_s(IntCC::Equal, v, NULL);
            if strict {
                return n;
            }
            let u = self.b.ins().icmp_imm_s(IntCC::Equal, v, UNDEF);
            return self.b.ins().bor(n, u);
        }
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I8);
        let slow = self.cold_block();
        // numbers by value (NaN, -0, ints against doubles)
        let fast = self.b.create_block();
        let other = self.b.create_block();
        let both = self.both_num(a, ta, b, tb);
        self.b.ins().brif(both, fast, &[], other, &[]);
        self.enter(fast);
        let n = |t: Ty| if t.is_num() { t } else { Ty::Num };
        let (x, y) = (self.num_f64(a, n(ta)), self.num_f64(b, n(tb)));
        let eq = self.b.ins().fcmp(FloatCC::Equal, x, y);
        self.b.ins().jump(merge, &[eq.into()]);
        self.enter(other);
        // the same word is equal: the only words not equal to themselves
        // are NaNs, which are numbers
        let same = self.b.ins().icmp(IntCC::Equal, a, b);
        let one = self.b.ins().iconst(I8, 1);
        self.b.ins().brif(same, merge, &[one.into()], slow, &[]);
        self.enter(slow);
        let r = if strict { self.call(Import::strict_equals, &[a, b]) } else { self.call_checked(Import::equals, &[a, b]) };
        let r8 = self.b.ins().ireduce(I8, r);
        self.b.ins().jump(merge, &[r8.into()]);
        self.enter(merge);
        self.b.block_params(merge)[0]
    }

    /// store stack values [from, from+n) into the arg slot, return its address
    fn args_ptr(&mut self, from: u32, n: u32) -> Value {
        for k in 0..n {
            let v = self.get(from + k);
            self.b.ins().stack_store(I64, v, self.arg_slot, (k * 8) as i32);
        }
        self.b.ins().stack_addr(I64, self.arg_slot, 0)
    }

    fn sc_ptr(&mut self) -> Value {
        self.b.ins().stack_addr(I64, self.sc_slot, 0)
    }

    fn string_const(&mut self, idx: u32) -> Value {
        let i = self.iconst(idx as i64);
        self.call(Import::string_const, &[i])
    }

    fn default_value(&mut self, d: &DefaultValue) -> Value {
        let pool = &self.info.abc.constant_pool;
        match d {
            DefaultValue::Int(i) => {
                let v = pool.ints[i.0 as usize - 1];
                self.iconst(abi::int(v) as i64)
            }
            DefaultValue::Uint(i) => {
                let v = pool.uints[i.0 as usize - 1];
                let bits = if v <= i32::MAX as u32 { abi::int(v as i32) } else { abi::double(v as f64) };
                self.iconst(bits as i64)
            }
            DefaultValue::Double(i) => {
                let v = pool.doubles[i.0 as usize - 1];
                self.iconst(abi::double(v) as i64)
            }
            DefaultValue::String(s) => self.string_const(s.0),
            DefaultValue::True => self.iconst(TRUE),
            DefaultValue::False => self.iconst(FALSE),
            DefaultValue::Null => self.iconst(NULL),
            DefaultValue::Undefined => self.iconst(UNDEF),
            _ => self.iconst(NULL),
        }
    }

    fn cond_branch(&mut self, cond: Value, target: usize, fallthrough: usize) {
        let tb = self.blocks[&target];
        let fb = self.block_for(fallthrough);
        self.b.ins().brif(cond, tb, &[], fb, &[]);
    }

    fn block_for(&mut self, idx: usize) -> Block {
        *self.blocks.get(&idx).expect("fallthrough block")
    }

    fn unsupported(&mut self) {
        let m = self.iconst(self.method_index as i64);
        let p = self.iconst(self.cur_pos as i64);
        let r = self.call(Import::unsupported, &[m, p]);
        self.check(r);
    }

    fn owner(&self) -> Option<u32> {
        self.info.owner_class[self.method_index as usize]
    }

    // ------------------------------------------------------------ instructions

    fn emit(&mut self, i: usize) {
        let ins = &self.an.insns[i];
        let (d, scd) = self.an.depth[i].unwrap();
        // (an exception in a method translated in place belongs to the call)
        if self.inline_to.is_none() {
            self.cur_pos = ins.pos;
            // (metadata only: the machine code is the same; see srcmap())
            self.b.set_srcloc(cranelift_codegen::ir::SourceLoc::new(ins.pos as u32));
        }
        let pool = &self.info.abc.constant_pool;
        use Op::*;
        match &ins.op {
            Nop | Label | Debug { .. } | DebugLine { .. } | DebugFile { .. } | Bkpt | BkptLine { .. }
            | Timestamp | Pop | PopScope | CoerceA => {}
            GetLocal { index } => {
                let v = self.local(*index);
                self.set(d, v);
            }
            SetLocal { index } => {
                let v = self.get(d - 1);
                self.set_local(*index, v);
            }
            Kill { index } => {
                let u = self.iconst(UNDEF);
                self.set_local(*index, u);
            }
            PushByte { value } => {
                let v = self.iconst(abi::int(*value as i8 as i32) as i64);
                self.set(d, v);
            }
            PushShort { value } => {
                let v = self.iconst(abi::int(*value as i32) as i64);
                self.set(d, v);
            }
            PushInt { value } => {
                let v = self.iconst(abi::int(pool.ints[value.0 as usize - 1]) as i64);
                self.set(d, v);
            }
            PushUint { value } => {
                let u = pool.uints[value.0 as usize - 1];
                let bits = if u <= i32::MAX as u32 { abi::int(u as i32) } else { abi::double(u as f64) };
                let v = self.iconst(bits as i64);
                self.set(d, v);
            }
            PushDouble { value } => {
                let v = self.iconst(abi::double(pool.doubles[value.0 as usize - 1]) as i64);
                self.set(d, v);
            }
            PushString { value } => {
                let v = self.string_const(value.0);
                self.set(d, v);
            }
            PushNull => {
                let v = self.iconst(NULL);
                self.set(d, v);
            }
            PushUndefined => {
                let v = self.iconst(UNDEF);
                self.set(d, v);
            }
            PushTrue => {
                let v = self.iconst(TRUE);
                self.set(d, v);
            }
            PushFalse => {
                let v = self.iconst(FALSE);
                self.set(d, v);
            }
            PushNaN => {
                let v = self.iconst(abi::CANONICAL_NAN as i64);
                self.set(d, v);
            }
            Dup => {
                let v = self.get(d - 1);
                self.set(d, v);
            }
            Swap => {
                let a = self.get(d - 1);
                let b = self.get(d - 2);
                self.set(d - 1, b);
                self.set(d - 2, a);
            }
            PushScope | PushWith => {
                let v = self.get(d - 1);
                if self.inline_to.is_none() {
                    self.b.ins().stack_store(I64, v, self.sc_slot, (scd * 8) as i32);
                }
            }
            GetScopeObject { index } => {
                let v = self.b.ins().stack_load(I64, I64, self.sc_slot, (*index as i32) * 8);
                self.set(d, v);
            }
            GetGlobalScope => {
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let v = self.call(Import::global_scope, &[p, n, self.env]);
                self.set(d, v);
            }
            GetOuterScope { index } => {
                let ix = self.iconst(*index as i64);
                let v = self.call(Import::outer_scope, &[self.env, ix]);
                self.set(d, v);
            }
            // ---- arithmetic
            Add => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let r = self.add(a, self.st(d - 2), b, self.st(d - 1));
                self.set(d - 2, r);
            }
            Subtract | Multiply | Divide => {
                let f: fn(&mut FunctionBuilder, Value, Value) -> Value = match &ins.op {
                    Subtract => |b, x, y| b.ins().fsub(x, y),
                    Multiply => |b, x, y| b.ins().fmul(x, y),
                    _ => |b, x, y| b.ins().fdiv(x, y),
                };
                let (fa, fb) = (self.stack_f64(d - 2), self.stack_f64(d - 1));
                let r = f(&mut self.b, fa, fb);
                let r = self.box_f64(r);
                self.set(d - 2, r);
            }
            Modulo => {
                let fa = self.stack_f64(d - 2);
                let fb = self.stack_f64(d - 1);
                let r = self.modulo(fa, fb);
                self.set(d - 2, r);
            }
            AddI | SubtractI | MultiplyI | BitAnd | BitOr | BitXor | LShift | RShift => {
                let f: fn(&mut FunctionBuilder, Value, Value) -> Value = match &ins.op {
                    AddI => |b, x, y| b.ins().iadd(x, y),
                    SubtractI => |b, x, y| b.ins().isub(x, y),
                    MultiplyI => |b, x, y| b.ins().imul(x, y),
                    BitAnd => |b, x, y| b.ins().band(x, y),
                    BitOr => |b, x, y| b.ins().bor(x, y),
                    BitXor => |b, x, y| b.ins().bxor(x, y),
                    LShift => |b, x, y| {
                        let s = b.ins().band_imm_s(y, 31);
                        b.ins().ishl(x, s)
                    },
                    _ => |b, x, y| {
                        let s = b.ins().band_imm_s(y, 31);
                        b.ins().sshr(x, s)
                    },
                };
                let r = self.int_binop(d - 2, d - 1, f);
                self.set(d - 2, r);
            }
            URShift => {
                let ia = self.stack_i32(d - 2);
                let ib = self.stack_i32(d - 1);
                let s = self.b.ins().band_imm_s(ib, 31);
                let r = self.b.ins().ushr(ia, s);
                let v = self.uint_box(r);
                self.set(d - 2, v);
            }
            BitNot => {
                let ia = self.stack_i32(d - 1);
                let r = self.b.ins().bnot(ia);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            Negate => {
                let f = self.stack_f64(d - 1);
                let r = self.b.ins().fneg(f);
                let v = self.box_f64(r);
                self.set(d - 1, v);
            }
            NegateI => {
                let ia = self.stack_i32(d - 1);
                let r = self.b.ins().ineg(ia);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            Increment | Decrement => {
                let f = self.stack_f64(d - 1);
                let one = self.b.ins().f64const(1.0);
                let r = if matches!(ins.op, Increment) { self.b.ins().fadd(f, one) } else { self.b.ins().fsub(f, one) };
                let v = self.box_f64(r);
                self.set(d - 1, v);
            }
            IncrementI | DecrementI => {
                let ia = self.stack_i32(d - 1);
                let delta = if matches!(ins.op, IncrementI) { 1 } else { -1 };
                let r = self.b.ins().iadd_imm_s(ia, delta);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            IncLocal { index } | DecLocal { index } => {
                let a = self.local(*index);
                let f = self.to_f64(a, self.lt(*index));
                let one = self.b.ins().f64const(1.0);
                let r = if matches!(ins.op, IncLocal { .. }) { self.b.ins().fadd(f, one) } else { self.b.ins().fsub(f, one) };
                let v = self.box_f64(r);
                self.set_local(*index, v);
            }
            IncLocalI { index } | DecLocalI { index } => {
                let a = self.local(*index);
                let ia = self.to_i32(a, self.lt(*index));
                let delta = if matches!(ins.op, IncLocalI { .. }) { 1 } else { -1 };
                let r = self.b.ins().iadd_imm_s(ia, delta);
                let v = self.box_int(r);
                self.set_local(*index, v);
            }
            // ---- comparisons
            Equals | StrictEquals => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let r = self.equals(a, self.st(d - 2), b, self.st(d - 1), matches!(ins.op, StrictEquals));
                let v = self.box_bool(r);
                self.set(d - 2, v);
            }
            LessThan | GreaterThan | LessEquals | GreaterEquals => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let (a, b) = ((a, self.st(d - 2)), (b, self.st(d - 1)));
                // a<b: lt(a,b); a>b: lt(b,a); a<=b: not lt(b,a); a>=b: not lt(a,b)
                let (x, y, want) = match &ins.op {
                    LessThan => (a, b, true),
                    GreaterThan => (b, a, true),
                    LessEquals => (b, a, false),
                    _ => (a, b, false),
                };
                let c = self.compare(x.0, x.1, y.0, y.1, want);
                let v = self.box_bool(c);
                self.set(d - 2, v);
            }
            Not => {
                let a = self.get(d - 1);
                let t = self.truthy(a, self.st(d - 1));
                let n = self.b.ins().bxor_imm_s(t, 1);
                let v = self.box_bool(n);
                self.set(d - 1, v);
            }
            TypeOf => {
                let a = self.get(d - 1);
                let v = self.call(Import::type_of, &[a]);
                self.set(d - 1, v);
            }
            InstanceOf | In | IsTypeLate | AsTypeLate => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                if matches!(ins.op, IsTypeLate) && self.st(d - 1) == Ty::Number && self.st(d - 2).is_num() {
                    let v = self.iconst(TRUE);
                    self.set(d - 2, v);
                    return;
                }
                let imp = match &ins.op {
                    InstanceOf => Import::instance_of,
                    In => Import::in_,
                    IsTypeLate => Import::is_type_late,
                    _ => Import::as_type_late,
                };
                let v = self.call_checked(imp, &[a, b]);
                self.set(d - 2, v);
            }
            IsType { index } | AsType { type_name: index } => {
                let a = self.get(d - 1);
                let mn = self.iconst(index.0 as i64);
                let imp = if matches!(ins.op, IsType { .. }) { Import::is_type } else { Import::as_type };
                let v = self.call_checked(imp, &[a, mn]);
                self.set(d - 1, v);
            }
            // ---- conversions
            ConvertI | CoerceI => {
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, self.st(d - 1), abi::K_INT);
                self.set(d - 1, v);
            }
            ConvertU | CoerceU => {
                let i32v = self.stack_i32(d - 1);
                let v = self.uint_box(i32v);
                self.set(d - 1, v);
            }
            ConvertD | CoerceD => {
                let f = self.stack_f64(d - 1);
                let v = self.box_f64(f);
                self.set(d - 1, v);
            }
            ConvertB | CoerceB => {
                let a = self.get(d - 1);
                let t = self.truthy(a, self.st(d - 1));
                let v = self.box_bool(t);
                self.set(d - 1, v);
            }
            ConvertS => {
                let a = self.get(d - 1);
                let v = self.call_checked(Import::to_string, &[a]);
                self.set(d - 1, v);
            }
            CoerceS => {
                let a = self.get(d - 1);
                let v = self.call_checked(Import::coerce_string, &[a]);
                self.set(d - 1, v);
            }
            ConvertO => {
                let a = self.get(d - 1);
                let v = self.call_checked(Import::convert_o, &[a]);
                self.set(d - 1, v);
            }
            CoerceO => {
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, self.st(d - 1), abi::K_OBJECT);
                self.set(d - 1, v);
            }
            Coerce { index } => {
                let k = self.info.type_kind(index.0);
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, self.st(d - 1), k);
                self.set(d - 1, v);
            }
            // ---- control flow
            Jump { .. } => {
                let tb = self.blocks[&self.an.index_of[&ins.targets[0]]];
                self.b.ins().jump(tb, &[]);
            }
            IfTrue { .. } | IfFalse { .. } => {
                let a = self.get(d - 1);
                let t = self.truthy(a, self.st(d - 1));
                let target = self.an.index_of[&ins.targets[0]];
                if matches!(ins.op, IfTrue { .. }) {
                    self.cond_branch(t, target, i + 1);
                } else {
                    let n = self.b.ins().bxor_imm_s(t, 1);
                    self.cond_branch(n, target, i + 1);
                }
            }
            IfEq { .. } | IfNe { .. } | IfStrictEq { .. } | IfStrictNe { .. } => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let strict = matches!(ins.op, IfStrictEq { .. } | IfStrictNe { .. });
                let e = self.equals(a, self.st(d - 2), b, self.st(d - 1), strict);
                let c = if matches!(ins.op, IfNe { .. } | IfStrictNe { .. }) { self.b.ins().bxor_imm_s(e, 1) } else { e };
                let target = self.an.index_of[&ins.targets[0]];
                self.cond_branch(c, target, i + 1);
            }
            IfLt { .. } | IfNlt { .. } | IfGt { .. } | IfNgt { .. } | IfLe { .. } | IfNle { .. } | IfGe { .. }
            | IfNge { .. } => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let (a, b) = ((a, self.st(d - 2)), (b, self.st(d - 1)));
                // (x, y, want, negate)
                let (x, y, want, neg) = match &ins.op {
                    IfLt { .. } => (a, b, true, false),
                    IfNlt { .. } => (a, b, true, true),
                    IfGt { .. } => (b, a, true, false),
                    IfNgt { .. } => (b, a, true, true),
                    IfLe { .. } => (b, a, false, false),
                    IfNle { .. } => (b, a, false, true),
                    IfGe { .. } => (a, b, false, false),
                    _ => (a, b, false, true),
                };
                let c = self.compare(x.0, x.1, y.0, y.1, want);
                let c = if neg { self.b.ins().bxor_imm_s(c, 1) } else { c };
                let target = self.an.index_of[&ins.targets[0]];
                self.cond_branch(c, target, i + 1);
            }
            LookupSwitch(_) => {
                let idx = self.stack_i32(d - 1);
                let dflt = self.blocks[&self.an.index_of[&ins.targets[0]]];
                let cases: Vec<Block> = ins.targets[1..].iter().map(|t| self.blocks[&self.an.index_of[t]]).collect();
                let mut sw = cranelift_frontend::Switch::new();
                for (k, blk) in cases.iter().enumerate() {
                    sw.set_entry(k as u128, *blk);
                }
                let idx64 = self.b.ins().uextend(I64, idx);
                // negative indices go to default: treat as large unsigned
                sw.emit(&mut self.b, idx64, dflt);
            }
            ReturnVoid => {
                // what is declared a number is one, even so
                let v = match self.ret_kind {
                    abi::K_INT | abi::K_UINT => abi::int(0),
                    abi::K_NUMBER => abi::CANONICAL_NAN,
                    abi::K_BOOLEAN => abi::FALSE,
                    _ => abi::UNDEFINED,
                };
                let v = self.iconst(v as i64);
                self.leave(v);
            }
            ReturnValue => {
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, self.st(d - 1), self.ret_kind);
                self.leave(v);
            }
            Throw => {
                let a = self.get(d - 1);
                let r = self.call(Import::throw_value, &[a]);
                let exc = self.exc_block();
                let _ = r;
                self.b.ins().jump(exc, &[]);
            }
            // ---- properties
            GetProperty { index } => {
                let mn = self.iconst(index.0 as i64);
                if self.info.rt_ns(index.0) {
                    self.unsupported();
                } else if self.info.rt_name(index.0) {
                    // list[i]
                    let (o, n) = (self.get(d - 2), self.get(d - 1));
                    let (merge, slow) = self.fast_slow();
                    let p = self.list(o, self.st(d - 2), true, slow);
                    let e = self.element(p, n, self.st(d - 1), slow);
                    let v = self.load(e, 0);
                    let v = self.finish(merge, slow, v, Import::get_prop_rt, &[o, mn, n]);
                    self.set(d - 2, v);
                } else {
                    let (o, t) = (self.get(d - 1), self.st(d - 1));
                    if let Some(x) = self.ctx().constant(t, index.0) {
                        let v = self.iconst(abi::double(x) as i64);
                        self.set(d - 1, v);
                        return;
                    }
                    if let Some(f) = self.ctx().field(t, index.0) {
                        let v = self.get_field(o, t, f, index.0);
                        self.set(d - 1, v);
                        return;
                    }
                    let (c, pc) = self.next_prop_cache();
                    let (merge, slow) = self.fast_slow();
                    let v = if self.info.is_length(index.0) && !matches!(t, Ty::Inst(_)) {
                        // lists far more often than objects with such a slot
                        let p = self.list(o, t, true, slow);
                        let n = self.load(p, layout::OBJ_COUNT);
                        self.b.ins().bor_imm_s(n, INT_TAG_BITS)
                    } else {
                        let p = self.receiver(o, t, pc, layout::PC_GET, slow);
                        let slots = self.load(p, layout::OBJ_SLOTS);
                        let off = self.cached(pc, layout::PC_SLOT);
                        let at = self.b.ins().iadd(slots, off);
                        self.load(at, 0)
                    };
                    let v = self.finish(merge, slow, v, Import::get_prop, &[o, mn, c]);
                    self.set(d - 1, v);
                }
            }
            SetProperty { index } | InitProperty { index } => {
                let init = matches!(ins.op, InitProperty { .. });
                let mn = self.iconst(index.0 as i64);
                if self.info.rt_ns(index.0) {
                    self.unsupported();
                } else if self.info.rt_name(index.0) {
                    let (o, n, v) = (self.get(d - 3), self.get(d - 2), self.get(d - 1));
                    let imp = if init { Import::init_prop_rt } else { Import::set_prop_rt };
                    // array[i] = v, replacing an element
                    let (merge, slow) = self.fast_slow();
                    let p = self.list(o, self.st(d - 3), false, slow);
                    let e = self.element(p, n, self.st(d - 2), slow);
                    self.b.ins().store(MemFlagsData::trusted(), v, e, 0);
                    self.finish(merge, slow, v, imp, &[o, mn, n, v]);
                } else {
                    let (o, mut v) = (self.get(d - 2), self.get(d - 1));
                    let t = self.st(d - 2);
                    let mut tv = self.st(d - 1);
                    let field = self.ctx().field(t, index.0).filter(|f| init || !f.cnst);
                    if let Some(f) = field {
                        v = self.coerce_kind(v, tv, f.kind);
                        tv = tv.coerced(f.kind);
                        if self.slot_known(t) {
                            let slow = self.known_slow(t);
                            let p = self.known(o, t, slow);
                            let at = self.slot_addr(p, f.slot);
                            self.b.ins().store(MemFlagsData::trusted(), v, at.0, at.1);
                            if let Some(slow) = slow {
                                let imp = if init { Import::init_prop } else { Import::set_prop };
                                let merge = self.b.create_block();
                                self.b.ins().jump(merge, &[]);
                                self.enter(slow);
                                let (c, _) = self.next_prop_cache();
                                self.call_checked(imp, &[o, mn, v, c]);
                                self.b.ins().jump(merge, &[]);
                                self.enter(merge);
                            }
                            return;
                        }
                    }
                    let (c, pc) = self.next_prop_cache();
                    let imp = if init { Import::init_prop } else { Import::set_prop };
                    let (merge, slow) = self.fast_slow();
                    let p = self.receiver(o, t, pc, layout::PC_SET, slow);
                    // the value needs no conversion to the slot's type
                    let lo = self.cached(pc, layout::PC_LO);
                    let span = self.cached(pc, layout::PC_SPAN);
                    let x = self.b.ins().isub(v, lo);
                    let fits = self.b.ins().icmp(IntCC::UnsignedLessThan, x, span);
                    let hit = self.b.create_block();
                    self.b.append_block_param(hit, I64);
                    if matches!(tv, Ty::Int | Ty::Num) {
                        // an int for a Number: its double
                        let other = self.b.create_block();
                        self.b.ins().brif(fits, hit, &[v.into()], other, &[]);
                        self.enter(other);
                        let number = self.b.ins().icmp_imm_s(IntCC::Equal, span, FIRST_TAGGED);
                        let f = self.num_f64(v, tv);
                        let f = self.box_f64(f);
                        self.b.ins().brif(number, hit, &[f.into()], slow, &[]);
                    } else {
                        self.b.ins().brif(fits, hit, &[v.into()], slow, &[]);
                    }
                    self.enter(hit);
                    let x = self.b.block_params(hit)[0];
                    let slots = self.load(p, layout::OBJ_SLOTS);
                    let off = self.cached(pc, layout::PC_SLOT);
                    let at = self.b.ins().iadd(slots, off);
                    self.b.ins().store(MemFlagsData::trusted(), x, at, 0);
                    self.finish(merge, slow, v, imp, &[o, mn, v, c]);
                }
            }
            DeleteProperty { index } => {
                let mn = self.iconst(index.0 as i64);
                if self.info.rt_name(index.0) {
                    let (o, n) = (self.get(d - 2), self.get(d - 1));
                    let v = self.call_checked(Import::delete_prop_rt, &[o, mn, n]);
                    self.set(d - 2, v);
                } else {
                    let o = self.get(d - 1);
                    let v = self.call_checked(Import::delete_prop, &[o, mn]);
                    self.set(d - 1, v);
                }
            }
            FindProperty { index } | FindPropStrict { index } => {
                let strict = self.iconst(matches!(ins.op, FindPropStrict { .. }) as i64);
                let mn = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                if self.info.rt_name(index.0) {
                    let name = self.get(d - 1);
                    let v = self.call_checked(Import::find_prop_rt, &[p, n, self.env, mn, name, strict]);
                    self.set(d - 1, v);
                } else if let Some(v) = self.find_known(index.0) {
                    self.set(d, v);
                } else {
                    let (c, fc) = self.next_find_cache();
                    let v = self.found(fc, Import::find_prop, &[p, n, self.env, mn, strict, c]);
                    self.set(d, v);
                }
            }
            GetLex { index } => {
                let mn = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let lex = self.ty.lex(&self.ctx(), index.0);
                let v = match lex {
                    Lex::This(Member::Slot(f)) if self.slot_known(Ty::Inst(self.owner().unwrap())) => {
                        let o = self.find_known(index.0).unwrap();
                        self.get_field(o, Ty::Inst(self.owner().unwrap()), f, index.0)
                    }
                    Lex::Static(_, Member::Slot(f)) => {
                        let o = self.find_known(index.0).unwrap();
                        let p = self.obj_addr(o, Ty::Global).0;
                        self.slot(p, f.slot)
                    }
                    Lex::Math => self.builtin_object(layout::BUILTIN_MATH),
                    Lex::Number => self.builtin_object(layout::BUILTIN_NUMBER),
                    _ => {
                        let (c, mut fc) = self.next_find_cache();
                        if let Lex::Class(ci) = lex {
                            // one answer for all who ask for the class
                            fc = self.class_info(ci, layout::CI_LEX - layout::FC_VAL);
                        }
                        let v = self.found(fc, Import::get_lex, &[p, n, self.env, mn, c]);
                        match lex {
                            Lex::This(Member::Slot(f)) => self.make_kind(v, f.kind),
                            _ => v,
                        }
                    }
                };
                self.set(d, v);
            }
            FindDef { index } => {
                let mn = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let z = self.iconst(0);
                let strict = self.iconst(1);
                let (c, fc) = self.next_find_cache();
                let v = self.found(fc, Import::find_prop, &[p, z, z, mn, strict, c]);
                self.set(d, v);
            }
            CallProperty { index, num_args } | CallPropLex { index, num_args } | CallPropVoid { index, num_args }
            | ConstructProp { index, num_args } => {
                let argc = *num_args;
                let void = matches!(ins.op, CallPropVoid { .. });
                let construct = matches!(ins.op, ConstructProp { .. });
                let mn = self.iconst(index.0 as i64);
                let ac = self.iconst(argc as i64);
                if self.info.rt_ns(index.0) {
                    self.unsupported();
                } else if self.info.rt_name(index.0) {
                    let base = d - argc - 2;
                    let (o, name) = (self.get(base), self.get(base + 1));
                    let argv = self.args_ptr(base + 2, argc);
                    let imp = if construct { Import::construct_prop_rt } else { Import::call_prop_rt };
                    let v = self.call_checked(imp, &[o, mn, name, ac, argv]);
                    if !void {
                        self.set(base, v);
                    }
                } else {
                    let base = d - argc - 1;
                    let v = if construct {
                        let o = self.get(base);
                        let argv = self.args_ptr(base + 1, argc);
                        let (c, _) = self.next_prop_cache();
                        self.call_checked(Import::construct_prop, &[o, mn, ac, argv, c])
                    } else {
                        self.call_property(base, index.0, argc, void)
                    };
                    if !void {
                        self.set(base, v);
                    }
                }
            }
            CallSuper { index, num_args } | CallSuperVoid { index, num_args } => {
                let argc = *num_args;
                match self.owner() {
                    Some(cls) if !self.info.rt_name(index.0) && !self.info.rt_ns(index.0) => {
                        let base = d - argc - 1;
                        let o = self.get(base);
                        let argv = self.args_ptr(base + 1, argc);
                        let (ci, mn, ac) =
                            (self.iconst(cls as i64), self.iconst(index.0 as i64), self.iconst(argc as i64));
                        let v = self.call_checked(Import::call_super, &[o, ci, mn, ac, argv]);
                        if matches!(ins.op, CallSuper { .. }) {
                            self.set(base, v);
                        }
                    }
                    _ => self.unsupported(),
                }
            }
            GetSuper { index } | SetSuper { index } => match self.owner() {
                Some(cls) if !self.info.rt_name(index.0) && !self.info.rt_ns(index.0) => {
                    let (ci, mn) = (self.iconst(cls as i64), self.iconst(index.0 as i64));
                    if matches!(ins.op, GetSuper { .. }) {
                        let o = self.get(d - 1);
                        let v = self.call_checked(Import::get_super, &[o, ci, mn]);
                        self.set(d - 1, v);
                    } else {
                        let (o, v) = (self.get(d - 2), self.get(d - 1));
                        self.call_checked(Import::set_super, &[o, ci, mn, v]);
                    }
                }
                _ => self.unsupported(),
            },
            GetSlot { index } => {
                let o = self.get(d - 1);
                let s = self.iconst(*index as i64);
                let v = self.call_checked(Import::get_slot, &[o, s]);
                self.set(d - 1, v);
            }
            SetSlot { index } => {
                let (o, v) = (self.get(d - 2), self.get(d - 1));
                let s = self.iconst(*index as i64);
                self.call_checked(Import::set_slot, &[o, s, v]);
            }
            GetGlobalSlot { index } => {
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let g = self.call(Import::global_scope, &[p, n, self.env]);
                let s = self.iconst(*index as i64);
                let v = self.call_checked(Import::get_slot, &[g, s]);
                self.set(d, v);
            }
            SetGlobalSlot { index } => {
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let g = self.call(Import::global_scope, &[p, n, self.env]);
                let s = self.iconst(*index as i64);
                let v = self.get(d - 1);
                self.call_checked(Import::set_slot, &[g, s, v]);
            }
            // ---- calls & construction
            Call { num_args } => {
                let argc = *num_args;
                let base = d - argc - 2;
                let (f, this) = (self.get(base), self.get(base + 1));
                let argv = self.args_ptr(base + 2, argc);
                let ac = self.iconst(argc as i64);
                let v = self.call_checked(Import::call, &[f, this, ac, argv]);
                self.set(base, v);
            }
            Construct { num_args } => {
                let argc = *num_args;
                let base = d - argc - 1;
                let f = self.get(base);
                let argv = self.args_ptr(base + 1, argc);
                let ac = self.iconst(argc as i64);
                let v = self.call_checked(Import::construct, &[f, ac, argv]);
                self.set(base, v);
            }
            ConstructSuper { num_args } => match self.owner() {
                Some(cls) => {
                    let argc = *num_args;
                    let base = d - argc - 1;
                    let o = self.get(base);
                    let argv = self.args_ptr(base + 1, argc);
                    let (ci, ac) = (self.iconst(cls as i64), self.iconst(argc as i64));
                    self.call_checked(Import::construct_super, &[o, ci, ac, argv]);
                }
                None => self.unsupported(),
            },
            ApplyType { num_types } => {
                let n = *num_types;
                let base = d - n - 1;
                let f = self.get(base);
                let argv = self.args_ptr(base + 1, n);
                let ac = self.iconst(n as i64);
                let v = self.call_checked(Import::apply_type, &[f, ac, argv]);
                self.set(base, v);
            }
            NewObject { num_args } => {
                let base = d - 2 * num_args;
                let p = self.args_ptr(base, 2 * num_args);
                let n = self.iconst(*num_args as i64);
                let v = self.call_checked(Import::new_object, &[p, n]);
                self.set(base, v);
            }
            NewArray { num_args } => {
                let base = d - num_args;
                let p = self.args_ptr(base, *num_args);
                let n = self.iconst(*num_args as i64);
                let v = self.call_checked(Import::new_array, &[p, n]);
                self.set(base, v);
            }
            NewActivation => {
                let m = self.iconst(self.method_index as i64);
                let v = self.call_checked(Import::new_activation, &[m]);
                self.set(d, v);
            }
            NewCatch { index } => {
                let m = self.iconst(self.method_index as i64);
                let e = self.iconst(index.0 as i64);
                let v = self.call_checked(Import::new_catch, &[m, e]);
                self.set(d, v);
            }
            NewFunction { index } => {
                let m = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let v = self.call_checked(Import::new_function, &[m, p, n, self.env]);
                self.set(d, v);
            }
            NewClass { index } => {
                let c = self.iconst(index.0 as i64);
                let base = self.get(d - 1);
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let v = self.call_checked(Import::new_class, &[c, base, p, n, self.env]);
                self.set(d - 1, v);
            }
            // ---- iteration
            HasNext => {
                let (o, ix) = (self.get(d - 2), self.get(d - 1));
                let v = self.call_checked(Import::has_next, &[o, ix]);
                self.set(d - 2, v);
            }
            HasNext2 { object_register, index_register } => {
                let o = self.local(*object_register);
                let ix = self.local(*index_register);
                self.b.ins().stack_store(I64, o, self.tmp_slot, 0);
                self.b.ins().stack_store(I64, ix, self.tmp_slot, 8);
                let po = self.b.ins().stack_addr(I64, self.tmp_slot, 0);
                let pi = self.b.ins().stack_addr(I64, self.tmp_slot, 8);
                let v = self.call_checked(Import::has_next2, &[po, pi]);
                let no = self.b.ins().stack_load(I64, I64, self.tmp_slot, 0);
                let ni = self.b.ins().stack_load(I64, I64, self.tmp_slot, 8);
                self.set_local(*object_register, no);
                self.set_local(*index_register, ni);
                self.set(d, v);
            }
            NextName | NextValue => {
                let (o, ix) = (self.get(d - 2), self.get(d - 1));
                let imp = if matches!(ins.op, NextName) { Import::next_name } else { Import::next_value };
                let v = self.call_checked(imp, &[o, ix]);
                self.set(d - 2, v);
            }
            // XML, alchemy memory ops, namespaces, callmethod/callstatic: not used by this game
            _ => self.unsupported(),
        }
    }

    /// The next property cache: its index and its place.
    fn next_prop_cache(&mut self) -> (Value, Cache) {
        let c = self.prop_cache;
        self.prop_cache += 1;
        (self.iconst(c as i64), self.cache(NS_PROP_CACHE, c, layout::PC_SIZE))
    }

    fn next_find_cache(&mut self) -> (Value, Cache) {
        let c = self.find_cache;
        self.find_cache += 1;
        (self.iconst(c as i64), self.cache(NS_FIND_CACHE, c, layout::FC_SIZE))
    }

    /// A scope lookup: the answer in cache `fc` if it has one for good,
    /// else the import's.
    fn found(&mut self, fc: Cache, imp: Import, args: &[Value]) -> Value {
        let (merge, slow) = self.fast_slow();
        let v = self.cached(fc, layout::FC_VAL);
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, v, EXC);
        let hit = self.b.create_block();
        self.b.ins().brif(none, slow, &[], hit, &[]);
        self.enter(hit);
        self.finish(merge, slow, v, imp, args)
    }

    // ------------------------------------------------------------ the game's own classes

    fn ctx(&self) -> Ctx<'a> {
        Ctx { info: self.info, owner: self.owner() }
    }

    /// Where class `ci` is described, `field` bytes in.
    fn class_info(&mut self, ci: u32, field: i32) -> Cache {
        let mut c = self.cache(NS_CLASS, ci, layout::CI_SIZE);
        c.at += field;
        c
    }

    fn builtin_object(&mut self, which: u32) -> Value {
        let c = self.class_info(self.info.classes.len() as u32 + which, layout::CI_OBJ);
        self.cached(c, 0)
    }

    /// The fields of a value of type `t` are where the translator worked
    /// out, once it is made sure that it is what it is declared as.
    fn slot_known(&self, t: Ty) -> bool {
        match t {
            Ty::Inst(c) => self.info.classes.slots_known(c),
            Ty::Of(c) => self.info.classes.slots_known(c) && self.info.classes.is_final(c),
            Ty::Cls(_) => true,
            _ => false,
        }
    }

    /// The block for values that are not what they are declared as (none:
    /// the value is known to be).
    fn known_slow(&mut self, t: Ty) -> Option<Block> {
        (!matches!(t, Ty::Inst(_))).then(|| self.cold_block())
    }

    /// The address of `o`, going on in a new block if it is what its type
    /// (see slot_known) says, else in `slow`.
    fn known(&mut self, o: Value, t: Ty, slow: Option<Block>) -> Value {
        let (p, ok) = match (t, slow) {
            (Ty::Of(c), Some(slow)) => {
                let (p, is_obj) = self.obj_addr(o, t);
                let check = self.b.create_block();
                self.b.ins().brif(is_obj.unwrap(), check, &[], slow, &[]);
                self.enter(check);
                let class = self.load(p, layout::OBJ_CLASS);
                let want = self.class_info(c, layout::CI_CLASS);
                let want = self.cached(want, 0);
                (p, self.b.ins().icmp(IntCC::Equal, class, want))
            }
            (Ty::Cls(c), Some(_)) => {
                let want = self.class_info(c, layout::CI_OBJ);
                let want = self.cached(want, 0);
                (self.obj_addr(o, Ty::Global).0, self.b.ins().icmp(IntCC::Equal, o, want))
            }
            _ => return self.obj_addr(o, Ty::Global).0,
        };
        let hit = self.b.create_block();
        self.b.ins().brif(ok, hit, &[], slow.unwrap(), &[]);
        self.enter(hit);
        p
    }

    fn slot_addr(&mut self, p: Value, slot: u32) -> (Value, i32) {
        (self.load(p, layout::OBJ_SLOTS), slot as i32 * 8)
    }

    fn slot(&mut self, p: Value, slot: u32) -> Value {
        let (a, off) = self.slot_addr(p, slot);
        self.load(a, off)
    }

    /// `v` as a value of kind `kind`: types say so whatever was read.
    fn make_kind(&mut self, v: Value, kind: u8) -> Value {
        match kind {
            abi::K_INT | abi::K_UINT | abi::K_NUMBER | abi::K_BOOLEAN => self.coerce(v, kind),
            _ => v,
        }
    }

    /// coerce_kind for any kind and an unknown value.
    fn coerce(&mut self, v: Value, kind: u8) -> Value {
        if kind == abi::K_UINT {
            let k = self.iconst(kind as i64);
            return self.call_checked(Import::coerce_kind, &[v, k]);
        }
        self.coerce_kind(v, Ty::Any, kind)
    }

    /// `v` needs no conversion to `kind` (None: never checked).
    fn fits(&mut self, v: Value, kind: u8) -> Option<Value> {
        Some(match kind {
            abi::K_INT => self.tag_is(v, abi::TAG_INT),
            abi::K_UINT => self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, v, NOT_NUMBER),
            abi::K_NUMBER => self.is_double(v),
            abi::K_BOOLEAN => self.tag_is(v, abi::TAG_BOOL),
            _ => return None,
        })
    }

    /// As finish(), for a value declared to be of `kind`: the slow path
    /// converts what it gets to it, and so (`sure`: it needs no check) does
    /// the fast one.
    #[allow(clippy::too_many_arguments)]
    fn finish_as(&mut self, merge: Block, slow: Block, v: Value, sure: bool, kind: u8, imp: Import, args: &[Value]) -> Value {
        let fits = if sure { None } else { self.fits(v, kind) };
        match fits {
            Some(ok) => {
                let odd = self.cold_block();
                self.b.ins().brif(ok, merge, &[v.into()], odd, &[]);
                self.enter(odd);
                let v = self.make_kind(v, kind);
                self.b.ins().jump(merge, &[v.into()]);
            }
            None => {
                self.b.ins().jump(merge, &[v.into()]);
            }
        }
        self.enter(slow);
        let r = self.call_checked(imp, args);
        let r = self.make_kind(r, kind);
        self.b.ins().jump(merge, &[r.into()]);
        self.enter(merge);
        self.b.block_params(merge)[0]
    }

    /// Field `f` (property `mn`) of `o`.
    fn get_field(&mut self, o: Value, t: Ty, f: Field, mn: u32) -> Value {
        if self.slot_known(t) {
            let Some(slow) = self.known_slow(t) else {
                let p = self.known(o, t, None);
                return self.slot(p, f.slot);
            };
            let merge = self.b.create_block();
            self.b.append_block_param(merge, I64);
            let (c, _) = self.next_prop_cache();
            let mn = self.iconst(mn as i64);
            let p = self.known(o, t, Some(slow));
            let v = self.slot(p, f.slot);
            return self.finish_as(merge, slow, v, true, f.kind, Import::get_prop, &[o, mn, c]);
        }
        let (c, pc) = self.next_prop_cache();
        let mn = self.iconst(mn as i64);
        let (merge, slow) = self.fast_slow();
        let p = self.receiver(o, t, pc, layout::PC_GET, slow);
        let slots = self.load(p, layout::OBJ_SLOTS);
        let off = self.cached(pc, layout::PC_SLOT);
        let at = self.b.ins().iadd(slots, off);
        let v = self.load(at, 0);
        self.finish_as(merge, slow, v, false, f.kind, Import::get_prop, &[o, mn, c])
    }

    /// The object a search for `mn` finds, where that is clear ahead.
    fn find_known(&mut self, mn: u32) -> Option<Value> {
        match self.ty.lex(&self.ctx(), mn) {
            Lex::This(_) => {
                let owner = Ty::Inst(self.owner()?);
                if self.lt(0) == owner {
                    return Some(self.local(0));
                }
                let at = self.ty.scopes.iter().position(|s| *s == owner)?;
                Some(self.b.ins().stack_load(I64, I64, self.sc_slot, at as i32 * 8))
            }
            Lex::Static(c, _) => {
                let c = self.class_info(c, layout::CI_OBJ);
                Some(self.cached(c, 0))
            }
            Lex::Math | Lex::Number | Lex::Global => Some(self.builtin_object(layout::BUILTIN_GLOBAL)),
            _ => None,
        }
    }

    fn method_ref(&mut self, m: u32) -> FuncRef {
        if let Some(&f) = self.methods.get(&m) {
            return f;
        }
        let signature = self.method_sig();
        let name = self.b.func.declare_imported_user_function(UserExternalName::new(NS_METHOD, m));
        let f = self.b.import_function(ExtFuncData { name: ExternalName::user(name), signature, colocated: false, patchable: false });
        self.methods.insert(m, f);
        f
    }

    /// Call property `mn` of stack entry `base` with the `argc` after it.
    fn call_property(&mut self, base: u32, mn: u32, argc: u32, void: bool) -> Value {
        let (o, t) = (self.get(base), self.st(base));
        let ctx = self.ctx();
        if let Some(b) = ctx.builtin(t, mn, argc) {
            return self.builtin(b, base + 1);
        }
        let mi = self.iconst(mn as i64);
        let ac = self.iconst(argc as i64);
        if let Some(class) = ctx.cast(t, mn, argc) {
            // Monster(x): x, if it is one
            let x = self.get(base + 1);
            let (merge, slow) = self.fast_slow();
            let (p, is_obj) = self.obj_addr(x, Ty::Any);
            let check = self.b.create_block();
            self.b.ins().brif(is_obj.unwrap(), check, &[], slow, &[]);
            self.enter(check);
            let have = self.load(p, layout::OBJ_CLASS);
            let want = self.class_info(class, layout::CI_CLASS);
            let want = self.cached(want, 0);
            let ok = self.b.ins().icmp(IntCC::Equal, have, want);
            self.b.ins().brif(ok, merge, &[x.into()], slow, &[]);
            self.enter(slow);
            let (c, _) = self.next_prop_cache();
            let argv = self.args_ptr(base + 1, argc);
            let r = self.call_checked(Import::call_prop, &[o, mi, ac, argv, c]);
            self.b.ins().jump(merge, &[r.into()]);
            self.enter(merge);
            return self.b.block_params(merge)[0];
        }
        // what the method is declared to return (if it counts)
        let mut after = self.ty.clone();
        after.step(&ctx, &Op::CallProperty { index: swf::avm2::types::Index::new(mn), num_args: argc });
        let kind = match after.stack.last() {
            Some(Ty::Int) if !void => abi::K_INT,
            Some(Ty::Num) if !void => abi::K_UINT,
            Some(Ty::Dbl) if !void => abi::K_NUMBER,
            Some(Ty::Bool) if !void => abi::K_BOOLEAN,
            _ => abi::K_ANY,
        };
        let sure_of = match t {
            Ty::Inst(_) | Ty::Cls(_) => true,
            Ty::Of(c) => self.info.classes.is_final(c),
            _ => false,
        };
        if let Some((m, declared_in, true)) = ctx.method(t, mn).filter(|_| sure_of) {
            if self.info.analyses[m as usize].is_some() {
                let slow = self.known_slow(t);
                self.known(o, t, slow);
                let inline = self.can_inline(m, t, argc);
                let v = if inline {
                    self.inline(m, o, t, base + 1, argc)
                } else {
                    let argv = self.args_ptr(base + 1, argc);
                    let env = self.class_info(declared_in, layout::CI_SCOPE);
                    let env = self.cached(env, 0);
                    let f = self.method_ref(m);
                    let call = self.b.ins().call(f, &[env, o, ac, argv]);
                    let r = self.b.inst_results(call)[0];
                    self.check(r);
                    r
                };
                let Some(slow) = slow else { return v };
                let merge = self.b.create_block();
                self.b.append_block_param(merge, I64);
                self.b.ins().jump(merge, &[v.into()]);
                self.enter(slow);
                let argv = self.args_ptr(base + 1, argc);
                let (c, _) = self.next_prop_cache();
                let r = self.call_checked(Import::call_prop, &[o, mi, ac, argv, c]);
                let r = self.make_kind(r, kind);
                self.b.ins().jump(merge, &[r.into()]);
                self.enter(merge);
                return self.b.block_params(merge)[0];
            }
        }
        // a method found before: straight to its code
        let argv = self.args_ptr(base + 1, argc);
        let (c, pc) = self.next_prop_cache();
        let (merge, slow) = self.fast_slow();
        self.receiver(o, t, pc, layout::PC_CALL, slow);
        let code = self.cached(pc, layout::PC_CODE);
        let env = self.cached(pc, layout::PC_ENV);
        let sig = self.method_sig();
        let call = self.b.ins().call_indirect(sig, code, &[env, o, ac, argv]);
        let r = self.b.inst_results(call)[0];
        self.check(r);
        self.finish_as(merge, slow, r, false, kind, Import::call_prop, &[o, mi, ac, argv, c])
    }

    // ------------------------------------------------------------ built-in functions

    fn modulo(&mut self, a: Value, b: Value) -> Value {
        // whole numbers: a >= 0 (not -0), b > 0
        let (merge, slow) = self.fast_slow();
        let (ba, bb) = (self.box_f64(a), self.box_f64(b));
        let ia = self.b.ins().fcvt_to_sint_sat(I32, a);
        let ib = self.b.ins().fcvt_to_sint_sat(I32, b);
        let back = self.b.ins().fcvt_from_sint(F64, ia);
        let back = self.box_f64(back);
        let wa = self.b.ins().icmp(IntCC::Equal, back, ba);
        let back = self.b.ins().fcvt_from_sint(F64, ib);
        let back = self.box_f64(back);
        let wb = self.b.ins().icmp(IntCC::Equal, back, bb);
        let pa = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, ia, 0);
        let pb = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, ib, 0);
        let x = self.b.ins().band(wa, wb);
        let y = self.b.ins().band(pa, pb);
        let ok = self.b.ins().band(x, y);
        let fast = self.b.create_block();
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.enter(fast);
        let r = self.b.ins().urem(ia, ib);
        let r = self.b.ins().fcvt_from_sint(F64, r);
        let r = self.box_f64(r);
        self.b.ins().jump(merge, &[r.into()]);
        self.enter(slow);
        let r = self.call(Import::fmod, &[ba, bb]);
        self.b.ins().jump(merge, &[r.into()]);
        self.enter(merge);
        self.b.block_params(merge)[0]
    }

    /// Built-in `f` of the stack entries from `at` on.
    fn builtin(&mut self, f: Builtin, at: u32) -> Value {
        match f {
            Builtin::ToInt => {
                let i = self.stack_i32(at);
                return self.box_int(i);
            }
            Builtin::ToUint => {
                let i = self.stack_i32(at);
                return self.uint_box(i);
            }
            Builtin::ToBoolean => {
                let (v, t) = (self.get(at), self.st(at));
                let b = self.truthy(v, t);
                return self.box_bool(b);
            }
            Builtin::Random => return self.call(Import::math_random, &[]),
            _ => {}
        }
        let x = self.stack_f64(at);
        let r = match f {
            Builtin::ToNumber => x,
            Builtin::IsNaN => {
                let n = self.b.ins().fcmp(FloatCC::Unordered, x, x);
                return self.box_bool(n);
            }
            Builtin::Abs => self.b.ins().fabs(x),
            Builtin::Ceil => self.b.ins().ceil(x),
            Builtin::Floor => self.b.ins().floor(x),
            Builtin::Round => {
                let half = self.b.ins().f64const(0.5);
                let y = self.b.ins().fadd(x, half);
                self.b.ins().floor(y)
            }
            Builtin::Sqrt => self.b.ins().sqrt(x),
            Builtin::Max | Builtin::Min => {
                let y = self.stack_f64(at + 1);
                if f == Builtin::Max {
                    self.b.ins().fmax(x, y)
                } else {
                    self.b.ins().fmin(x, y)
                }
            }
            Builtin::Fn1(imp) => {
                let x = self.box_f64(x);
                return self.call(imp, &[x]);
            }
            Builtin::Fn2(imp) => {
                let y = self.stack_f64(at + 1);
                let (x, y) = (self.box_f64(x), self.box_f64(y));
                return self.call(imp, &[x, y]);
            }
            _ => unreachable!(),
        };
        self.box_f64(r)
    }

    // ------------------------------------------------------------ methods translated in place

    /// The method returns `v`.
    fn leave(&mut self, v: Value) {
        match self.inline_to {
            Some(b) => self.b.ins().jump(b, &[v.into()]),
            None => self.b.ins().return_(&[v]),
        };
    }

    /// Method `m`, called on a `t` with `argc` arguments, is small and does
    /// nothing that could throw or call further.
    fn can_inline(&self, m: u32, t: Ty, argc: u32) -> bool {
        use Op::*;
        if self.inline_to.is_some() {
            return false;
        }
        let info = self.info;
        let method = &info.abc.methods[m as usize];
        let Some(an) = &info.analyses[m as usize] else { return false };
        let body = &info.abc.method_bodies[method.body.unwrap().0 as usize];
        let t = match t {
            Ty::Of(c) => Ty::Inst(c),
            t => t,
        };
        let flags = swf::avm2::types::MethodFlags::NEED_REST | swf::avm2::types::MethodFlags::NEED_ARGUMENTS | swf::avm2::types::MethodFlags::NEED_ACTIVATION;
        if argc as usize != method.params.len() || !body.exceptions.is_empty() || method.flags.intersects(flags) || body.num_locals <= argc {
            return false;
        }
        let work = an.insns.iter().filter(|i| !matches!(i.op, Debug { .. } | DebugLine { .. } | DebugFile { .. } | Label | Nop | Pop | Dup | GetLocal { .. }));
        if work.count() > MAX_INLINE {
            return false;
        }
        let ctx = Ctx { info, owner: info.owner_class[m as usize] };
        let flow = types::flow(&ctx, an, self.entry_types(m, t), &[]);
        let mut st = State { locals: vec![], stack: vec![], scopes: vec![] };
        for (i, ins) in an.insns.iter().enumerate() {
            if an.depth[i].is_none() {
                continue;
            }
            if let Some(s) = flow.get(&i) {
                st = s.clone();
            }
            let at = |k: usize| st.stack.get(st.stack.len().wrapping_sub(k)).copied().unwrap_or(Ty::Any);
            let simple = |t: Ty| t.is_num() || t == Ty::Bool;
            // no loops
            if ins.targets.iter().any(|t| *t <= ins.pos) {
                return false;
            }
            let to = |t: Ty, kind: u8| match kind {
                abi::K_ANY | abi::K_OBJECT => true,
                abi::K_STRING => matches!(t, Ty::Str | Ty::Null),
                _ => simple(t),
            };
            let ok = match &ins.op {
                GetLocal { .. } | SetLocal { .. } | Kill { .. } | PushByte { .. } | PushShort { .. } | PushInt { .. } | PushUint { .. }
                | PushDouble { .. } | PushNaN | PushNull | PushTrue | PushFalse | Dup | Swap | Pop | CoerceA | Label | Nop | Debug { .. }
                | DebugLine { .. } | DebugFile { .. } | PushScope | PopScope | Jump { .. } | ReturnVoid | IfTrue { .. } | IfFalse { .. }
                | Not | ConvertB | CoerceB => true,
                ReturnValue => to(at(1), info.type_kind(method.return_type.0)),
                Add | Subtract | Multiply | Divide | Modulo | LessThan | LessEquals | GreaterThan | GreaterEquals | IfLt { .. } | IfNlt { .. }
                | IfGt { .. } | IfNgt { .. } | IfLe { .. } | IfNle { .. } | IfGe { .. } | IfNge { .. } | BitAnd | BitOr | BitXor | LShift
                | RShift | AddI | SubtractI | MultiplyI => at(1).is_num() && at(2).is_num(),
                Equals | StrictEquals | IfEq { .. } | IfNe { .. } | IfStrictEq { .. } | IfStrictNe { .. } => {
                    at(1).is_num() && at(2).is_num() || at(1) == Ty::Bool && at(2) == Ty::Bool || at(1) == Ty::Null || at(2) == Ty::Null
                }
                Negate | Increment | Decrement | IncrementI | DecrementI | NegateI | BitNot | ConvertD | CoerceD | ConvertI | CoerceI => at(1).is_num(),
                GetProperty { index } => {
                    ctx.constant(at(1), index.0).is_some()
                        || matches!(at(1), Ty::Inst(_)) && self.slot_known(at(1)) && ctx.field(at(1), index.0).is_some()
                }
                SetProperty { index } | InitProperty { index } => {
                    matches!(at(2), Ty::Inst(_))
                        && self.slot_known(at(2))
                        && ctx.field(at(2), index.0).is_some_and(|f| !f.cnst && to(at(1), f.kind))
                }
                GetLex { index } => matches!(st.lex(&ctx, index.0), Lex::Math),
                CallProperty { index, num_args } => {
                    let n = *num_args as usize;
                    ctx.builtin(at(n + 1), index.0, *num_args).is_some() && (1..=n).all(|k| simple(at(k)))
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            st.step(&ctx, &ins.op);
        }
        true
    }

    /// What the locals of method `m` hold when it starts, called on a `this`.
    fn entry_types(&self, m: u32, this: Ty) -> Vec<Ty> {
        let method = &self.info.abc.methods[m as usize];
        let body = &self.info.abc.method_bodies[method.body.unwrap().0 as usize];
        let ctx = Ctx { info: self.info, owner: self.info.owner_class[m as usize] };
        let mut l = vec![Ty::Any; body.num_locals.max(1) as usize];
        l[0] = this;
        for (p, param) in method.params.iter().enumerate() {
            if let Some(x) = l.get_mut(p + 1) {
                *x = ctx.declared(param.kind.0, Ty::Any);
            }
        }
        l
    }

    /// Translate method `m` here (see can_inline), called on `this` with
    /// the stack entries from `args` on. Returns its result.
    fn inline(&mut self, m: u32, this: Value, t: Ty, args: u32, argc: u32) -> Value {
        let info = self.info;
        let method = &info.abc.methods[m as usize];
        let an = info.analyses[m as usize].as_ref().unwrap();
        // conversions may throw: in the caller's name, as the call would
        let mut vals = vec![this];
        for k in 0..argc {
            let (v, tv) = (self.get(args + k), self.st(args + k));
            vals.push(self.coerce_kind(v, tv, info.type_kind(method.params[k as usize].kind.0)));
        }
        let t = match t {
            Ty::Of(c) => Ty::Inst(c),
            t => t,
        };
        let entry = self.entry_types(m, t);
        let ctx = Ctx { info, owner: info.owner_class[m as usize] };
        let flow = types::flow(&ctx, an, entry.clone(), &[]);

        let to = self.b.create_block();
        self.b.append_block_param(to, I64);
        let undef = self.iconst(UNDEF);
        let vars = |s: &mut Self, n: usize| -> Vec<Variable> {
            (0..n)
                .map(|_| {
                    let v = s.b.declare_var(I64);
                    s.b.def_var(v, undef);
                    v
                })
                .collect()
        };
        let locals = vars(self, entry.len());
        let stack = vars(self, an.max_stack.max(1) as usize);
        for (l, v) in locals.iter().zip(&vals) {
            self.b.def_var(*l, *v);
        }
        let locals = std::mem::replace(&mut self.locals, locals);
        let stack = std::mem::replace(&mut self.stack, stack);
        let blocks = std::mem::take(&mut self.blocks);
        let outer = (self.an, self.method_index, self.ret_kind);
        let ty = std::mem::replace(&mut self.ty, State { locals: entry, stack: vec![], scopes: vec![] });
        self.an = an;
        self.method_index = m;
        self.ret_kind = if method.return_type.0 == 0 { abi::K_ANY } else { info.type_kind(method.return_type.0) };
        self.inline_to = Some(to);

        self.body(&flow);

        (self.an, self.method_index, self.ret_kind) = outer;
        self.inline_to = None;
        self.locals = locals;
        self.stack = stack;
        self.blocks = blocks;
        self.ty = ty;
        self.enter(to);
        self.b.block_params(to)[0]
    }

    /// Translate the instructions of the current method, whose blocks begin
    /// with the types in `flow`.
    fn body(&mut self, flow: &BTreeMap<usize, State>) {
        let an = self.an;
        // blocks for every branch/handler target
        // (and for the code after conditional branches)
        for i in types::leaders(an) {
            let blk = self.b.create_block();
            self.blocks.insert(i, blk);
        }
        let first = self.blocks[&0];
        self.b.ins().jump(first, &[]);
        let mut open = false;
        for i in 0..an.insns.len() {
            if an.depth[i].is_none() {
                continue;
            }
            if let Some(&blk) = self.blocks.get(&i) {
                if open {
                    self.b.ins().jump(blk, &[]);
                }
                self.b.switch_to_block(blk);
                open = true;
                if let Some(s) = flow.get(&i) {
                    self.ty = s.clone();
                }
            }
            if !open {
                continue;
            }
            self.emit(i);
            let op = &an.insns[i].op;
            let ctx = self.ctx();
            self.ty.step(&ctx, op);
            if analyze::is_terminator(op) || !an.insns[i].targets.is_empty() {
                open = false;
            }
        }
        if open {
            let u = self.iconst(UNDEF);
            self.leave(u);
        }
    }

    fn method_sig(&mut self) -> SigRef {
        if let Some(s) = self.method_sig {
            return s;
        }
        let s = self.b.import_signature(method_signature(self.cc));
        self.method_sig = Some(s);
        s
    }
}

/// Translate one method body into a Cranelift function.
#[allow(clippy::too_many_arguments)]
pub fn translate(
    info: &ModuleInfo,
    method_index: u32,
    an: &Analysis,
    cc: CallConv,
    prop_cache_base: u32,
    find_cache_base: u32,
    fctx: &mut FunctionBuilderContext,
    frontend: cranelift_codegen::isa::TargetFrontendConfig,
) -> Function {
    let abc = info.abc;
    let method = &abc.methods[method_index as usize];
    let body = &abc.method_bodies[method.body.unwrap().0 as usize];
    let mut func = Function::with_name_signature(UserFuncName::user(1, method_index), method_signature(cc));
    let b = FunctionBuilder::new(&mut func, fctx);
    let nlocals = body.num_locals.max(1) as usize;
    let max_stack = an.max_stack.max(1);
    let max_scope = an.max_scope.max(1);
    let mut tx = Tx {
        b,
        info,
        an,
        method_index,
        exceptions: &body.exceptions,
        cc,
        locals: vec![],
        stack: vec![],
        sc_slot: StackSlot::from_u32(0),
        arg_slot: StackSlot::from_u32(0),
        tmp_slot: StackSlot::from_u32(0),
        env: Value::from_u32(0),
        imports: BTreeMap::new(),
        methods: BTreeMap::new(),
        sigs: BTreeMap::new(),
        method_sig: None,
        tables: BTreeMap::new(),
        blocks: BTreeMap::new(),
        dispatch: BTreeMap::new(),
        no_handler_block: None,
        cur_pos: 0,
        prop_cache: prop_cache_base,
        find_cache: find_cache_base,
        ret_kind: info.type_kind(method.return_type.0),
        ty: State { locals: vec![Ty::Any; nlocals], stack: Vec::new(), scopes: Vec::new() },
        inline_to: None,
    };
    if method.return_type.0 == 0 {
        tx.ret_kind = abi::K_ANY;
    }
    tx.sc_slot = tx.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, max_scope * 8, 3));
    tx.arg_slot = tx.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, max_stack * 8 + 8, 3));
    tx.tmp_slot = tx.b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 16, 3));
    for _ in 0..nlocals {
        let v = tx.b.declare_var(I64);
        tx.locals.push(v);
    }
    for _ in 0..max_stack {
        let v = tx.b.declare_var(I64);
        tx.stack.push(v);
    }

    let entry = tx.b.create_block();
    tx.b.append_block_params_for_function_params(entry);
    tx.b.switch_to_block(entry);
    tx.b.seal_block(entry);
    let params = tx.b.block_params(entry).to_vec();
    let (env, this, argc, argv) = (params[0], params[1], params[2], params[3]);
    tx.env = env;
    // all variables must be defined on entry
    let undef = tx.iconst(UNDEF);
    for k in 0..nlocals {
        tx.set_local(k as u32, undef);
    }
    for k in 0..max_stack as usize {
        tx.b.def_var(tx.stack[k], undef);
    }
    tx.set_local(0, this);

    // parameters
    let nparams = method.params.len();
    for (p, param) in method.params.iter().enumerate() {
        if p + 1 >= nlocals {
            break;
        }
        let kind = info.type_kind(param.kind.0);
        let have = tx.b.create_block();
        let missing = tx.b.create_block();
        let merge = tx.b.create_block();
        tx.b.append_block_param(merge, I64);
        let cond = tx.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, argc, p as i64);
        tx.b.ins().brif(cond, have, &[], missing, &[]);
        tx.b.switch_to_block(have);
        tx.b.seal_block(have);
        let v = tx.b.ins().load(I64, MemFlagsData::trusted(), argv, (p * 8) as i32);
        tx.b.ins().jump(merge, &[v.into()]);
        tx.b.switch_to_block(missing);
        tx.b.seal_block(missing);
        let dv = match &param.default_value {
            Some(dv) => tx.default_value(dv),
            None => tx.iconst(UNDEF),
        };
        tx.b.ins().jump(merge, &[dv.into()]);
        tx.b.switch_to_block(merge);
        tx.b.seal_block(merge);
        let raw = tx.b.block_params(merge)[0];
        tx.cur_pos = 0;
        let v = tx.coerce_kind(raw, Ty::Any, kind);
        tx.ty.locals[p + 1] = tx.ctx().declared(param.kind.0, Ty::Any);
        tx.set_local(p as u32 + 1, v);
    }
    let flags = method.flags;
    use swf::avm2::types::MethodFlags;
    if flags.intersects(MethodFlags::NEED_REST | MethodFlags::NEED_ARGUMENTS) && nparams + 1 < nlocals {
        let from = if flags.contains(MethodFlags::NEED_REST) { nparams } else { 0 };
        let f = tx.iconst(from as i64);
        let a = tx.call_checked(Import::make_arguments, &[argc, argv, f]);
        tx.set_local(nparams as u32 + 1, a);
        tx.ty.locals[nparams + 1] = Ty::Any;
    }
    tx.ty.locals[0] = info.this_type(method_index);
    let handlers: Vec<usize> = body.exceptions.iter().map(|e| an.index_of[&e.target_offset]).collect();
    let flow = types::flow(&tx.ctx(), an, tx.ty.locals.clone(), &handlers);
    tx.body(&flow);
    tx.emit_exception_blocks();
    tx.b.seal_all_blocks();
    tx.b.finalize(frontend);
    func
}
