# Third-party licenses

| Component | Used for | License |
|-----------|----------|---------|
| [Ruffle](https://github.com/ruffle-rs/ruffle) (`swf` crate, pinned rev `37482e35`), and algorithms ported from Ruffle's source | SWF/ABC parsing; reference behaviour for Flash APIs (frame phases, width/height setters, Flash's un-premultiply table) | MIT or Apache-2.0 (used under MIT, notice in `LICENSE`) |
| [zune-jpeg](https://github.com/etemesi254/zune-image) | Decoding the game's JPEG images | MIT or Apache-2.0 or Zlib |
| [Cranelift](https://github.com/bytecodealliance/wasmtime/tree/main/cranelift) | Native code generation in the recompiler | Apache-2.0 WITH LLVM-exception |

The full list of Rust dependencies and their licenses is in `Cargo.lock`;
release builds regenerate this file from it.
