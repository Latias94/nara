use std::{collections::BTreeMap, sync::LazyLock};

use fret_render::{MaterialAdmissionPolicy, QUAD_SHADER_PRELUDE, admit_material_wgsl};
use nara_asset::{
    AssetImporter, FRET_SHADER_EXTENSIONS, FRET_SHADER_IMPORTER, ImportContext, ImportError,
    ImportedBundle, NpakEntryKind, SHADER_LIB_EXTENSIONS, SuffixClassification,
    classify_authoring_filename, fret::MAX_FRET_SHADER_BYTES,
};
use nara_render_frame::shader::{
    WeslSource, lower_wesl_modules, parse_wgsl, validate_wgsl, wesl_library_fingerprint,
};

pub(super) struct ShaderImporter;

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ShaderSettings {
    features: BTreeMap<String, bool>,
}

impl AssetImporter for ShaderImporter {
    fn id(&self) -> &str {
        FRET_SHADER_IMPORTER
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "nara.fret-shader.v2.{}.{}",
                wesl_library_fingerprint(),
                blake3::hash(QUAD_SHADER_PRELUDE.as_bytes()),
            )
        });
        VERSION.as_str()
    }

    fn extensions(&self) -> &[&str] {
        FRET_SHADER_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_FRET_SHADER_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let text = std::str::from_utf8(bytes).map_err(ImportError::adapter)?;
        let project = context
            .dependency_io()
            .ok_or(ImportError::NoProjectSource)?;
        let path = project.entry_path();
        let Some(SuffixClassification::Importer {
            suffix,
            importer: FRET_SHADER_IMPORTER,
            ..
        }) = classify_authoring_filename(path)
        else {
            return Err(ImportError::adapter(format!(
                "'{path}' must name a .ui.wgsl or .ui.wesl shader"
            )));
        };
        let source = if suffix == "ui.wesl" {
            let settings = if context.meta().settings::<()>().is_ok() {
                ShaderSettings::default()
            } else {
                context
                    .meta()
                    .settings::<ShaderSettings>()
                    .map_err(ImportError::adapter)?
            };
            let features: Vec<_> = settings
                .features
                .iter()
                .map(|(key, &value)| (key.as_str(), value))
                .collect();
            let wesl = lower_wesl_modules(
                WeslSource::new(path, text).with_features(&features),
                |stem, limit| {
                    let (display_path, data) = project
                        .read_path_with_extensions(stem, SHADER_LIB_EXTENSIONS, limit)
                        .map_err(|error| error.to_string())?;
                    let text = String::from_utf8(data).map_err(|error| error.to_string())?;
                    Ok((display_path, text))
                },
            )
            .map_err(ImportError::adapter)?;
            let assembled = assemble(wesl.wgsl());
            let offset = QUAD_SHADER_PRELUDE.len() + 1;
            check_size(&assembled).map_err(ImportError::adapter)?;
            let module = wesl
                .parse_assembled(&assembled, offset)
                .map_err(ImportError::adapter)?;
            wesl.validate_assembled(&module, &assembled, offset)
                .map_err(ImportError::adapter)?;
            validate_material_interface(&module, wesl.wgsl()).map_err(ImportError::adapter)?;
            assembled
        } else {
            let assembled = assemble(text);
            validate_fret_shader(&assembled).map_err(ImportError::adapter)?;
            assembled
        };
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::FretShader,
            source.into_bytes(),
            Vec::new(),
        ))
    }
}

fn assemble(body: &str) -> String {
    format!("{QUAD_SHADER_PRELUDE}\n{body}")
}

fn check_size(wgsl: &str) -> Result<(), String> {
    if wgsl.len() > MAX_FRET_SHADER_BYTES {
        return Err("Fret shader exceeds the 1 MiB limit".into());
    }
    Ok(())
}

/// Validates a complete Fret custom quad WGSL module for the cooked runtime path.
pub fn validate_fret_shader(wgsl: &str) -> Result<(), String> {
    check_size(wgsl)?;
    let module = parse_wgsl(wgsl)?;
    validate_wgsl(&module, wgsl)?;
    let body = wgsl
        .strip_prefix(QUAD_SHADER_PRELUDE)
        .ok_or("Fret material requires the current quad shader prelude")?;
    validate_material_interface(&module, body.trim_start_matches('\n'))
}

fn validate_material_interface(module: &naga::Module, body: &str) -> Result<(), String> {
    for (name, stage) in [
        ("vs_main", naga::ShaderStage::Vertex),
        ("fs_main", naga::ShaderStage::Fragment),
    ] {
        if !module
            .entry_points
            .iter()
            .any(|entry| entry.name == name && entry.stage == stage)
        {
            return Err(format!(
                "Fret material requires {stage:?} entry point '{name}'"
            ));
        }
    }
    if module.global_variables.iter().any(|(_, variable)| {
        variable.binding.is_some_and(|binding| {
            let name = variable.name.as_deref();
            !matches!(
                (binding.group, binding.binding, name),
                (0, 0, Some("fret_globals"))
                    | (0, 1, Some("fret_instances"))
                    | (0, 2, Some("fret_clips"))
            )
        })
    }) {
        return Err("Fret materials use the standard frame bindings in group 0".into());
    }
    admit_material_wgsl(
        body,
        "vs_main",
        "fs_main",
        &MaterialAdmissionPolicy::portable().with_max_extra_bind_groups(0),
    )
    .map(|_| ())
    .map_err(|error| error.to_string())
}
