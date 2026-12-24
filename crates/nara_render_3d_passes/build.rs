use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("AUTO_EXPOSURE", "pbr::auto_exposure"),
    BuiltinShader::stock("GTAO", "pbr::gtao"),
    // Resolve the stock fragment sampling helpers without enabling lighting or hooks.
    BuiltinShader {
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", false),
            ("MATERIAL_HOOKS", false),
            ("PBR_TRANSMISSION", false),
            ("VIEW_CLOUD_SHADOW", false),
            ("VIEW_WIND_FIELD", false),
            ("COOK_MATERIAL_ABI", false),
            ("DIRECT_LIGHT_HOOK", false),
            ("INDIRECT_LIGHT_HOOK", false),
            ("CUSTOM_SHADOW_COVERAGE", false),
        ],
        ..BuiltinShader::stock("SELECTION", "pbr::selection")
    },
    BuiltinShader::stock("FEATURE_SURFACES", "pbr::feature_surfaces"),
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("PBR_PACK_LAYER", "pbr::pack_layer")
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, pbr, core]);
    write_builtins_dedup(&resolver, SHADERS)?;
    Ok(())
}
