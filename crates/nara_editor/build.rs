use std::{env, fs, path::PathBuf};

use anyhow::Context;
use fret_base::CONTROL_TAGS;

#[path = "src/package.rs"]
#[allow(dead_code)] // Menu presentation and dispatch are only used by the editor.
mod package;

fn main() -> anyhow::Result<()> {
    configure_stack();
    for path in package::FILES {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-changed=src/app/actions.rs");
    println!("cargo:rerun-if-changed=src/package.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").context("missing Cargo output directory")?);
    let original = package::compile_editor_blueprint()?.compile(CONTROL_TAGS)?;
    let source = package::compile_package(|files| bind_icons(files, &out))?;
    // The ROM stores hashed host keys and positional records. Retain their authored
    // spellings, and distinguish Studio's internal row pools from public entries.
    let names = |tag| {
        source
            .declarations(tag)
            .filter_map(|node| node.arg(0)?.as_str())
            .collect::<Vec<_>>()
    };
    let externs = names("extern");
    let actions = names("action");
    let schemas = names("tokens");
    let module = source.clone().compile(CONTROL_TAGS)?;
    let bytes = module.fretb_bytes().context("missing editor bundle")?;
    fs::write(out.join("editor.fretb"), bytes)?;
    let bundle = fret_data::runtime::FretBundle::from_fretb(bytes, &Default::default())?;
    let raw = fret_data::patch::CompiledModule::from_verified_bundle(bundle, CONTROL_TAGS)?;
    let entries = original.entry_template_names();
    anyhow::ensure!(
        module.entry_template_names() == entries,
        "editor entry list changed"
    );
    let internal: Vec<_> = raw
        .entry_template_names()
        .into_iter()
        .filter(|name| !entries.contains(name))
        .collect();
    let mut records = Vec::new();
    for ty in 0..=u16::MAX {
        let Some(shape) = module.bundle_host_type(ty) else {
            continue;
        };
        if shape.nonnull.is_none()
            && let Some((fields, _)) = shape.fields()
        {
            let fields: Vec<_> = fields.iter().map(|(key, _)| key.as_str()).collect();
            records.push(format!("({ty}, &{fields:?})"));
        }
    }
    let records = records.join(",");
    fs::write(
        out.join("editor_bindings.rs"),
        format!(
            r#"
        pub const EXTERNS: &[&str] = &{externs:?};
        pub const ACTIONS: &[&str] = &{actions:?};
        pub const SCHEMAS: &[&str] = &{schemas:?};
        pub const RECORDS: &[(u16, &[&str])] = &[{records}];
        pub const INTERNAL: &[&str] = &{internal:?};
        #[cfg(test)] pub const ENTRIES: &[&str] = &{entries:?};
    "#
        ),
    )?;
    Ok(())
}

fn configure_stack() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // The unoptimized dockspace reducer exceeds the default Windows main thread stack.
    // Reserve virtual address space without changing the initial committed stack size.
    match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => println!("cargo::rustc-link-arg=/STACK:8388608"),
        Ok("gnu") => println!("cargo::rustc-link-arg=-Wl,--stack,8388608"),
        _ => {}
    }
}

// The retained .fretb adapter in the pinned Fret release accepts named icons via
// DataStore, but only source mounts receive its digest-indexed SVG side table.
// Preserve the kit's layout, color and stroke rules and supply the same vectors
// through its icon:// path binding. Leave literal path icons alone.
fn bind_icons(files: &mut [(String, Vec<u8>)], out: &std::path::Path) -> anyhow::Result<()> {
    let mut icons = Vec::new();
    for (path, bytes) in files {
        if let Some(name) = path.strip_prefix("registries/fret-ui-icons/assets/icons/")
            && name.ends_with(".svg")
        {
            let file = format!("icon-{}", icons.len());
            fs::write(out.join(&file), bytes)?;
            icons.push(format!(
                r#"("fret.{name}", include_bytes!("{file}") as &[u8])"#
            ));
        } else if path.starts_with("registries/") && path.ends_with(".fret") {
            let text = std::str::from_utf8(bytes)?;
            let mut converted = String::with_capacity(text.len());
            let mut start = 0;
            for (index, token) in text.match_indices("icon(") {
                let end = index + token.len();
                let rest = text[end..].trim_start();
                let starts_named = rest.split_once(':').is_some_and(|(lhs, rhs)| {
                    !rhs.starts_with(':')
                        && !lhs.is_empty()
                        && lhs
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                });
                if !text[..index]
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .is_empty()
                    || starts_named
                {
                    continue;
                }
                converted.push_str(&text[start..end]);
                converted.push_str("path: ");
                start = end;
            }
            converted.push_str(&text[start..]);
            *bytes = converted
                .replace("{ icon: ", "{ path: ")
                .replace("AssetRef<Icon>", "String")
                .replace("\"assets/icons/", "\"icon://fret.")
                .into_bytes();
        }
    }
    anyhow::ensure!(!icons.is_empty(), "Fret kit icons missing");
    fs::write(
        out.join("editor_icons.rs"),
        format!("&[{}]", icons.join(",")),
    )?;
    Ok(())
}
