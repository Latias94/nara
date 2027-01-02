use std::error::Error;

#[cfg(feature = "wgpu")]
use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins_dedup,
};

#[cfg(feature = "wgpu")]
const fn sprite_features(per_sample: bool, depth_map: bool) -> [(&'static str, bool); 10] {
    [
        ("PER_SAMPLE", per_sample),
        ("DEPTH_MAP", depth_map),
        ("PBR_LIT", true),
        ("PBR_FULL", false),
        ("BINDLESS_MATERIALS", false),
        ("CUSTOM_MATERIAL", false),
        ("MATERIAL_HOOKS", false),
        ("VIEW_CLOUD_SHADOW", false),
        ("VIEW_WIND_FIELD", false),
        ("COOK_MATERIAL_ABI", false),
    ]
}

#[cfg(feature = "wgpu")]
const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        features: &sprite_features(false, false),
        ..BuiltinShader::stock("SPRITE_3D", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &sprite_features(true, false),
        ..BuiltinShader::stock("SPRITE_3D_MSAA", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &sprite_features(false, true),
        ..BuiltinShader::stock("SPRITE_3D_DEPTH_MAP", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &sprite_features(true, true),
        ..BuiltinShader::stock("SPRITE_3D_DEPTH_MAP_MSAA", "sprite3d::sprite3d")
    },
    BuiltinShader::stock("SPRITE_3D_LAYER_COMPOSITE", "sprite3d::layer_composite"),
];

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(not(feature = "wgpu"))]
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "wgpu")]
    {
        let shaders = std::path::PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?,
        )
        .join("shaders");
        let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
        let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
        let resolver = MultiRootResolver::default()
            .mount_namespaces(shaders, &["sprite3d"])
            .mount_namespaces(pbr, &["pbr", "mtoon"])
            .mount_namespaces(core, &["core", "post"]);
        write_builtins_dedup(&resolver, SHADERS)?;
    }
    Ok(())
}
