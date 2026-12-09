use std::{env, error::Error, fs, path::PathBuf};

use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins,
};

const SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        capabilities: BuiltinCapabilities::Empty,
        ..BuiltinShader::stock("PBR_PACK_LAYER", "pbr::pack_layer")
    },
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
    BuiltinShader {
        name: "ATMOSPHERIC_SKY",
        entry: "pbr::sky",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[
            ("PBR_FULL", false),
            ("PBR_LIT", false),
            ("CUSTOM_MATERIAL", true),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader::stock("AUTO_EXPOSURE", "pbr::auto_exposure"),
    BuiltinShader::stock("PBR_HIZ", "pbr::hiz"),
    BuiltinShader::stock("PBR_CULL", "pbr::cull"),
    BuiltinShader::stock("GTAO", "pbr::gtao"),
    BuiltinShader::stock("MOTION_FULLSCREEN", "pbr::motion_fullscreen"),
    BuiltinShader {
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", false),
        ],
        ..BuiltinShader::stock("MOTION_MESH", "pbr::motion_mesh")
    },
    BuiltinShader::stock("GPU_PARTICLES", "pbr::gpu_particles"),
    BuiltinShader {
        name: "PBR_VFX",
        entry: "pbr::vfx",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("VFX_MSAA", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "PBR_VFX_MSAA",
        entry: "pbr::vfx",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("VFX_MSAA", true)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "DECALS",
        entry: "pbr::decals",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("DECAL_MSAA", false)],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader {
        name: "DECALS_MSAA",
        entry: "pbr::decals",
        hooks: &[],
        hook_metadata: HookMetadata::None,
        features: &[("DECAL_MSAA", true)],
        capabilities: BuiltinCapabilities::Default,
    },
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    let core_shaders = dependency_shaders_dir("DEP_NARA_RENDER_CORE_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::new([shaders, core_shaders.clone()]);
    let out = write_builtins(&resolver, SHADERS)?;
    // Material bases already contain the imported PBR declarations and their authored hooks.
    let view = include_str!("shaders/pbr/motion_view.wesl");
    let (_, replay) = include_str!("shaders/pbr/motion_mesh.wesl")
        .split_once("// Material replay declarations.")
        .ok_or("missing material replay declarations")?;
    fs::write(out.join("motion_material.txt"), format!("{view}\n{replay}"))?;
    let reflectance = core_shaders.join("post/reflectance_mesh.wesl");
    let packing = core_shaders.join("post/surface_reflectance.wesl");
    println!("cargo:rerun-if-changed={}", reflectance.display());
    println!("cargo:rerun-if-changed={}", packing.display());
    let source = fs::read_to_string(reflectance)?;
    let (_, replay) = source
        .split_once("// Material replay declarations.")
        .ok_or("missing reflectance replay declarations")?;
    let source = fs::read_to_string(packing)?;
    let (encoder, _) = source
        .split_once("// Decode for screen-space reflections.")
        .ok_or("missing reflectance encoder")?;
    fs::write(
        out.join("reflectance_material.txt"),
        format!("{encoder}\n{replay}"),
    )?;
    Ok(())
}
