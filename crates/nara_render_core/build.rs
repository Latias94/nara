use std::{env, error::Error, fmt::Write as _, fs, path::Path, process::ExitCode};

use naga::valid::{Capabilities, ValidationFlags, Validator};
use wesl::{Feature, ManglerKind, ModulePath, VirtualResolver, Wesl};

#[path = "src/shader/lowering.rs"]
mod lowering;

const PUBLIC_HELPERS: [&str; 4] = ["core::color", "core::math", "pbr::brdf", "post::fullscreen"];

fn main() -> ExitCode {
    match build() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn build() -> Result<(), Box<dyn Error>> {
    let shaders = Path::new("shaders");
    println!("cargo:rerun-if-changed={}", shaders.display());
    let out = env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?;
    let out = Path::new(&out);
    let mut builtins = String::new();
    for (name, entry) in [
        ("CANVAS", "post::canvas"),
        ("POST_PROCESS", "post::composite"),
        ("POST_EFFECTS", "post::effects"),
        ("DEBUG_LINES", "core::debug_lines"),
        ("EDITOR_GIZMO", "core::editor_gizmo"),
        ("LIGHTING_2D", "render2d::lighting"),
        ("SPRITE_QUAD", "render2d::quad"),
        ("SPRITE_QUAD_MATERIAL", "render2d::quad"),
        ("TILE_VERTEX_UNIFORM", "render2d::tile_vertex"),
        ("TILE_VERTEX_IMMEDIATE", "render2d::tile_vertex"),
        ("PBR", "pbr::mesh"),
        ("PBR_MATERIAL", "pbr::mesh"),
        ("IBL_BAKE", "pbr::ibl_bake"),
        ("MSAA_DEPTH", "pbr::msaa"),
        ("GTAO", "pbr::gtao"),
        ("PBR_VFX", "pbr::vfx"),
        ("PBR_VFX_MSAA", "pbr::vfx"),
        ("DECALS", "pbr::decals"),
        ("DECALS_MSAA", "pbr::decals"),
    ] {
        let mut compiler = Wesl::new(shaders);
        compiler
            .set_options(lowering::options())
            .set_missing_feature_behavior(Feature::Error)
            .set_mangler(ManglerKind::None);
        let capabilities = if entry == "render2d::tile_vertex" {
            let immediate = name == "TILE_VERTEX_IMMEDIATE";
            compiler.set_feature("TILE_IMMEDIATE", immediate);
            if immediate {
                Capabilities::IMMEDIATES
            } else {
                Capabilities::empty()
            }
        } else {
            if entry == "pbr::mesh" {
                compiler.set_feature("DEPTH_MASK", name == "PBR");
            } else if entry == "pbr::decals" {
                compiler.set_feature("DECAL_MSAA", name == "DECALS_MSAA");
            } else if entry == "pbr::vfx" {
                compiler.set_feature("VFX_MSAA", name == "PBR_VFX_MSAA");
            }
            Capabilities::default()
        };
        let root = format!("package::{entry}").parse()?;
        let mut compiled = compiler
            .compile(&root)
            .map_err(|error| format!("{name}: {error}"))?;
        let mut wgsl = lowering::emit(&compiled.syntax, |_, _, _| {});
        if name == "TILE_VERTEX_IMMEDIATE" {
            const PLACEHOLDER: &str = "var<private> tile_view: TileView;";
            if wgsl.matches(PLACEHOLDER).count() != 1 {
                return Err("TILE_VERTEX_IMMEDIATE: expected one tile view declaration".into());
            }
            // The WESL 0.3 parser predates the WGPU 30 immediate address space.
            wgsl = wgsl.replace(PLACEHOLDER, "var<immediate> tile_view: TileView;");
        }
        validate_wgsl(name, &wgsl, capabilities)?;

        let hook = match name {
            "SPRITE_QUAD_MATERIAL" => Some("material_fragment"),
            "PBR_MATERIAL" => Some("material_color"),
            _ => None,
        };
        let wgsl = if let Some(hook) = hook {
            let declarations = &mut compiled.syntax.global_declarations;
            let count = declarations.len();
            declarations.retain(|node| {
                !matches!(node.node(), wesl::syntax::GlobalDeclaration::Function(function)
                    if *function.ident.name() == hook)
            });
            if declarations.len() + 1 != count {
                return Err(format!("{name}: expected one stock hook named {hook}").into());
            }
            lowering::emit(&compiled.syntax, |_, _, _| {})
        } else {
            wgsl
        };
        fs::write(out.join(format!("{name}.wgsl")), wgsl)?;
        writeln!(
            builtins,
            "pub const {name}: &str = include_str!(\"{name}.wgsl\");"
        )?;
    }
    fs::write(out.join("builtins.rs"), builtins)?;

    write_public_helpers(shaders, out)
}

fn validate_wgsl(
    name: &str,
    wgsl: &str,
    capabilities: Capabilities,
) -> Result<naga::Module, Box<dyn Error>> {
    let module = naga::front::wgsl::parse_str(wgsl)
        .map_err(|error| format!("{name}: {}", error.emit_to_string(wgsl)))?;
    Validator::new(ValidationFlags::all(), capabilities)
        .validate(&module)
        .map_err(|error| format!("{name}: {}", error.emit_to_string(wgsl)))?;
    Ok(module)
}

fn write_public_helpers(shaders: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    // Resolve the public catalog in isolation to catch dependencies on internal stock modules.
    let mut resolver = VirtualResolver::new();
    let mut roots = Vec::with_capacity(PUBLIC_HELPERS.len());
    let mut catalog = String::from("const NARA_MODULES: &[(&str, &str)] = &[\n");
    for helper in PUBLIC_HELPERS {
        let name = format!("nara::{helper}");
        let file = format!("{}.wesl", helper.replace("::", "/"));
        let path: ModulePath = name.parse()?;
        resolver.add_module(
            path.clone(),
            fs::read_to_string(shaders.join(&file))?.into(),
        );
        writeln!(
            catalog,
            "    ({name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/shaders/{file}\"))),"
        )?;
        roots.push((name, path));
    }

    let mut compiler = Wesl::new_barebones().set_custom_resolver(resolver);
    compiler
        .set_options(lowering::options())
        .set_missing_feature_behavior(Feature::Error)
        .set_mangler(ManglerKind::Escape);
    for (name, root) in roots {
        let compiled = compiler
            .compile(&root)
            .map_err(|error| format!("{name}: {error}"))?;
        let wgsl = lowering::emit(&compiled.syntax, |_, _, _| {});
        let module = validate_wgsl(&name, &wgsl, Capabilities::empty())?;
        if !module.entry_points.is_empty() {
            return Err(
                format!("{name} is a public shader helper and must have no entry points").into(),
            );
        }
        if !module.global_variables.is_empty()
            || !module.overrides.is_empty()
            || !compiled.syntax.global_directives.is_empty()
        {
            return Err(format!(
                "{name} is a public shader helper and must have no variables, overrides, or directives"
            )
            .into());
        }
    }

    if env::var_os("CARGO_FEATURE_SHADER_WESL").is_some() {
        catalog.push_str("];\n");
        fs::write(out.join("nara_modules.rs"), catalog)?;
    }
    Ok(())
}
