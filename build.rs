//! Compiles the shaders, so that building needs no tool besides Cargo.

use std::path::Path;

use naga::back::spv;
use naga::proc::{BoundsCheckPolicies, BoundsCheckPolicy};
use naga::valid::{Capabilities, ValidationFlags, Validator};

fn main() {
    for name in ["flops", "read"] {
        let source = format!("src/bench/gpu/{name}.wgsl");
        println!("cargo:rerun-if-changed={source}");
        let text = std::fs::read_to_string(&source).expect("the shader is in the repository");
        let module = naga::front::wgsl::parse_str(&text)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string_with_path(&text, &source)));
        let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap_or_else(|error| panic!("{source}: {error:?}"));
        // The checks naga adds for shaders of strangers would be part of what is measured.
        let unchecked = BoundsCheckPolicy::Unchecked;
        let options = spv::Options {
            lang_version: (1, 3),
            flags: spv::WriterFlags::empty(),
            bounds_check_policies: BoundsCheckPolicies {
                index: unchecked,
                buffer: unchecked,
                ..Default::default()
            },
            force_loop_bounding: false,
            ..Default::default()
        };
        let words = spv::write_vec(&module, &info, &options, None)
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let out = std::env::var_os("OUT_DIR").expect("Cargo sets it");
        std::fs::write(Path::new(&out).join(format!("{name}.spv")), bytes)
            .expect("Cargo made the folder");
    }
}
