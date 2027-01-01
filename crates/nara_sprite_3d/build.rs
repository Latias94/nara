use std::error::Error;

#[cfg(feature = "wgpu")]
use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins_dedup,
};

#[cfg(feature = "wgpu")]
const SHADERS: &[BuiltinShader] = &[BuiltinShader::stock("SPRITE_3D", "sprite3d::sprite3d")];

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
        write_builtins_dedup(&MultiRootResolver::new([shaders, pbr, core]), SHADERS)?;
    }
    Ok(())
}
