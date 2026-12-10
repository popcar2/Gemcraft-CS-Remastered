//! AVM2 method body -> Cranelift IR.

use std::collections::BTreeMap;

use abi::Import;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::types::{F64, I32, I64, I8};
use cranelift_codegen::ir::{
    AbiParam, Block, ExtFuncData, ExternalName, FuncRef, Function, InstBuilder, MemFlagsData, SigRef,
    Signature,
    StackSlot, StackSlotData, StackSlotKind, UserExternalName, UserFuncName, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use swf::avm2::types::{AbcFile, DefaultValue, Method, Multiname, Namespace, Op};

use crate::analyze::{self, Analysis};

pub const NS_IMPORT: u32 = 0;

/// Per-module facts the translator needs about methods.
pub struct ModuleInfo<'a> {
    pub abc: &'a AbcFile,
    /// ABC method index -> owning class index (for super calls)
    pub owner_class: Vec<Option<u32>>,
}

impl<'a> ModuleInfo<'a> {
    pub fn new(abc: &'a AbcFile) -> Self {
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
        ModuleInfo { abc, owner_class }
    }

    /// Coercion kind for a type multiname (see abi::K_*).
    pub fn type_kind(&self, mn: u32) -> u8 {
        if mn == 0 {
            return abi::K_ANY;
        }
        let pool = &self.abc.constant_pool;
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
    method: &'a Method,
    exceptions: &'a [swf::avm2::types::Exception],
    cc: CallConv,
    locals: Vec<Variable>,
    stack: Vec<Variable>,
    sc_slot: StackSlot,
    arg_slot: StackSlot,
    tmp_slot: StackSlot,
    env: Value,
    imports: BTreeMap<u32, FuncRef>,
    sigs: BTreeMap<usize, SigRef>,
    blocks: BTreeMap<usize, Block>,
    /// exception dispatch blocks by handler-set
    dispatch: BTreeMap<Vec<usize>, Block>,
    no_handler_block: Option<Block>,
    cur_pos: u32,
    prop_cache: u32,
    find_cache: u32,
    ret_kind: u8,
}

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

    /// AS3 ToNumber with inline fast paths.
    fn to_f64(&mut self, v: Value) -> Value {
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
    fn to_i32(&mut self, v: Value) -> Value {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I32);
        let not_int = self.b.create_block();
        let dbl = self.b.create_block();
        let slow = self.b.create_block();
        let is_int = self.tag_is(v, abi::TAG_INT);
        let lo = self.b.ins().ireduce(I32, v);
        self.b.ins().brif(is_int, merge, &[lo.into()], not_int, &[]);
        self.b.switch_to_block(not_int);
        self.b.seal_block(not_int);
        let isd = self.is_double(v);
        self.b.ins().brif(isd, dbl, &[], slow, &[]);
        self.b.switch_to_block(dbl);
        self.b.seal_block(dbl);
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
    fn truthy(&mut self, v: Value) -> Value {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I8);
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

    fn coerce_kind(&mut self, v: Value, kind: u8) -> Value {
        match kind {
            abi::K_ANY => v,
            abi::K_INT => {
                let i = self.to_i32(v);
                self.box_int(i)
            }
            abi::K_NUMBER => {
                let f = self.to_f64(v);
                self.box_f64(f)
            }
            abi::K_BOOLEAN => {
                let t = self.truthy(v);
                self.box_bool(t)
            }
            abi::K_OBJECT => {
                let is_undef = self.b.ins().icmp_imm_s(IntCC::Equal, v, UNDEF);
                let n = self.iconst(NULL);
                self.b.ins().select(is_undef, n, v)
            }
            k => {
                let kc = self.iconst(k as i64);
                self.call_checked(Import::coerce_kind, &[v, kc])
            }
        }
    }

    /// Numeric binary op with a double/int fast path.
    fn num_binop(&mut self, a: Value, b: Value, op: fn(&mut FunctionBuilder, Value, Value) -> Value) -> Value {
        let fa = self.to_f64(a);
        let fb = self.to_f64(b);
        let r = op(&mut self.b, fa, fb);
        self.box_f64(r)
    }

    fn int_binop(&mut self, a: Value, b: Value, op: fn(&mut FunctionBuilder, Value, Value) -> Value) -> Value {
        let ia = self.to_i32(a);
        let ib = self.to_i32(b);
        let r = op(&mut self.b, ia, ib);
        self.box_int(r)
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

    /// `add`: number fast path, otherwise runtime (string concat etc).
    fn add(&mut self, a: Value, b: Value) -> Value {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I64);
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let da = self.is_double(a);
        let db = self.is_double(b);
        let both = self.b.ins().band(da, db);
        self.b.ins().brif(both, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let fa = self.b.ins().bitcast(F64, MemFlagsData::new(), a);
        let fb = self.b.ins().bitcast(F64, MemFlagsData::new(), b);
        let s = self.b.ins().fadd(fa, fb);
        let bs = self.box_f64(s);
        self.b.ins().jump(merge, &[bs.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let r = self.call_checked(Import::add, &[a, b]);
        self.b.ins().jump(merge, &[r.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    /// a < b: returns i64 0 (false), 1 (true), 2 (undefined/NaN)
    fn less_than(&mut self, a: Value, b: Value) -> Value {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I64);
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let da = self.is_double(a);
        let db = self.is_double(b);
        let both = self.b.ins().band(da, db);
        let ia = self.tag_is(a, abi::TAG_INT);
        let ib = self.tag_is(b, abi::TAG_INT);
        let both_int = self.b.ins().band(ia, ib);
        let int_blk = self.b.create_block();
        let not_int = self.b.create_block();
        self.b.ins().brif(both_int, int_blk, &[], not_int, &[]);
        self.b.switch_to_block(int_blk);
        self.b.seal_block(int_blk);
        let a32 = self.b.ins().ireduce(I32, a);
        let b32 = self.b.ins().ireduce(I32, b);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, a32, b32);
        let lt64 = self.b.ins().uextend(I64, lt);
        self.b.ins().jump(merge, &[lt64.into()]);
        self.b.switch_to_block(not_int);
        self.b.seal_block(not_int);
        self.b.ins().brif(both, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let fa = self.b.ins().bitcast(F64, MemFlagsData::new(), a);
        let fb = self.b.ins().bitcast(F64, MemFlagsData::new(), b);
        let unord = self.b.ins().fcmp(FloatCC::Unordered, fa, fb);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, fa, fb);
        let lt64 = self.b.ins().uextend(I64, lt);
        let two = self.iconst(2);
        let r = self.b.ins().select(unord, two, lt64);
        self.b.ins().jump(merge, &[r.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let r = self.call_checked(Import::less_than, &[a, b]);
        self.b.ins().jump(merge, &[r.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
        self.b.block_params(merge)[0]
    }

    /// equality: returns i8
    fn equals(&mut self, a: Value, b: Value, strict: bool) -> Value {
        let merge = self.b.create_block();
        self.b.append_block_param(merge, I8);
        let not_same = self.b.create_block();
        let same = self.b.ins().icmp(IntCC::Equal, a, b);
        let da = self.is_double(a);
        // identical non-double words are equal; doubles need fcmp (NaN, -0)
        let not_d = self.b.ins().bxor_imm_s(da, 1);
        let same_nd = self.b.ins().band(same, not_d);
        let one = self.b.ins().iconst(I8, 1);
        self.b.ins().brif(same_nd, merge, &[one.into()], not_same, &[]);
        self.b.switch_to_block(not_same);
        self.b.seal_block(not_same);
        let db = self.is_double(b);
        let both = self.b.ins().band(da, db);
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        self.b.ins().brif(both, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let fa = self.b.ins().bitcast(F64, MemFlagsData::new(), a);
        let fb = self.b.ins().bitcast(F64, MemFlagsData::new(), b);
        let eq = self.b.ins().fcmp(FloatCC::Equal, fa, fb);
        self.b.ins().jump(merge, &[eq.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let r = if strict {
            self.call(Import::strict_equals, &[a, b])
        } else {
            self.call_checked(Import::equals, &[a, b])
        };
        let r8 = self.b.ins().ireduce(I8, r);
        self.b.ins().jump(merge, &[r8.into()]);
        self.b.switch_to_block(merge);
        self.b.seal_block(merge);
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
        self.cur_pos = ins.pos;
        let pool = &self.info.abc.constant_pool;
        use Op::*;
        match &ins.op {
            Nop | Label | Debug { .. } | DebugLine { .. } | DebugFile { .. } | Bkpt | BkptLine { .. }
            | Timestamp | Pop | PopScope | CoerceA => {}
            GetLocal { index } => {
                let v = self.b.use_var(self.locals[*index as usize]);
                self.set(d, v);
            }
            SetLocal { index } => {
                let v = self.get(d - 1);
                self.b.def_var(self.locals[*index as usize], v);
            }
            Kill { index } => {
                let u = self.iconst(UNDEF);
                self.b.def_var(self.locals[*index as usize], u);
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
                self.b.ins().stack_store(I64, v, self.sc_slot, (scd * 8) as i32);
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
                let r = self.add(a, b);
                self.set(d - 2, r);
            }
            Subtract | Multiply | Divide => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let f: fn(&mut FunctionBuilder, Value, Value) -> Value = match &ins.op {
                    Subtract => |b, x, y| b.ins().fsub(x, y),
                    Multiply => |b, x, y| b.ins().fmul(x, y),
                    _ => |b, x, y| b.ins().fdiv(x, y),
                };
                let r = self.num_binop(a, b, f);
                self.set(d - 2, r);
            }
            Modulo => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let fa = self.to_f64(a);
                let fb = self.to_f64(b);
                let ba = self.box_f64(fa);
                let bb = self.box_f64(fb);
                let r = self.call(Import::fmod, &[ba, bb]);
                self.set(d - 2, r);
            }
            AddI | SubtractI | MultiplyI | BitAnd | BitOr | BitXor | LShift | RShift => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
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
                let r = self.int_binop(a, b, f);
                self.set(d - 2, r);
            }
            URShift => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let ia = self.to_i32(a);
                let ib = self.to_i32(b);
                let s = self.b.ins().band_imm_s(ib, 31);
                let r = self.b.ins().ushr(ia, s);
                let v = self.uint_box(r);
                self.set(d - 2, v);
            }
            BitNot => {
                let a = self.get(d - 1);
                let ia = self.to_i32(a);
                let r = self.b.ins().bnot(ia);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            Negate => {
                let a = self.get(d - 1);
                let f = self.to_f64(a);
                let r = self.b.ins().fneg(f);
                let v = self.box_f64(r);
                self.set(d - 1, v);
            }
            NegateI => {
                let a = self.get(d - 1);
                let ia = self.to_i32(a);
                let r = self.b.ins().ineg(ia);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            Increment | Decrement => {
                let a = self.get(d - 1);
                let f = self.to_f64(a);
                let one = self.b.ins().f64const(1.0);
                let r = if matches!(ins.op, Increment) { self.b.ins().fadd(f, one) } else { self.b.ins().fsub(f, one) };
                let v = self.box_f64(r);
                self.set(d - 1, v);
            }
            IncrementI | DecrementI => {
                let a = self.get(d - 1);
                let ia = self.to_i32(a);
                let delta = if matches!(ins.op, IncrementI) { 1 } else { -1 };
                let r = self.b.ins().iadd_imm_s(ia, delta);
                let v = self.box_int(r);
                self.set(d - 1, v);
            }
            IncLocal { index } | DecLocal { index } => {
                let var = self.locals[*index as usize];
                let a = self.b.use_var(var);
                let f = self.to_f64(a);
                let one = self.b.ins().f64const(1.0);
                let r = if matches!(ins.op, IncLocal { .. }) { self.b.ins().fadd(f, one) } else { self.b.ins().fsub(f, one) };
                let v = self.box_f64(r);
                self.b.def_var(var, v);
            }
            IncLocalI { index } | DecLocalI { index } => {
                let var = self.locals[*index as usize];
                let a = self.b.use_var(var);
                let ia = self.to_i32(a);
                let delta = if matches!(ins.op, IncLocalI { .. }) { 1 } else { -1 };
                let r = self.b.ins().iadd_imm_s(ia, delta);
                let v = self.box_int(r);
                self.b.def_var(var, v);
            }
            // ---- comparisons
            Equals | StrictEquals => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                let r = self.equals(a, b, matches!(ins.op, StrictEquals));
                let v = self.box_bool(r);
                self.set(d - 2, v);
            }
            LessThan | GreaterThan | LessEquals | GreaterEquals => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                // a<b: lt(a,b)==1; a>b: lt(b,a)==1; a<=b: lt(b,a)==0; a>=b: lt(a,b)==0
                let (x, y, want) = match &ins.op {
                    LessThan => (a, b, 1),
                    GreaterThan => (b, a, 1),
                    LessEquals => (b, a, 0),
                    _ => (a, b, 0),
                };
                let r = self.less_than(x, y);
                let c = self.b.ins().icmp_imm_s(IntCC::Equal, r, want);
                let v = self.box_bool(c);
                self.set(d - 2, v);
            }
            Not => {
                let a = self.get(d - 1);
                let t = self.truthy(a);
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
                let i32v = self.to_i32(a);
                let v = self.box_int(i32v);
                self.set(d - 1, v);
            }
            ConvertU | CoerceU => {
                let a = self.get(d - 1);
                let i32v = self.to_i32(a);
                let v = self.uint_box(i32v);
                self.set(d - 1, v);
            }
            ConvertD | CoerceD => {
                let a = self.get(d - 1);
                let f = self.to_f64(a);
                let v = self.box_f64(f);
                self.set(d - 1, v);
            }
            ConvertB | CoerceB => {
                let a = self.get(d - 1);
                let t = self.truthy(a);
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
                let v = self.coerce_kind(a, abi::K_OBJECT);
                self.set(d - 1, v);
            }
            Coerce { index } => {
                let k = self.info.type_kind(index.0);
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, k);
                self.set(d - 1, v);
            }
            // ---- control flow
            Jump { .. } => {
                let tb = self.blocks[&self.an.index_of[&ins.targets[0]]];
                self.b.ins().jump(tb, &[]);
            }
            IfTrue { .. } | IfFalse { .. } => {
                let a = self.get(d - 1);
                let t = self.truthy(a);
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
                let e = self.equals(a, b, strict);
                let c = if matches!(ins.op, IfNe { .. } | IfStrictNe { .. }) { self.b.ins().bxor_imm_s(e, 1) } else { e };
                let target = self.an.index_of[&ins.targets[0]];
                self.cond_branch(c, target, i + 1);
            }
            IfLt { .. } | IfNlt { .. } | IfGt { .. } | IfNgt { .. } | IfLe { .. } | IfNle { .. } | IfGe { .. }
            | IfNge { .. } => {
                let (a, b) = (self.get(d - 2), self.get(d - 1));
                // (x, y, want, negate)
                let (x, y, want, neg) = match &ins.op {
                    IfLt { .. } => (a, b, 1, false),
                    IfNlt { .. } => (a, b, 1, true),
                    IfGt { .. } => (b, a, 1, false),
                    IfNgt { .. } => (b, a, 1, true),
                    IfLe { .. } => (b, a, 0, false),
                    IfNle { .. } => (b, a, 0, true),
                    IfGe { .. } => (a, b, 0, false),
                    _ => (a, b, 0, true),
                };
                let r = self.less_than(x, y);
                let cc = if neg { IntCC::NotEqual } else { IntCC::Equal };
                let c = self.b.ins().icmp_imm_s(cc, r, want);
                let target = self.an.index_of[&ins.targets[0]];
                self.cond_branch(c, target, i + 1);
            }
            LookupSwitch(_) => {
                let a = self.get(d - 1);
                let idx = self.to_i32(a);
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
                let u = self.iconst(UNDEF);
                self.b.ins().return_(&[u]);
            }
            ReturnValue => {
                let a = self.get(d - 1);
                let v = self.coerce_kind(a, self.ret_kind);
                self.b.ins().return_(&[v]);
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
                    let (o, n) = (self.get(d - 2), self.get(d - 1));
                    let v = self.call_checked(Import::get_prop_rt, &[o, mn, n]);
                    self.set(d - 2, v);
                } else {
                    let o = self.get(d - 1);
                    let c = self.next_prop_cache();
                    let v = self.call_checked(Import::get_prop, &[o, mn, c]);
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
                    self.call_checked(imp, &[o, mn, n, v]);
                } else {
                    let (o, v) = (self.get(d - 2), self.get(d - 1));
                    let c = self.next_prop_cache();
                    let imp = if init { Import::init_prop } else { Import::set_prop };
                    self.call_checked(imp, &[o, mn, v, c]);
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
                } else {
                    let c = self.next_find_cache();
                    let v = self.call_checked(Import::find_prop, &[p, n, self.env, mn, strict, c]);
                    self.set(d, v);
                }
            }
            GetLex { index } => {
                let mn = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let n = self.iconst(scd as i64);
                let c = self.next_find_cache();
                let v = self.call_checked(Import::get_lex, &[p, n, self.env, mn, c]);
                self.set(d, v);
            }
            FindDef { index } => {
                let mn = self.iconst(index.0 as i64);
                let p = self.sc_ptr();
                let z = self.iconst(0);
                let strict = self.iconst(1);
                let c = self.next_find_cache();
                let v = self.call_checked(Import::find_prop, &[p, z, z, mn, strict, c]);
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
                    let o = self.get(base);
                    let argv = self.args_ptr(base + 1, argc);
                    let c = self.next_prop_cache();
                    let imp = if construct { Import::construct_prop } else { Import::call_prop };
                    let v = self.call_checked(imp, &[o, mn, ac, argv, c]);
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
                let ov = self.locals[*object_register as usize];
                let iv = self.locals[*index_register as usize];
                let o = self.b.use_var(ov);
                let ix = self.b.use_var(iv);
                self.b.ins().stack_store(I64, o, self.tmp_slot, 0);
                self.b.ins().stack_store(I64, ix, self.tmp_slot, 8);
                let po = self.b.ins().stack_addr(I64, self.tmp_slot, 0);
                let pi = self.b.ins().stack_addr(I64, self.tmp_slot, 8);
                let v = self.call_checked(Import::has_next2, &[po, pi]);
                let no = self.b.ins().stack_load(I64, I64, self.tmp_slot, 0);
                let ni = self.b.ins().stack_load(I64, I64, self.tmp_slot, 8);
                self.b.def_var(ov, no);
                self.b.def_var(iv, ni);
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

    fn next_prop_cache(&mut self) -> Value {
        let c = self.prop_cache;
        self.prop_cache += 1;
        self.iconst(c as i64)
    }

    fn next_find_cache(&mut self) -> Value {
        let c = self.find_cache;
        self.find_cache += 1;
        self.iconst(c as i64)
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
        method,
        exceptions: &body.exceptions,
        cc,
        locals: vec![],
        stack: vec![],
        sc_slot: StackSlot::from_u32(0),
        arg_slot: StackSlot::from_u32(0),
        tmp_slot: StackSlot::from_u32(0),
        env: Value::from_u32(0),
        imports: BTreeMap::new(),
        sigs: BTreeMap::new(),
        blocks: BTreeMap::new(),
        dispatch: BTreeMap::new(),
        no_handler_block: None,
        cur_pos: 0,
        prop_cache: prop_cache_base,
        find_cache: find_cache_base,
        ret_kind: info.type_kind(method.return_type.0),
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
        tx.b.def_var(tx.locals[k], undef);
    }
    for k in 0..max_stack as usize {
        tx.b.def_var(tx.stack[k], undef);
    }
    tx.b.def_var(tx.locals[0], this);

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
        let v = tx.coerce_kind(raw, kind);
        tx.b.def_var(tx.locals[p + 1], v);
    }
    let flags = method.flags;
    use swf::avm2::types::MethodFlags;
    if flags.intersects(MethodFlags::NEED_REST | MethodFlags::NEED_ARGUMENTS) && nparams + 1 < nlocals {
        let from = if flags.contains(MethodFlags::NEED_REST) { nparams } else { 0 };
        let f = tx.iconst(from as i64);
        let a = tx.call_checked(Import::make_arguments, &[argc, argv, f]);
        tx.b.def_var(tx.locals[nparams + 1], a);
    }

    // blocks for every branch/handler target
    for &i in &an.block_starts {
        let blk = tx.b.create_block();
        tx.blocks.insert(i, blk);
    }
    // fallthrough targets of conditional branches need blocks too
    for (i, ins) in an.insns.iter().enumerate() {
        if an.depth[i].is_some() && !ins.targets.is_empty() && !analyze::is_terminator(&ins.op) && i + 1 < an.insns.len()
        {
            tx.blocks.entry(i + 1).or_insert_with(|| tx.b.create_block());
        }
    }
    let first = *tx.blocks.entry(0).or_insert_with(|| tx.b.create_block());
    tx.b.ins().jump(first, &[]);

    let mut open = false;
    for i in 0..an.insns.len() {
        if an.depth[i].is_none() {
            continue;
        }
        if let Some(&blk) = tx.blocks.get(&i) {
            if open {
                tx.b.ins().jump(blk, &[]);
            }
            tx.b.switch_to_block(blk);
            open = true;
        }
        if !open {
            continue;
        }
        tx.emit(i);
        let op = &an.insns[i].op;
        if analyze::is_terminator(op) || !an.insns[i].targets.is_empty() {
            open = false;
        }
    }
    if open {
        let u = tx.iconst(UNDEF);
        tx.b.ins().return_(&[u]);
    }
    tx.emit_exception_blocks();
    tx.b.seal_all_blocks();
    tx.b.finalize(frontend);
    func
}
