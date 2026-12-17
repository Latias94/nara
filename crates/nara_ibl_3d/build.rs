use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        name: "IBL_BAKE",
        entry: "pbr::ibl_bake",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("ATMOSPHERIC_IBL", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "IBL_ATMOSPHERIC_PROJECT",
        entry: "pbr::ibl_bake",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("ATMOSPHERIC_IBL", true)],
        capabilities: BuiltinCapabilities::Default,
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, pbr, core]);
    write_builtins_dedup(&resolver, SHADERS)?;
    Ok(())
}
