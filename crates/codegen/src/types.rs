//! What kind of value each local and stack entry holds, worked out ahead of
//! translation by following the bytecode: code whose operands are known to
//! be numbers needs no tag checks.

use std::collections::BTreeMap;

use swf::avm2::types::Op;

use crate::analyze::{self, Analysis};
use crate::classes::{Field, Lex, Member};
use crate::translate::ModuleInfo;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ty {
    /// anything
    Any,
    Int,
    /// stored as a double
    Dbl,
    /// an int or a double
    Num,
    Bool,
    Null,
    Str,
    /// an object of this class of the game, or of one that extends it;
    /// never null: `this` in a class's methods
    Inst(u32),
    /// anything, but most likely null or an object of this class (or one
    /// that extends it): what a variable was declared as
    Of(u32),
    /// anything, but most likely the class itself (static members)
    Cls(u32),
    /// the object a search for this class's name leads to
    Owner(u32),
    /// the built-in class Math, and Number
    Math,
    Number,
    /// the object that holds the built-in functions
    Global,
    /// anything, but most likely a class (static members are looked up in
    /// the class object itself)
    Lex,
}

/// The method being translated, for what its names mean.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    pub info: &'a ModuleInfo<'a>,
    /// the class it belongs to (not for functions within methods)
    pub owner: Option<u32>,
}

/// A call that is translated in place.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Builtin {
    Abs,
    Ceil,
    Floor,
    Round,
    Sqrt,
    Max,
    Min,
    Random,
    /// a runtime function of one or two doubles
    Fn1(abi::Import),
    Fn2(abi::Import),
    IsNaN,
    ToInt,
    ToUint,
    ToNumber,
    ToBoolean,
}

impl Builtin {
    pub fn ty(self) -> Ty {
        match self {
            Builtin::IsNaN | Builtin::ToBoolean => Ty::Bool,
            Builtin::ToInt => Ty::Int,
            Builtin::ToUint => Ty::Num,
            _ => Ty::Dbl,
        }
    }
}

impl Ctx<'_> {
    /// What a value of declared type `mn` is.
    pub fn declared(&self, mn: u32, v: Ty) -> Ty {
        let kind = self.info.type_kind(mn);
        match v.coerced(kind) {
            Ty::Any | Ty::Lex | Ty::Of(_) if kind == abi::K_OBJECT => match self.info.classes.class_named(self.info.abc, mn) {
                Some(c) => Ty::Of(c),
                None => Ty::Any,
            },
            t => t,
        }
    }

    /// Math's constants.
    pub fn constant(&self, t: Ty, mn: u32) -> Option<f64> {
        use std::f64::consts::*;
        if t != Ty::Math {
            return None;
        }
        Some(match self.info.classes.public_name(self.info.abc, mn)? {
            "E" => E,
            "LN10" => LN_10,
            "LN2" => LN_2,
            "LOG10E" => LOG10_E,
            "LOG2E" => LOG2_E,
            "PI" => PI,
            "SQRT1_2" => FRAC_1_SQRT_2,
            "SQRT2" => SQRT_2,
            _ => return None,
        })
    }

    /// The field property `mn` of a value of type `t` is.
    pub fn field(&self, t: Ty, mn: u32) -> Option<Field> {
        let m = match t {
            Ty::Inst(c) | Ty::Of(c) => self.info.classes.member(self.info.abc, c, mn)?.0,
            Ty::Cls(c) => self.info.classes.static_member(self.info.abc, c, mn)?,
            _ => return None,
        };
        match m {
            Member::Slot(f) => Some(f),
            _ => None,
        }
    }

    /// The method `mn` of a value of type `t`: its index, the class that
    /// declares it, and whether it can only be this one.
    pub fn method(&self, t: Ty, mn: u32) -> Option<(u32, u32, bool)> {
        let (m, only) = match t {
            Ty::Inst(c) | Ty::Of(c) => self.info.classes.member(self.info.abc, c, mn)?,
            Ty::Cls(c) => (self.info.classes.static_member(self.info.abc, c, mn)?, true),
            _ => return None,
        };
        match m {
            Member::Method(m, c) => Some((m, c, only)),
            _ => None,
        }
    }

    /// A call of `mn` on a value of type `t` that is translated in place.
    pub fn builtin(&self, t: Ty, mn: u32, argc: u32) -> Option<Builtin> {
        use abi::Import::*;
        use Builtin::*;
        if !matches!(t, Ty::Math | Ty::Global) {
            return None;
        }
        let name = self.info.classes.public_name(self.info.abc, mn)?;
        Some(match (t, name, argc) {
            (Ty::Math, "abs", 1) => Abs,
            (Ty::Math, "ceil", 1) => Ceil,
            (Ty::Math, "floor", 1) => Floor,
            (Ty::Math, "round", 1) => Round,
            (Ty::Math, "sqrt", 1) => Sqrt,
            (Ty::Math, "max", 2) => Max,
            (Ty::Math, "min", 2) => Min,
            (Ty::Math, "random", 0) => Random,
            (Ty::Math, "sin", 1) => Fn1(math_sin),
            (Ty::Math, "cos", 1) => Fn1(math_cos),
            (Ty::Math, "tan", 1) => Fn1(math_tan),
            (Ty::Math, "asin", 1) => Fn1(math_asin),
            (Ty::Math, "acos", 1) => Fn1(math_acos),
            (Ty::Math, "atan", 1) => Fn1(math_atan),
            (Ty::Math, "exp", 1) => Fn1(math_exp),
            (Ty::Math, "log", 1) => Fn1(math_log),
            (Ty::Math, "atan2", 2) => Fn2(math_atan2),
            (Ty::Math, "pow", 2) => Fn2(math_pow),
            (Ty::Global, "isNaN", 1) => IsNaN,
            (Ty::Global, "int", 1) => ToInt,
            (Ty::Global, "uint", 1) => ToUint,
            (Ty::Global, "Number", 1) => ToNumber,
            (Ty::Global, "Boolean", 1) => ToBoolean,
            _ => return None,
        })
    }

    /// The class a call of `mn` on `t` converts to: Monster(x).
    pub fn cast(&self, t: Ty, mn: u32, argc: u32) -> Option<u32> {
        match t {
            Ty::Owner(c) if argc == 1 && self.info.classes.class_named(self.info.abc, mn) == Some(c) => Some(c),
            _ => None,
        }
    }

    fn call(&self, t: Ty, mn: u32, argc: u32) -> Ty {
        if let Some(b) = self.builtin(t, mn, argc) {
            return b.ty();
        }
        if let Some(c) = self.cast(t, mn, argc) {
            return Ty::Of(c);
        }
        let ret = |m: u32| self.info.abc.methods[m as usize].return_type.0;
        match (self.method(t, mn), t) {
            (Some((m, _, true)), _) => self.declared(ret(m), Ty::Any),
            (Some((m, _, false)), Ty::Inst(c) | Ty::Of(c)) => {
                let same = self.info.classes.overrides(self.info.abc, c, mn).iter().all(|&o| ret(o) == ret(m));
                if same {
                    self.declared(ret(m), Ty::Any)
                } else {
                    Ty::Any
                }
            }
            _ => Ty::Any,
        }
    }

    pub fn field_ty(&self, f: Field) -> Ty {
        match (Ty::Any.coerced(f.kind), f.class) {
            (Ty::Any, Some(c)) if f.kind == abi::K_OBJECT => Ty::Of(c),
            (t, _) => t,
        }
    }
}

impl Ty {
    pub fn is_num(self) -> bool {
        matches!(self, Ty::Int | Ty::Dbl | Ty::Num)
    }

    pub fn join(self, o: Ty) -> Ty {
        match (self, o) {
            _ if self == o => self,
            _ if self.is_num() && o.is_num() => Ty::Num,
            (Ty::Of(a) | Ty::Inst(a), Ty::Of(b) | Ty::Inst(b)) if a == b => Ty::Of(a),
            (Ty::Of(a) | Ty::Inst(a), Ty::Null) | (Ty::Null, Ty::Of(a) | Ty::Inst(a)) => Ty::Of(a),
            _ => Ty::Any,
        }
    }

    /// A value of this type after conversion to a slot/parameter kind.
    pub fn coerced(self, kind: u8) -> Ty {
        match kind {
            abi::K_INT => Ty::Int,
            abi::K_UINT => Ty::Num,
            abi::K_NUMBER => Ty::Dbl,
            abi::K_BOOLEAN => Ty::Bool,
            abi::K_STRING if self == Ty::Str || self == Ty::Null => self,
            abi::K_STRING => Ty::Any,
            // undefined becomes null, the rest stays
            _ => self,
        }
    }
}

/// The types before an instruction: locals, then the stack.
#[derive(Clone, PartialEq, Debug)]
pub struct State {
    pub locals: Vec<Ty>,
    pub stack: Vec<Ty>,
    /// what the method put on its scope stack
    pub scopes: Vec<Ty>,
}

impl State {
    fn join(&mut self, o: &State) -> bool {
        let mut changed = false;
        for (a, b) in self.locals.iter_mut().zip(&o.locals).chain(self.stack.iter_mut().zip(&o.stack)).chain(self.scopes.iter_mut().zip(&o.scopes)) {
            let j = a.join(*b);
            changed |= j != *a;
            *a = j;
        }
        changed
    }

    /// What the name `mn` means here.
    pub fn lex(&self, ctx: &Ctx, mn: u32) -> Lex {
        let Some(owner) = ctx.owner else { return Lex::Unknown };
        let mut with_this = false;
        for s in &self.scopes {
            match *s {
                Ty::Inst(c) if c == owner => with_this = true,
                Ty::Cls(c) if c == owner => {}
                _ => return Lex::Unknown,
            }
        }
        ctx.info.classes.lex(ctx.info.abc, owner, with_this, mn)
    }

    /// Account for `op`.
    pub fn step(&mut self, ctx: &Ctx, op: &Op) {
        use Op::*;
        let abc = ctx.info.abc;
        let n = self.stack.len();
        let top = |s: &State, k: usize| s.stack.get(n.wrapping_sub(k)).copied().unwrap_or(Ty::Any);
        let local = |s: &State, i: u32| s.locals.get(i as usize).copied().unwrap_or(Ty::Any);
        let out = match op {
            GetLocal { index } => local(self, *index),
            SetLocal { index } => {
                let t = top(self, 1);
                if let Some(l) = self.locals.get_mut(*index as usize) {
                    *l = t;
                }
                Ty::Any
            }
            Kill { index } => {
                if let Some(l) = self.locals.get_mut(*index as usize) {
                    *l = Ty::Any;
                }
                Ty::Any
            }
            IncLocalI { index } | DecLocalI { index } => {
                if let Some(l) = self.locals.get_mut(*index as usize) {
                    *l = Ty::Int;
                }
                Ty::Any
            }
            IncLocal { index } | DecLocal { index } => {
                if let Some(l) = self.locals.get_mut(*index as usize) {
                    *l = Ty::Dbl;
                }
                Ty::Any
            }
            HasNext2 { object_register, index_register } => {
                for r in [object_register, index_register] {
                    if let Some(l) = self.locals.get_mut(*r as usize) {
                        *l = Ty::Any;
                    }
                }
                Ty::Bool
            }
            Dup => {
                let t = top(self, 1);
                self.stack.push(t);
                return;
            }
            Swap => {
                if n >= 2 {
                    self.stack.swap(n - 1, n - 2);
                }
                return;
            }
            PushByte { .. } | PushShort { .. } | PushInt { .. } => Ty::Int,
            PushUint { .. } => Ty::Num,
            PushDouble { .. } | PushNaN => Ty::Dbl,
            PushTrue | PushFalse => Ty::Bool,
            PushNull => Ty::Null,
            PushString { .. } | ConvertS | TypeOf => Ty::Str,
            GetLex { index } => match self.lex(ctx, index.0) {
                Lex::This(Member::Slot(f)) | Lex::Static(_, Member::Slot(f)) => ctx.field_ty(f),
                Lex::Class(c) => Ty::Cls(c),
                Lex::Math => Ty::Math,
                Lex::Number => Ty::Number,
                _ => Ty::Lex,
            },
            FindPropStrict { index } | FindProperty { index } => match self.lex(ctx, index.0) {
                Lex::This(_) => Ty::Inst(ctx.owner.unwrap()),
                Lex::Static(c, _) => Ty::Cls(c),
                Lex::Class(c) => Ty::Owner(c),
                Lex::Math | Lex::Number | Lex::Global => Ty::Global,
                Lex::Unknown => Ty::Any,
            },
            GetProperty { index } if ctx.constant(top(self, 1), index.0).is_some() => Ty::Dbl,
            GetProperty { index } => match ctx.field(top(self, 1), index.0) {
                Some(f) => ctx.field_ty(f),
                None => Ty::Any,
            },
            CallProperty { index, num_args } | CallPropLex { index, num_args } => {
                ctx.call(top(self, *num_args as usize + 1), index.0, *num_args)
            }
            ConstructProp { index, num_args } => match ctx.cast(top(self, *num_args as usize + 1), index.0, 1) {
                Some(c) => Ty::Of(c),
                None => Ty::Any,
            },
            AsType { type_name } => match ctx.declared(type_name.0, Ty::Any) {
                t @ Ty::Of(_) => t,
                _ => Ty::Any,
            },
            AsTypeLate => match top(self, 1) {
                Ty::Cls(c) => Ty::Of(c),
                _ => Ty::Any,
            },
            PushScope => {
                let t = top(self, 1);
                self.scopes.push(t);
                Ty::Any
            }
            PushWith => {
                self.scopes.push(Ty::Any);
                Ty::Any
            }
            PopScope => {
                self.scopes.pop();
                Ty::Any
            }
            Add if top(self, 1).is_num() && top(self, 2).is_num() => Ty::Dbl,
            Subtract | Multiply | Divide | Modulo | Negate | Increment | Decrement | ConvertD | CoerceD => Ty::Dbl,
            AddI | SubtractI | MultiplyI | BitAnd | BitOr | BitXor | LShift | RShift | BitNot | NegateI | IncrementI
            | DecrementI | ConvertI | CoerceI => Ty::Int,
            URShift | ConvertU | CoerceU => Ty::Num,
            Equals | StrictEquals | LessThan | LessEquals | GreaterThan | GreaterEquals | Not | ConvertB | CoerceB
            | InstanceOf | In | IsTypeLate | IsType { .. } => Ty::Bool,
            CoerceA => top(self, 1),
            CoerceO => top(self, 1).coerced(abi::K_OBJECT),
            CoerceS => top(self, 1).coerced(abi::K_STRING),
            Coerce { index } => ctx.declared(index.0, top(self, 1)),
            _ => Ty::Any,
        };
        let (pops, pushes, _) = analyze::stack_effect(abc, op);
        self.stack.truncate(n.saturating_sub(pops as usize));
        for _ in 0..pushes {
            self.stack.push(out);
        }
    }
}

/// Instructions that start a block: branch and handler targets, what
/// follows a branch, and the first one.
pub fn leaders(an: &Analysis) -> std::collections::BTreeSet<usize> {
    let mut l = an.block_starts.clone();
    l.insert(0);
    for (i, ins) in an.insns.iter().enumerate() {
        if an.depth[i].is_some() && !ins.targets.is_empty() && !analyze::is_terminator(&ins.op) && i + 1 < an.insns.len() {
            l.insert(i + 1);
        }
    }
    l
}

/// The types at the start of each block. `handlers`: instructions entered
/// with a caught exception (from anywhere: nothing is known there).
pub fn flow(ctx: &Ctx, an: &Analysis, entry: Vec<Ty>, handlers: &[usize]) -> BTreeMap<usize, State> {
    let leaders = leaders(an);
    let mut at: BTreeMap<usize, State> = BTreeMap::new();
    let mut work = Vec::new();
    let nl = entry.len();
    for &h in handlers {
        at.insert(h, State { locals: vec![Ty::Any; nl], stack: vec![Ty::Any], scopes: Vec::new() });
        work.push(h);
    }
    let join = |at: &mut BTreeMap<usize, State>, work: &mut Vec<usize>, i: usize, s: &State| match at.get_mut(&i) {
        Some(e) => {
            if e.join(s) {
                work.push(i);
            }
        }
        None => {
            at.insert(i, s.clone());
            work.push(i);
        }
    };
    join(&mut at, &mut work, 0, &State { locals: entry, stack: Vec::new(), scopes: Vec::new() });
    while let Some(start) = work.pop() {
        let mut s = at[&start].clone();
        let mut i = start;
        loop {
            let ins = &an.insns[i];
            s.step(ctx, &ins.op);
            for t in &ins.targets {
                join(&mut at, &mut work, an.index_of[t], &s);
            }
            if analyze::is_terminator(&ins.op) || i + 1 >= an.insns.len() {
                break;
            }
            i += 1;
            if leaders.contains(&i) {
                join(&mut at, &mut work, i, &s);
                break;
            }
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_lose_what_differs() {
        assert_eq!(Ty::Int.join(Ty::Int), Ty::Int);
        assert_eq!(Ty::Int.join(Ty::Dbl), Ty::Num);
        assert_eq!(Ty::Num.join(Ty::Dbl), Ty::Num);
        assert_eq!(Ty::Bool.join(Ty::Int), Ty::Any);
        assert_eq!(Ty::Inst(3).join(Ty::Null), Ty::Of(3));
        assert_eq!(Ty::Of(3).join(Ty::Inst(3)), Ty::Of(3));
        assert_eq!(Ty::Of(3).join(Ty::Of(4)), Ty::Any);
        assert_eq!(Ty::Math.join(Ty::Null), Ty::Any);
    }

    #[test]
    fn coercion_gives_the_kinds_type() {
        assert_eq!(Ty::Any.coerced(abi::K_NUMBER), Ty::Dbl);
        assert_eq!(Ty::Int.coerced(abi::K_OBJECT), Ty::Int);
        assert_eq!(Ty::Any.coerced(abi::K_UINT), Ty::Num);
        assert_eq!(Ty::Int.coerced(abi::K_STRING), Ty::Any);
        assert_eq!(Ty::Null.coerced(abi::K_BOOLEAN), Ty::Bool);
    }
}
