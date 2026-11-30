use std::{env, error::Error, fmt::Write as _, fs, path::Path, process::ExitCode};

use naga::valid::{Capabilities, ValidationFlags, Validator};
use wesl::{Feature, ManglerKind, Wesl};

#[path = "src/shader/lowering.rs"]
mod lowering;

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
            }
            Capabilities::empty()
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
        let module = naga::front::wgsl::parse_str(&wgsl)
            .map_err(|error| format!("{name}: {}", error.emit_to_string(&wgsl)))?;
        Validator::new(ValidationFlags::all(), capabilities)
            .validate(&module)
            .map_err(|error| format!("{name}: {}", error.emit_to_string(&wgsl)))?;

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

    if env::var_os("CARGO_FEATURE_SHADER_WESL").is_some() {
        let mut modules = Vec::new();
        collect_modules(shaders, shaders, &mut modules)?;
        modules.sort_unstable();
        let mut catalog = String::from("const NARA_MODULES: &[(&str, &str)] = &[\n");
        for path in modules {
            let module = path.strip_suffix(".wesl").ok_or("expected a WESL module")?;
            let name = format!("nara::{}", module.replace('/', "::"));
            writeln!(
                catalog,
                "    ({name:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/shaders/{path}\"))),"
            )?;
        }
        catalog.push_str("];\n");
        fs::write(out.join("nara_modules.rs"), catalog)?;
    }
    Ok(())
}

fn collect_modules(root: &Path, directory: &Path, paths: &mut Vec<String>) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        if ty.is_dir() {
            collect_modules(root, &path, paths)?;
        } else if ty.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "wesl")
        {
            let relative = path.strip_prefix(root).map_err(std::io::Error::other)?;
            let relative = relative.to_str().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "shader path must be UTF-8")
            })?;
            paths.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
        }
    }
    Ok(())
}
