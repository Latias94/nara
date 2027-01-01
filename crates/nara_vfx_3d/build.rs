use std::error::Error;

#[cfg(feature = "wgpu")]
use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins_dedup,
};

#[cfg(feature = "wgpu")]
const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("GPU_PARTICLES", "vfx3d::gpu_particles"),
    BuiltinShader {
        features: &[("MSAA", true)],
        ..BuiltinShader::stock("VFX", "vfx3d::vfx")
    },
    BuiltinShader {
        features: &[("MSAA", false)],
        ..BuiltinShader::stock("VFX_1X", "vfx3d::vfx")
    },
    BuiltinShader {
        features: &[("MSAA", true)],
        ..BuiltinShader::stock("DECALS", "vfx3d::decals")
    },
    BuiltinShader {
        features: &[("MSAA", false)],
        ..BuiltinShader::stock("DECALS_1X", "vfx3d::decals")
    },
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
            .mount_namespaces(shaders, &["vfx3d"])
            .mount_namespaces(pbr, &["pbr", "mtoon"])
            .mount_namespaces(core, &["core", "post"]);
        write_builtins_dedup(&resolver, SHADERS)?;
    }
    Ok(())
}
