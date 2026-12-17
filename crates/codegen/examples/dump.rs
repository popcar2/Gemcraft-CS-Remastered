//! Developer tool: print the bytecode of some methods of the game.
//! cargo run -p codegen --example dump -- path/to/gc-cs-steam.swf 1180 1185 ...

use swf::avm2::types::{AbcFile, Index, Multiname, Op};

fn s(abc: &AbcFile, i: &Index<String>) -> String {
    if i.0 == 0 {
        return "*".into();
    }
    abc.constant_pool.strings.get(i.0 as usize - 1).map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or("?".into())
}

fn mn(abc: &AbcFile, i: u32) -> String {
    if i == 0 {
        return "*".into();
    }
    match abc.constant_pool.multinames.get(i as usize - 1) {
        Some(Multiname::QName { name, .. }) | Some(Multiname::QNameA { name, .. }) => s(abc, name),
        Some(Multiname::Multiname { name, .. }) | Some(Multiname::MultinameA { name, .. }) => s(abc, name),
        Some(Multiname::RTQName { name }) | Some(Multiname::RTQNameA { name }) => format!("rt:{}", s(abc, name)),
        Some(Multiname::TypeName { base_type, parameters }) => {
            format!("{}.<{}>", mn(abc, base_type.0), parameters.iter().map(|p| mn(abc, p.0)).collect::<Vec<_>>().join(","))
        }
        Some(m) => format!("{:?}", m),
        None => "?".into(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&args[1]).expect("read swf");
    let buf = swf::decompress_swf(&bytes[..]).expect("swf");
    let parsed = swf::parse_swf(&buf).expect("parse");
    let mut data = None;
    for t in &parsed.tags {
        match t {
            swf::Tag::DoAbc2(d) => data = Some(d.data.to_vec()),
            swf::Tag::DoAbc(d) => data = Some(d.to_vec()),
            _ => {}
        }
    }
    let data = data.expect("abc");
    let abc: AbcFile = swf::avm2::read::Reader::new(&data[..]).read().expect("abc parse");
    for a in &args[2..] {
        if let Some(f) = a.strip_prefix("has:") {
            // the classes with a member of that name
            for inst in &abc.instances {
                if inst.traits.iter().any(|t| mn(&abc, t.name.0) == f) {
                    println!("{}", mn(&abc, inst.name.0));
                }
            }
            continue;
        }
        if let Some(cn) = a.strip_prefix("class:") {
            for (ci, inst) in abc.instances.iter().enumerate() {
                if mn(&abc, inst.name.0) != cn {
                    continue;
                }
                println!("=== class {} #{} extends {}", cn, ci, mn(&abc, inst.super_name.0));
                for (st, t) in inst.traits.iter().map(|t| ("", t)).chain(abc.classes[ci].traits.iter().map(|t| ("static ", t))) {
                    use swf::avm2::types::TraitKind;
                    match &t.kind {
                        TraitKind::Slot { type_name, .. } | TraitKind::Const { type_name, .. } => {
                            println!("  {}slot {} : {}", st, mn(&abc, t.name.0), mn(&abc, type_name.0))
                        }
                        TraitKind::Method { method, .. } => println!("  {}method {} #{}", st, mn(&abc, t.name.0), method.0),
                        TraitKind::Getter { method, .. } => println!("  {}get {} #{}", st, mn(&abc, t.name.0), method.0),
                        TraitKind::Setter { method, .. } => println!("  {}set {} #{}", st, mn(&abc, t.name.0), method.0),
                        _ => {}
                    }
                }
            }
            continue;
        }
        let mi: usize = a.parse().expect("method index");
        let m = &abc.methods[mi];
        let ret = mn(&abc, m.return_type.0);
        let params: Vec<String> = m.params.iter().map(|p| mn(&abc, p.kind.0)).collect();
        println!("=== method {} {}({}) : {}", mi, s(&abc, &m.name), params.join(", "), ret);
        let Some(bi) = m.body else { println!("  (no body)"); continue };
        let body = &abc.method_bodies[bi.0 as usize];
        println!("  locals {} max_stack {} traits {}", body.num_locals, body.max_stack, body.traits.len());
        let insns = codegen::analyze::decode(body).expect("decode");
        for i in &insns {
            let text = match &i.op {
                Op::GetProperty { index } => format!("GetProperty {}", mn(&abc, index.0)),
                Op::SetProperty { index } => format!("SetProperty {}", mn(&abc, index.0)),
                Op::InitProperty { index } => format!("InitProperty {}", mn(&abc, index.0)),
                Op::GetLex { index } => format!("GetLex {}", mn(&abc, index.0)),
                Op::FindPropStrict { index } => format!("FindPropStrict {}", mn(&abc, index.0)),
                Op::FindProperty { index } => format!("FindProperty {}", mn(&abc, index.0)),
                Op::CallProperty { index, num_args } => format!("CallProperty {} ({})", mn(&abc, index.0), num_args),
                Op::CallPropVoid { index, num_args } => format!("CallPropVoid {} ({})", mn(&abc, index.0), num_args),
                Op::ConstructProp { index, num_args } => format!("ConstructProp {} ({})", mn(&abc, index.0), num_args),
                Op::Coerce { index } => format!("Coerce {}", mn(&abc, index.0)),
                Op::AsType { type_name } => format!("AsType {}", mn(&abc, type_name.0)),
                Op::IsType { index } => format!("IsType {}", mn(&abc, index.0)),
                Op::PushString { value } => format!("PushString {:?}", s(&abc, value)),
                Op::PushDouble { value } => format!("PushDouble {}", abc.constant_pool.doubles.get(value.0 as usize - 1).copied().unwrap_or(f64::NAN)),
                Op::PushInt { value } => format!("PushInt {}", abc.constant_pool.ints.get(value.0 as usize - 1).copied().unwrap_or(0)),
                o => format!("{:?}", o),
            };
            let text = match &i.op {
                Op::IfEq { .. } | Op::IfFalse { .. } | Op::IfGe { .. } | Op::IfGt { .. } | Op::IfLe { .. } | Op::IfLt { .. }
                | Op::IfNe { .. } | Op::IfNge { .. } | Op::IfNgt { .. } | Op::IfNle { .. } | Op::IfNlt { .. }
                | Op::IfStrictEq { .. } | Op::IfStrictNe { .. } | Op::IfTrue { .. } | Op::Jump { .. } => {
                    format!("{} -> {}", text.split(' ').next().unwrap(), i.targets[0])
                }
                _ => text,
            };
            println!("  {:5}: {}", i.pos, text);
        }
    }
}
