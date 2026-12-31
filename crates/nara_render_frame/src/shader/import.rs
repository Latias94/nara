use std::{collections::BTreeMap, io, str, sync::LazyLock};

use nara_asset_core::{
    COMPUTE_SHADER_EXTENSIONS, COMPUTE_SHADER_IMPORTER, NpakEntryKind, SHADER_LIB_EXTENSIONS,
};
use nara_asset_formats::authoring::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
};

use super::{
    ComputeShaderAsset, LoweredWesl, MAX_SHADER_SOURCE_BYTES, WeslSource,
    compile_compute_wesl_modules, lower_wesl_modules, wesl_library_fingerprint,
};

#[cfg(feature = "material")]
use super::{compile_post_process_wesl_modules, validate_post_process_wgsl};
#[cfg(feature = "material")]
use nara_asset_core::{POST_PROCESS_SHADER_EXTENSIONS, POST_PROCESS_SHADER_IMPORTER};

const UNIFORMITY_RULES_VERSION: u32 = 1;

/// Registers the `.post.wesl` and `.post.wgsl` importer for Cook and development project mounts.
/// The product contains a complete WGSL post-process module with a validated binding layout.
#[cfg(feature = "material")]
pub fn register_post_process_wesl_importer(
    importers: &mut ImporterRegistry,
) -> Result<(), ImportError> {
    importers.register(PostProcessWeslImporter)
}

#[cfg(feature = "material")]
struct PostProcessWeslImporter;

#[cfg(feature = "material")]
impl AssetImporter for PostProcessWeslImporter {
    fn id(&self) -> &str {
        POST_PROCESS_SHADER_IMPORTER
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "nara.post-process.wgsl.v1.uniformity{UNIFORMITY_RULES_VERSION}.{}",
                wesl_library_fingerprint()
            )
        });
        &VERSION
    }

    fn extensions(&self) -> &[&str] {
        POST_PROCESS_SHADER_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_SHADER_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let wgsl = if is_wgsl(context) {
            let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
            context
                .meta()
                .settings::<()>()
                .map_err(ImportError::adapter)?;
            validate_post_process_wgsl(text).map_err(ImportError::adapter)?;
            bytes.to_vec()
        } else {
            compile_project_wesl(bytes, context, |source, reader| {
                compile_post_process_wesl_modules(source, reader)
            })?
            .into_bytes()
        };
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::PostProcessShader,
            wgsl,
            Vec::new(),
        ))
    }
}

/// Registers the compute entry importer for Cook and development mounts.
pub fn register_compute_wesl_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register(ComputeWeslImporter)
}

struct ComputeWeslImporter;

impl AssetImporter for ComputeWeslImporter {
    fn id(&self) -> &str {
        COMPUTE_SHADER_IMPORTER
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "nara.compute.ncsp.v1.cook2.uniformity{UNIFORMITY_RULES_VERSION}.{}",
                wesl_library_fingerprint()
            )
        });
        &VERSION
    }

    fn extensions(&self) -> &[&str] {
        COMPUTE_SHADER_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_SHADER_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let product = if is_wgsl(context) {
            let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
            context
                .meta()
                .settings::<()>()
                .map_err(ImportError::adapter)?;
            ComputeShaderAsset::cook_wgsl(text).map_err(ImportError::adapter)?
        } else {
            compile_project_wesl(bytes, context, |source, reader| {
                compile_compute_wesl_modules(source, reader)
            })?
        };
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::ComputeShader,
            product,
            Vec::new(),
        ))
    }
}

fn is_wgsl(context: &ImportContext<'_>) -> bool {
    context
        .source_path()
        .and_then(nara_asset_core::classify_authoring_suffix)
        .is_some_and(|rule| rule.suffix().ends_with("wgsl"))
}

/// Lowers a project shader hook using its registered companion files and sidecar features.
/// The material importer validates the returned hook against its own renderer's ABI.
pub fn lower_project_wesl(
    bytes: &[u8],
    context: &ImportContext<'_>,
) -> Result<LoweredWesl, ImportError> {
    let settings: WeslSettings = settings_or_default(context)?;
    lower_project_wesl_with(bytes, context, &settings.features, &[])
}

/// Lowers a project shader with features and the public modules supplied by its renderer.
pub fn lower_project_wesl_with(
    bytes: &[u8],
    context: &ImportContext<'_>,
    features: &BTreeMap<String, bool>,
    modules: &[(&str, &str)],
) -> Result<LoweredWesl, ImportError> {
    compile_with_features(bytes, context, features, |source, read| {
        lower_wesl_modules(source.with_modules(modules), read)
    })
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WeslSettings {
    features: BTreeMap<String, bool>,
}

type ReadModule<'a> = dyn FnMut(&str, usize) -> Result<(String, String), String> + 'a;

fn compile_project_wesl<T, E: std::error::Error + Send + Sync + 'static>(
    bytes: &[u8],
    context: &ImportContext<'_>,
    compile: impl FnOnce(WeslSource<'_>, &mut ReadModule<'_>) -> Result<T, E>,
) -> Result<T, ImportError> {
    let settings: WeslSettings = settings_or_default(context)?;
    compile_with_features(bytes, context, &settings.features, compile)
}

fn settings_or_default<'a, T: Default + serde::Deserialize<'a>>(
    context: &ImportContext<'a>,
) -> Result<T, ImportError> {
    if context.meta().settings::<()>().is_ok() {
        Ok(T::default())
    } else {
        context.settings()
    }
}

fn compile_with_features<T, E: std::error::Error + Send + Sync + 'static>(
    bytes: &[u8],
    context: &ImportContext<'_>,
    features: &BTreeMap<String, bool>,
    compile: impl FnOnce(WeslSource<'_>, &mut ReadModule<'_>) -> Result<T, E>,
) -> Result<T, ImportError> {
    let project = context
        .dependency_io()
        .ok_or(ImportError::NoProjectSource)?;
    let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
    let features: Vec<_> = features
        .iter()
        .map(|(name, &enabled)| (name.as_str(), enabled))
        .collect();
    let source = WeslSource::new(project.entry_path(), text).with_features(&features);
    let mut read_error = None;
    let mut read_module = |stem: &str, limit: usize| {
        let (display_path, bytes) = project
            .read_path_with_extensions(stem, SHADER_LIB_EXTENSIONS, limit)
            .map_err(|error| {
                let diagnostic = error.to_string();
                read_error = Some(error);
                diagnostic
            })?;
        let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
        Ok((display_path, text))
    };
    compile(source, &mut read_module).map_err(|diagnostic| match read_error {
        Some(source) => ImportError::adapter(ModuleReadError {
            diagnostic: diagnostic.to_string(),
            source,
        }),
        None => ImportError::adapter(diagnostic),
    })
}

// Keep the filesystem cause available to development reload's transient error classifier.
#[derive(Debug, thiserror::Error)]
#[error("{diagnostic}")]
struct ModuleReadError {
    diagnostic: String,
    #[source]
    source: io::Error,
}
