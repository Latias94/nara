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
            ("MATERIAL_HOOKS", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader::stock("AUTO_EXPOSURE", "pbr::auto_exposure"),
    BuiltinShader::stock("PBR_HIZ", "pbr::hiz"),
    BuiltinShader::stock("PBR_CULL", "pbr::cull"),
    BuiltinShader::stock("GTAO", "pbr::gtao"),
    BuiltinShader::stock("SSR_RESOLVE", "pbr::reflectance_resolve"),
    BuiltinShader::stock("MOTION_FULLSCREEN", "pbr::motion_fullscreen"),
    BuiltinShader {
        features: &[
            ("PBR_FULL", true),
            ("PBR_LIT", true),
            ("CUSTOM_MATERIAL", false),
            ("MATERIAL_HOOKS", false),
            ("PBR_TRANSMISSION", false),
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
    // Keep the stock material base stable for previously cooked shader products.
    let lut = core_shaders.join("pbr/froxel_lut.wesl");
    println!("cargo:rerun-if-changed={}", lut.display());
    let lut = fs::read_to_string(lut)?;
    let path = core_shaders.join("pbr/surface_view.wesl");
    println!("cargo:rerun-if-changed={}", path.display());
    let surface_view = fs::read_to_string(path)?;
    let (_, surface_view) = surface_view
        .split_once("// View fog declarations shared with material replay.")
        .ok_or("missing surface fog declarations")?;
    let surface_view = format!("{lut}\n{surface_view}");
    let transparent = include_str!("shaders/pbr/surface_view.wesl");
    fs::write(
        out.join("transparent_material.txt"),
        format!("{surface_view}{transparent}"),
    )?;
    let reflectance = core_shaders.join("post/reflectance_mesh.wesl");
    println!("cargo:rerun-if-changed={}", reflectance.display());
    let source = fs::read_to_string(reflectance)?;
    let basis = core_shaders.join("post/reflection_basis.wesl");
    println!("cargo:rerun-if-changed={}", basis.display());
    let basis = fs::read_to_string(basis)?;
    let (outputs, rest) = source
        .split_once("// Full PBR layer attenuation.")
        .ok_or("missing reflectance outputs")?;
    let (full, rest) = rest
        .split_once("// Lean PBR layer attenuation.")
        .ok_or("missing full PBR replay")?;
    let (lean, rest) = rest
        .split_once("// Lit material replay.")
        .ok_or("missing lean PBR replay")?;
    let (lit, rest) = rest
        .split_once("// Unlit material replay.")
        .ok_or("missing lit replay")?;
    let (unlit, entries) = rest
        .split_once("// Material replay entry points.")
        .ok_or("missing unlit replay")?;
    for (tier, layers, value) in [
        ("full", full, lit),
        ("lean", lean, lit),
        ("unlit", "", unlit),
    ] {
        fs::write(
            out.join(format!("reflectance_{tier}.txt")),
            format!("{surface_view}{outputs}{basis}{layers}{value}{entries}"),
        )?;
    }
    Ok(())
}
