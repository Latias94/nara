use std::{env, fs, path::PathBuf};

use nara_render_frame::shader::PostProcessShaderAsset;

fn main() {
    println!("cargo:rerun-if-changed=src/amber.wgsl");
    let shader = PostProcessShaderAsset::cook_wgsl(include_str!("src/amber.wgsl"))
        .expect("validate and reflect the amber post-process shader");
    let output = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build output directory"));
    fs::write(output.join("amber.npps"), shader).expect("write the cooked amber shader");
}
