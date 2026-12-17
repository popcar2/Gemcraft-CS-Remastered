//! Developer tool: machine-code offset -> bytecode position map of one method.
//! cargo run -p codegen --example srcmap -- path/to/gc-cs-steam.swf METHOD > map.txt [code.bin]
//! Lines: "start end pos" (hex offsets in the method's code, decimal bytecode position).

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
    let mi: usize = args[2].parse().expect("method index");
    let (code, map) = codegen::srcmap(&data.expect("abc"), codegen::Target::host(), mi).expect("compile");
    println!("# size {:x}", code.len());
    if let Some(out) = args.get(3) {
        std::fs::write(out, &code).expect("write code");
    }
    for (a, b, p) in map {
        println!("{:x} {:x} {}", a, b, p);
    }
}
