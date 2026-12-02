use std::{collections::BTreeMap, io, str, sync::LazyLock};

use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};

use super::{
    LoweredWesl, MAX_SHADER_SOURCE_BYTES, WeslError, WeslSource, compile_post_process_wesl,
    lower_wesl, wesl_library_fingerprint,
};

/// Registers a `.post.wesl` importer for Cook and development project mounts.
/// The product contains a complete WGSL post-process module with a validated binding layout.
pub fn register_post_process_wesl_importer(
    importers: &mut ImporterRegistry,
) -> Result<(), ImportError> {
    importers.register(PostProcessWeslImporter)
}

struct PostProcessWeslImporter;

impl AssetImporter for PostProcessWeslImporter {
    fn id(&self) -> &str {
        "nara.post-process-shader"
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> =
            LazyLock::new(|| format!("nara.wesl.wgsl.v3.{}", wesl_library_fingerprint()));
        &VERSION
    }

    fn extensions(&self) -> &[&str] {
        &["post.wesl"]
    }

    fn source_limit(&self) -> usize {
        MAX_SHADER_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let wgsl = compile_project_wesl(bytes, context, |source, reader| {
            compile_post_process_wesl(source, reader)
        })?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::PostProcessShader,
            wgsl.into_bytes(),
            Vec::new(),
        ))
    }
}

/// Lowers a project shader hook using its registered companion files and sidecar features.
/// The material importer validates the returned hook against its own renderer's ABI.
pub fn lower_project_wesl(
    bytes: &[u8],
    context: &ImportContext<'_>,
) -> Result<LoweredWesl, ImportError> {
    compile_project_wesl(bytes, context, |source, reader| lower_wesl(source, reader))
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WeslSettings {
    features: BTreeMap<String, bool>,
}

type ReadModule<'a> = dyn FnMut(&str, usize) -> Result<String, String> + 'a;

fn compile_project_wesl<T>(
    bytes: &[u8],
    context: &ImportContext<'_>,
    compile: impl FnOnce(WeslSource<'_>, &mut ReadModule<'_>) -> Result<T, WeslError>,
) -> Result<T, ImportError> {
    let project = context
        .dependency_io()
        .ok_or(ImportError::NoProjectSource)?;
    let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
    let settings = if context.meta().settings::<()>().is_ok() {
        WeslSettings::default()
    } else {
        context
            .meta()
            .settings::<WeslSettings>()
            .map_err(ImportError::adapter)?
    };
    let features: Vec<_> = settings
        .features
        .iter()
        .map(|(name, &enabled)| (name.as_str(), enabled))
        .collect();
    let source = WeslSource::new(project.entry_path(), text).with_features(&features);
    let mut read_error = None;
    let mut read_module = |path: &str, limit: usize| {
        let bytes = project.read_path(path, limit).map_err(|error| {
            let diagnostic = error.to_string();
            read_error = Some(error);
            diagnostic
        })?;
        String::from_utf8(bytes).map_err(|error| error.to_string())
    };
    compile(source, &mut read_module).map_err(|diagnostic| match read_error {
        Some(source) => ImportError::adapter(ModuleReadError { diagnostic, source }),
        None => ImportError::adapter(diagnostic),
    })
}

// Keep the filesystem cause available to development reload's transient error classifier.
#[derive(Debug, thiserror::Error)]
#[error("{diagnostic}")]
struct ModuleReadError {
    diagnostic: WeslError,
    #[source]
    source: io::Error,
}
