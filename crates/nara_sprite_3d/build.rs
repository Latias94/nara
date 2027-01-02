use std::error::Error;

#[cfg(feature = "wgpu")]
use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins_dedup,
};

#[cfg(feature = "wgpu")]
const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        features: &[("PER_SAMPLE", false), ("DEPTH_MAP", false)],
        ..BuiltinShader::stock("SPRITE_3D", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &[("PER_SAMPLE", true), ("DEPTH_MAP", false)],
        ..BuiltinShader::stock("SPRITE_3D_MSAA", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &[("PER_SAMPLE", false), ("DEPTH_MAP", true)],
        ..BuiltinShader::stock("SPRITE_3D_DEPTH_MAP", "sprite3d::sprite3d")
    },
    BuiltinShader {
        features: &[("PER_SAMPLE", true), ("DEPTH_MAP", true)],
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
