use std::error::Error;

#[cfg(feature = "render")]
use std::{env, path::PathBuf};

#[cfg(feature = "render")]
use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup,
};

#[cfg(feature = "render")]
const PBR_FEATURES: &[(&str, bool)] = &pbr_features(false, false);

#[cfg(feature = "render")]
const fn features(
    water_hook: bool,
    water_reactive: bool,
    per_sample: bool,
) -> [(&'static str, bool); 13] {
    [
        ("PER_SAMPLE", per_sample),
        ("WATER_HOOK", water_hook),
        ("WATER_REACTIVE", water_reactive),
        ("PBR_LIT", true),
        ("PBR_FULL", false),
        ("BINDLESS_MATERIALS", false),
        ("CUSTOM_MATERIAL", false),
        ("MATERIAL_HOOKS", false),
        ("VIEW_CLOUD_SHADOW", false),
        ("VIEW_WIND_FIELD", false),
        ("COOK_MATERIAL_ABI", false),
        // Water-2B
        ("SHALLOW_REACTIVE", false),
        ("WATERFALL_REACTIVE", false),
    ]
}

#[cfg(feature = "render")]
const fn pbr_features(water_hook: bool, water_reactive: bool) -> [(&'static str, bool); 13] {
    features(water_hook, water_reactive, false)
}

#[cfg(feature = "render")]
const fn water2b_features(
    shallow_reactive: bool,
    waterfall_reactive: bool,
) -> [(&'static str, bool); 13] {
    [
        ("PER_SAMPLE", false),
        ("WATER_HOOK", false),
        ("WATER_REACTIVE", false),
        ("PBR_LIT", true),
        ("PBR_FULL", false),
        ("BINDLESS_MATERIALS", false),
        ("CUSTOM_MATERIAL", false),
        ("MATERIAL_HOOKS", false),
        ("VIEW_CLOUD_SHADOW", false),
        ("VIEW_WIND_FIELD", false),
        ("COOK_MATERIAL_ABI", false),
        ("SHALLOW_REACTIVE", shallow_reactive),
        ("WATERFALL_REACTIVE", waterfall_reactive),
    ]
}

#[cfg(feature = "render")]
const SHADERS: &[BuiltinShader] = &[
    BuiltinShader::stock("HYDROLOGY", "world3d::hydrology"),
    BuiltinShader::stock("SURFACE_ACCUMULATION", "world3d::surface_accumulation"),
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: PBR_FEATURES,
        ..BuiltinShader::stock("FOLIAGE_CULL_3D", "world3d::foliage_cull")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: PBR_FEATURES,
        ..BuiltinShader::stock("FOLIAGE_3D", "world3d::foliage")
    },
    BuiltinShader {
        features: &features(false, false, true),
        ..BuiltinShader::stock("FOLIAGE_3D_MSAA", "world3d::foliage")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FOLIAGE_TRAIL_3D", "world3d::foliage_trail")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: PBR_FEATURES,
        ..BuiltinShader::stock("TERRAIN_3D", "world3d::terrain")
    },
    BuiltinShader {
        features: PBR_FEATURES,
        ..BuiltinShader::stock("WATER_3D", "world3d::water")
    },
    BuiltinShader {
        features: &pbr_features(true, false),
        ..BuiltinShader::stock("WATER_CUSTOM", "world3d::water")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: &pbr_features(false, true),
        ..BuiltinShader::stock("WATER_REACTIVE", "world3d::water")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: PBR_FEATURES,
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
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("FROXEL_INJECT", "world3d::froxel_inject")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: PBR_FEATURES,
        ..BuiltinShader::stock("FROXEL_LIGHT", "world3d::froxel_light")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock(
            "FROXEL_TEMPORAL_INTEGRATE",
            "world3d::froxel_temporal_integrate",
        )
    },
    BuiltinShader::stock("FROXEL_APPLY", "world3d::froxel_apply"),
    // Water-2B
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("WATER_WAKE_SWE", "world3d::water_wake_swe")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("SHALLOW_WATER_SWE", "world3d::shallow_water_swe")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: &water2b_features(false, false),
        ..BuiltinShader::stock("SHALLOW_WATER_3D", "world3d::shallow_water")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: &water2b_features(true, false),
        ..BuiltinShader::stock("SHALLOW_WATER_REACTIVE", "world3d::shallow_water")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: &water2b_features(false, false),
        ..BuiltinShader::stock("WATERFALL_3D", "world3d::waterfall")
    },
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        features: &water2b_features(false, true),
        ..BuiltinShader::stock("WATERFALL_REACTIVE", "world3d::waterfall")
    },
    // Water-2A
    BuiltinShader {
        features: PBR_FEATURES,
        ..BuiltinShader::stock("WATER_CAUSTICS", "world3d::water_caustics")
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(not(feature = "render"))]
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "render")]
    {
        compile_shaders()?;
        wind_sway::compile()?;
    }
    Ok(())
}

#[cfg(feature = "render")]
mod wind_sway {
    use std::{env, error::Error, fs, path::PathBuf};

    use nara_pbr_shader::{Material3dOptions, MaterialLayoutTier, compile_material_3d};
    use nara_render_frame::material::{self, MaterialParameters, Vec4};

    include!("src/trees/phenology_parameters.rs");

    pub(super) fn compile() -> Result<(), Box<dyn Error>> {
        const SOURCE: &str = include_str!("src/trees/seasonal.3d.wesl");
        println!("cargo:rerun-if-changed=src/trees/seasonal.3d.wesl");
        println!("cargo:rerun-if-changed=src/trees/phenology_parameters.rs");

        let shader = compile_material_3d(
            SOURCE,
            Some(&TreePhenologyParameters::parameter_layout()?),
            Material3dOptions {
                tier: MaterialLayoutTier::LeanPbr,
                vertex_bounds_padding: WIND_BOUNDS_PADDING,
                ..Default::default()
            },
        )?;
        if shader.previous_parameters_binding().is_some() {
            return Err("tree displacement requires a historical material uniform".into());
        }

        let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing output directory")?);
        fs::write(out.join("tree_wind.wgsl"), shader.source())?;
        fs::write(
            out.join("tree_wind.rs"),
            format!(
                r#"BuiltinMaterial3d {{
    source: include_str!("tree_wind.wgsl"),
    authored_offset: {},
    digest: {:?},
    bindings: &{:?},
    options: {:?},
    hooks: {:?},
    view_resources: {:?},
}}"#,
                shader.source().len() - SOURCE.len(),
                shader.digest(),
                shader.resource_layout().bindings(),
                shader.options(),
                shader.hooks(),
                shader.view_resources(),
            ),
        )?;
        Ok(())
    }
}

#[cfg(feature = "render")]
fn compile_shaders() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let pbr_shaders = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::default()
        .mount_namespaces(shaders, &["world3d"])
        .mount_namespaces(pbr_shaders, &["pbr", "mtoon"])
        .mount_namespaces(core_shaders, &["core", "post"]);
    write_builtins_dedup(&resolver, SHADERS)?;
    Ok(())
}
