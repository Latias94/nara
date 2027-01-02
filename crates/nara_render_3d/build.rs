use std::{env, error::Error, path::PathBuf};

#[cfg(feature = "wgpu")]
use nara_shader_build::build::{
    BuiltinCapabilities, BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup_with_compute_reflections, write_builtins_dedup_with_fragments,
};
#[cfg(feature = "wgpu")]
use std::fs;
#[cfg(feature = "wgpu")]
use wesl::{Feature, Features, pass::condcomp, syntax::TranslationUnit};

#[cfg(feature = "wgpu")]
const fn motion_features(per_sample: bool) -> [(&'static str, bool); 11] {
    [
        ("PBR_FULL", true),
        ("PBR_LIT", true),
        ("CUSTOM_MATERIAL", false),
        ("MATERIAL_HOOKS", false),
        ("CUSTOM_SHADOW_COVERAGE", false),
        ("PBR_TRANSMISSION", false),
        ("VIEW_CLOUD_SHADOW", false),
        ("VIEW_WIND_FIELD", false),
        ("COOK_MATERIAL_ABI", false),
        ("BINDLESS_MATERIALS", false),
        ("MOTION_SAMPLE", per_sample),
    ]
}

#[cfg(feature = "wgpu")]
const SHADERS: &[BuiltinShader] = &[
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
            ("VIEW_CLOUD_SHADOW", false),
            ("VIEW_WIND_FIELD", false),
            ("COOK_MATERIAL_ABI", false),
            ("BINDLESS_MATERIALS", false),
        ],
        capabilities: BuiltinCapabilities::Default,
    },
    BuiltinShader::stock("SSR_RESOLVE", "pbr::reflectance_resolve"),
    BuiltinShader::stock("XRAY_COMPOSITE", "pbr::xray_composite"),
    BuiltinShader::stock("MOTION_FULLSCREEN", "pbr::motion_fullscreen"),
    BuiltinShader {
        features: &motion_features(false),
        ..BuiltinShader::stock("MOTION_MESH", "pbr::motion_mesh")
    },
    BuiltinShader {
        features: &motion_features(true),
        ..BuiltinShader::stock("MOTION_MESH_MSAA", "pbr::motion_mesh")
    },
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
            ("BINDLESS_MATERIALS", false),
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

#[cfg(feature = "wgpu")]
const CULL_SHADERS: &[BuiltinShader] = &[
    BuiltinShader {
        features: &motion_features(false),
        ..BuiltinShader::stock("DEFORM_PRE_SKIN", "pbr::deform_pre_skin")
    },
    BuiltinShader::stock("CLUSTER_CULL", "pbr::cluster_cull"),
    BuiltinShader::stock("PBR_CULL", "cull"),
    BuiltinShader::stock("REGION_HIZ", "pbr::region_hiz"),
    BuiltinShader::stock("PBR_SHADOW_CULL", "shadow_cull"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    #[cfg(not(feature = "wgpu"))]
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "wgpu")]
    compile_shaders(shaders)?;
    Ok(())
}

#[cfg(feature = "wgpu")]
fn compile_shaders(shaders: PathBuf) -> Result<(), Box<dyn Error>> {
    let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::default()
        .mount_namespaces(
            shaders.clone(),
            &["cull", "frustum", "pbr", "run_scan", "shadow_cull"],
        )
        .mount_namespaces(pbr.clone(), &["pbr", "mtoon"])
        .mount_namespaces(core, &["core", "post"]);
    let mut fragments = Vec::new();
    let motion = [
        pbr.join("pbr/motion_view.wesl"),
        shaders.join("pbr/motion_mesh.wesl"),
    ];
    for (name, per_sample) in [("motion_material", false), ("motion_material_msaa", true)] {
        add_replay(
            &resolver,
            &mut fragments,
            name,
            &motion,
            &[("MOTION_SAMPLE", per_sample)],
        )?;
    }
    let fog = ["pbr/froxel_lut.wesl", "pbr/surface_view.wesl"].map(|path| pbr.join(path));
    let [lut, surface] = fog;
    add_replay(
        &resolver,
        &mut fragments,
        "transparent_material",
        &[
            lut.clone(),
            surface.clone(),
            shaders.join("pbr/transparent_mesh.wesl"),
        ],
        &[],
    )?;
    for (name, full) in [("normal_material", false), ("normal_material_full", true)] {
        add_replay(
            &resolver,
            &mut fragments,
            name,
            &[
                lut.clone(),
                surface.clone(),
                pbr.join("pbr/surface_clip.wesl"),
                shaders.join("pbr/shading_normal.wesl"),
                shaders.join("pbr/normal_mesh.wesl"),
            ],
            &[("PBR_FULL", full)],
        )?;
    }
    for (name, normal, velocity) in [
        ("mrt_normal", true, false),
        ("mrt_velocity", false, true),
        ("mrt_both", true, true),
        ("mrt_glass_normal", true, false),
        ("mrt_glass_both", true, true),
    ] {
        let mut modules = Vec::new();
        if velocity {
            modules.extend(motion.clone());
        }
        if normal {
            // Full PBR scene-color and stock transmission shaders import this view for fog.
            if !name.starts_with("mrt_glass") {
                modules.extend([lut.clone(), surface.clone()]);
            }
            modules.push(shaders.join("pbr/shading_normal.wesl"));
        }
        modules.push(shaders.join("pbr/opaque_mrt.wesl"));
        add_replay(
            &resolver,
            &mut fragments,
            name,
            &modules,
            &[
                ("MOTION_SAMPLE", false),
                ("NORMAL", normal),
                ("VELOCITY", velocity),
            ],
        )?;
    }
    let replay = [
        lut,
        surface,
        pbr.join("pbr/surface_clip.wesl"),
        pbr.join("pbr/reflection_basis.wesl"),
        shaders.join("pbr/reflectance_mesh.wesl"),
    ];
    for (name, full, lit) in [
        ("reflectance_full", true, true),
        ("reflectance_lean", false, true),
        ("reflectance_unlit", false, false),
    ] {
        add_replay(
            &resolver,
            &mut fragments,
            name,
            &replay,
            &[("PBR_FULL", full), ("PBR_LIT", lit)],
        )?;
    }
    // The shader builder exposes separate catalogs for reflected compute entries and
    // material fragments. Keep the entire reflected pool together for relative includes.
    let out = write_builtins_dedup_with_compute_reflections(
        &resolver,
        CULL_SHADERS,
        "::nara_render_core",
    )?
    .out;
    let culling = out.join("culling");
    fs::create_dir_all(&culling)?;
    for file in ["builtins.rs", "builtins.pool.wgsl", "builtins.ops.bin"] {
        fs::rename(out.join(file), culling.join(file))?;
    }
    write_builtins_dedup_with_fragments(&resolver, SHADERS, fragments)?;
    Ok(())
}

#[cfg(feature = "wgpu")]
fn add_replay(
    resolver: &MultiRootResolver,
    fragments: &mut Vec<(&'static str, String)>,
    name: &'static str,
    modules: &[PathBuf],
    settings: &[(&str, bool)],
) -> Result<(), Box<dyn Error>> {
    let mut features = Features {
        default: Feature::Error,
        ..Features::default()
    };
    for &(feature, enabled) in settings {
        features.set(feature, enabled);
    }
    let mut wgsl = String::new();
    for path in modules {
        let source = resolver.read_fragment(path)?;
        let mut unit: TranslationUnit = source
            .parse()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        condcomp(&mut unit, &features).map_err(|error| format!("{}: {error}", path.display()))?;
        // The material base supplies imported declarations. Emit only the replay modules.
        unit.imports.clear();
        wgsl.push_str(&nara_shader_build::lowering::emit(&unit, |_, _, _| {}));
    }
    // Keep all extension symbols in the collision-free namespace used by the pose remapper.
    if name.starts_with("mrt_glass") {
        wgsl = wgsl.replace(
            "nara_surface_shading_normal",
            "nara_motion_surface_shading_normal",
        );
    } else if name.starts_with("mrt_") {
        wgsl = wgsl.replace("nara_surface_", "nara_motion_surface_");
    }
    fragments.push((name, wgsl));
    Ok(())
}
