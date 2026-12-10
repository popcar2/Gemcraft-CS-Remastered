//! Bytecode decoding and static stack/scope depth analysis.

use std::collections::{BTreeMap, BTreeSet};

use swf::avm2::read::Reader;
use swf::avm2::types::{AbcFile, MethodBody, Multiname, Op};
use swf::extensions::ReadSwfExt;

pub struct Insn {
    pub pos: u32,
    pub op: Op,
    /// branch targets (byte offsets); lookupswitch: [default, case0, ...]
    pub targets: Vec<u32>,
}

pub struct Analysis {
    pub insns: Vec<Insn>,
    /// (stack depth, scope depth) before each reachable instruction, by index
    pub depth: Vec<Option<(u32, u32)>>,
    /// instruction indices that start a block (branch / handler targets)
    pub block_starts: BTreeSet<usize>,
    pub index_of: BTreeMap<u32, usize>,
    pub max_stack: u32,
    pub max_scope: u32,
}

pub fn decode(body: &MethodBody) -> Result<Vec<Insn>, String> {
    let code = &body.code[..];
    let mut r = Reader::new(code);
    let mut out = Vec::new();
    while r.pos(code) < code.len() {
        let pos = r.pos(code) as u32;
        let op = r.read_op().map_err(|e| format!("decode error at {}: {}", pos, e))?;
        let next = r.pos(code) as i64;
        let mut targets = vec![];
        match &op {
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
            | Op::Jump { offset } => targets.push((next + *offset as i64) as u32),
            Op::LookupSwitch(ls) => {
                let base = pos as i64;
                targets.push((base + ls.default_offset as i64) as u32);
                for c in ls.case_offsets.iter() {
                    targets.push((base + *c as i64) as u32);
                }
            }
            _ => {}
        }
        out.push(Insn { pos, op, targets });
    }
    Ok(out)
}

fn rt_operands(abc: &AbcFile, idx: u32) -> u32 {
    match abc.constant_pool.multinames.get(idx as usize - 1) {
        Some(Multiname::RTQName { .. }) | Some(Multiname::RTQNameA { .. }) => 1,
        Some(Multiname::RTQNameL) | Some(Multiname::RTQNameLA) => 2,
        Some(Multiname::MultinameL { .. }) | Some(Multiname::MultinameLA { .. }) => 1,
        _ => 0,
    }
}

pub fn is_terminator(op: &Op) -> bool {
    matches!(op, Op::Jump { .. } | Op::ReturnVoid | Op::ReturnValue | Op::Throw | Op::LookupSwitch(_))
}

/// (pops, pushes, scope delta)
pub fn stack_effect(abc: &AbcFile, op: &Op) -> (u32, u32, i32) {
    use Op::*;
    let ex = |i: u32| rt_operands(abc, i);
    match op {
        GetLocal { .. } | PushByte { .. } | PushShort { .. } | PushString { .. } | PushInt { .. }
        | PushUint { .. } | PushDouble { .. } | PushNull | PushUndefined | PushTrue | PushFalse | PushNaN
        | PushNamespace { .. } | NewFunction { .. } | NewActivation | NewCatch { .. } | GetGlobalScope
        | GetScopeObject { .. } | GetOuterScope { .. } | GetLex { .. } | FindDef { .. }
        | GetGlobalSlot { .. } | HasNext2 { .. } => (0, 1, 0),
        SetLocal { .. } | Pop | IfTrue { .. } | IfFalse { .. } | LookupSwitch(_) | ReturnValue | Throw
        | SetGlobalSlot { .. } | DxnsLate => (1, 0, 0),
        PushScope | PushWith => (1, 0, 1),
        PopScope => (0, 0, -1),
        IfEq { .. } | IfNe { .. } | IfGe { .. } | IfGt { .. } | IfLe { .. } | IfLt { .. } | IfNge { .. }
        | IfNgt { .. } | IfNle { .. } | IfNlt { .. } | IfStrictEq { .. } | IfStrictNe { .. } => (2, 0, 0),
        Jump { .. } | Nop | Label | Debug { .. } | DebugLine { .. } | DebugFile { .. } | Bkpt
        | BkptLine { .. } | Timestamp | Kill { .. } | IncLocal { .. } | DecLocal { .. }
        | IncLocalI { .. } | DecLocalI { .. } | ReturnVoid | Dxns { .. } => (0, 0, 0),
        Dup => (1, 2, 0),
        Swap => (2, 2, 0),
        NextName | NextValue | HasNext | Add | Subtract | Multiply | Divide | Modulo | LShift | RShift
        | URShift | BitAnd | BitOr | BitXor | Equals | StrictEquals | LessThan | LessEquals | GreaterThan
        | GreaterEquals | InstanceOf | IsTypeLate | AsTypeLate | In | AddI | SubtractI | MultiplyI => (2, 1, 0),
        ConvertS | ConvertI | ConvertU | ConvertD | ConvertB | ConvertO | Coerce { .. } | CoerceB | CoerceA
        | CoerceI | CoerceD | CoerceS | CoerceU | CoerceO | AsType { .. } | IsType { .. } | Negate
        | Increment | Decrement | TypeOf | Not | BitNot | IncrementI | DecrementI | NegateI | GetSlot { .. }
        | NewClass { .. } | EscXElem | EscXAttr | CheckFilter | Sxi1 | Sxi8 | Sxi16 | Li8 | Li16 | Li32
        | Lf32 | Lf64 => (1, 1, 0),
        Si8 | Si16 | Si32 | Sf32 | Sf64 | SetSlot { .. } => (2, 0, 0),
        GetProperty { index } | GetDescendants { index } | DeleteProperty { index } => (1 + ex(index.0), 1, 0),
        SetProperty { index } | InitProperty { index } => (2 + ex(index.0), 0, 0),
        FindProperty { index } | FindPropStrict { index } => (ex(index.0), 1, 0),
        GetSuper { index } => (1 + ex(index.0), 1, 0),
        SetSuper { index } => (2 + ex(index.0), 0, 0),
        CallProperty { index, num_args } | CallPropLex { index, num_args } | CallSuper { index, num_args }
        | ConstructProp { index, num_args } => (num_args + 1 + ex(index.0), 1, 0),
        CallPropVoid { index, num_args } | CallSuperVoid { index, num_args } => (num_args + 1 + ex(index.0), 0, 0),
        CallMethod { num_args, .. } | CallStatic { num_args, .. } => (num_args + 1, 1, 0),
        Call { num_args } => (num_args + 2, 1, 0),
        Construct { num_args } => (num_args + 1, 1, 0),
        ConstructSuper { num_args } => (num_args + 1, 0, 0),
        ApplyType { num_types } => (num_types + 1, 1, 0),
        NewObject { num_args } => (2 * num_args, 1, 0),
        NewArray { num_args } => (*num_args, 1, 0),
    }
}

pub fn analyze(abc: &AbcFile, body: &MethodBody, method_index: u32) -> Result<Analysis, String> {
    let insns = decode(body)?;
    let mut index_of = BTreeMap::new();
    for (i, ins) in insns.iter().enumerate() {
        index_of.insert(ins.pos, i);
    }
    let mut depth: Vec<Option<(u32, u32)>> = vec![None; insns.len()];
    let mut block_starts = BTreeSet::new();
    let mut work: Vec<(usize, u32, u32)> = vec![(0, 0, 0)];
    for e in &body.exceptions {
        let i = *index_of
            .get(&e.target_offset)
            .ok_or_else(|| format!("method {}: handler target {} not an instruction", method_index, e.target_offset))?;
        block_starts.insert(i);
        work.push((i, 1, 0));
    }
    if insns.is_empty() {
        return Err(format!("method {}: empty body", method_index));
    }
    let (mut max_stack, mut max_scope) = (1u32, 1u32);
    while let Some((mut i, mut sd, mut scd)) = work.pop() {
        loop {
            if let Some(prev) = depth[i] {
                if prev != (sd, scd) {
                    return Err(format!(
                        "method {}: inconsistent stack depth at {}: {:?} vs {:?}",
                        method_index, insns[i].pos, prev, (sd, scd)
                    ));
                }
                break;
            }
            depth[i] = Some((sd, scd));
            let ins = &insns[i];
            let (pops, pushes, sdelta) = stack_effect(abc, &ins.op);
            if pops > sd {
                return Err(format!("method {}: stack underflow at {}", method_index, ins.pos));
            }
            let nsd = sd - pops + pushes;
            let nscd = (scd as i32 + sdelta).max(0) as u32;
            max_stack = max_stack.max(nsd + 1).max(sd + 1);
            max_scope = max_scope.max(nscd + 1);
            for &t in &ins.targets {
                let ti = *index_of
                    .get(&t)
                    .ok_or_else(|| format!("method {}: branch into middle of instruction ({})", method_index, t))?;
                block_starts.insert(ti);
                work.push((ti, nsd, nscd));
            }
            if is_terminator(&ins.op) || i + 1 >= insns.len() {
                break;
            }
            i += 1;
            sd = nsd;
            scd = nscd;
        }
    }
    Ok(Analysis { insns, depth, block_starts, index_of, max_stack, max_scope })
}
