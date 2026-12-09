use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FOLIAGE_CULL_3D", "world3d::foliage_cull")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FOLIAGE_3D", "world3d::foliage")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("TERRAIN_3D", "world3d::terrain")
    },
    BuiltinShader {
        features: &[
            ("PBR_LIT", true),
            ("PBR_FULL", false),
            ("CUSTOM_MATERIAL", false),
        ],
        ..BuiltinShader::stock("WATER_3D", "world3d::water")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FFT_OCEAN_3D", "world3d::fft_ocean")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("CLOUDS_NOISE_3D", "world3d::clouds_noise")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("CLOUDS_3D", "world3d::clouds")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("GODRAYS_3D", "world3d::godrays")
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let render_3d_shaders = dependency_shaders_dir("DEP_NARA_RENDER_3D_SHADERS_SHADERS_DIR")?;
    let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_CORE_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, render_3d_shaders, core_shaders]);
    write_builtins(&resolver, SHADERS)?;
    Ok(())
}
