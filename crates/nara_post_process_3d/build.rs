use std::{env, error::Error, fs, path::PathBuf};

use wesl::{Feature, Features, pass::condcomp, syntax::TranslationUnit};

use nara_shader_build::build::{
    BuiltinShader, MultiRootResolver, dependency_shaders_dir, write_builtins,
};

fn main() -> Result<(), Box<dyn Error>> {
    let shaders =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?)
            .join("shaders");
    let core = dependency_shaders_dir("DEP_NARA_RENDER_CORE_SHADERS_SHADERS_DIR")?;
    let pbr = dependency_shaders_dir("DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR")?;
    let replay = [
        pbr.join("pbr/froxel_lut.wesl"),
        pbr.join("pbr/surface_view.wesl"),
        pbr.join("pbr/surface_clip.wesl"),
        shaders.join("post/reflection_basis.wesl"),
        shaders.join("post/reflectance_mesh.wesl"),
    ];
    let resolver = MultiRootResolver::new([shaders, pbr, core]);
    let out = write_builtins(
        &resolver,
        &[
            BuiltinShader::stock("CAMERA_POST", "post::camera_post"),
            BuiltinShader::stock("SSR", "post::ssr"),
        ],
    )?;
    for (tier, full, lit) in [
        ("full", true, true),
        ("lean", false, true),
        ("unlit", false, false),
    ] {
        let mut features = Features {
            default: Feature::Error,
            ..Features::default()
        };
        features.set("PBR_FULL", full);
        features.set("PBR_LIT", lit);
        let mut wgsl = String::new();
        for module in &replay {
            let src = fs::read_to_string(module)?;
            let mut syntax: TranslationUnit = src
                .parse()
                .map_err(|error| format!("{}: {error}", module.display()))?;
            condcomp(&mut syntax, &features)
                .map_err(|error| format!("{}: {error}", module.display()))?;
            // The material shader supplies the imports before these functions are appended.
            syntax.imports.clear();
            wgsl.push_str(&nara_shader_build::lowering::emit(&syntax, |_, _, _| {}));
        }
        fs::write(out.join(format!("reflectance_{tier}.wgsl")), wgsl)?;
    }
    Ok(())
}
