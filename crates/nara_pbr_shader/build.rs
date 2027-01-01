use std::{env, error::Error, path::PathBuf};

use nara_shader_build::build::{
    BuiltinShader, HookMetadata, MultiRootResolver, dependency_shaders_dir,
    write_builtins_dedup_with_fragments,
};

#[path = "build_shaders/material_3d.rs"]
mod material_3d;

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    println!("cargo:shaders_dir={}", shaders.display());
    println!("cargo:rerun-if-changed=build_shaders/material_3d.rs");
    let core = dependency_shaders_dir("DEP_NARA_RENDER_SHADERS_SHADERS_DIR")?;
    let resolver = MultiRootResolver::default()
        .mount_namespaces(shaders.clone(), &["pbr", "mtoon"])
        .mount_namespaces(core, &["core", "post"]);
    let emit_hook_metadata = env::var_os("CARGO_FEATURE_SHADER_REFLECT").is_some();
    let specs: Vec<BuiltinShader> = material_3d::SHADERS
        .iter()
        .chain(material_3d::LIT_VIEW_VARIANTS.iter().flatten())
        .map(|spec| BuiltinShader {
            name: spec.name,
            entry: spec.entry,
            hooks: spec.hooks,
            // The public base fingerprint includes the default hooks even without reflection.
            hook_metadata: if emit_hook_metadata
                || matches!(spec.hook_metadata, HookMetadata::ReservedNamesAndDefaults)
            {
                spec.hook_metadata
            } else {
                HookMetadata::None
            },
            features: spec.features,
            capabilities: spec.capabilities,
        })
        .collect();
    // Only OIT pipelines append these declarations to the stock mesh module.
    // The material supplies the imports, including the camera and mesh varyings.
    let mut oit = String::new();
    for module in ["froxel_lut", "surface_view", "oit_accum"] {
        let path = shaders.join("pbr").join(format!("{module}.wesl"));
        let unit = resolver
            .read_fragment(&path)?
            .parse()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        oit.push_str(&nara_shader_build::lowering::emit(&unit, |_, _, _| {}));
    }
    let builtins =
        write_builtins_dedup_with_fragments(&resolver, specs.iter(), vec![("oit_material", oit)])?;
    material_3d::write_view_selector(&builtins.out, &specs)?;
    Ok(())
}
