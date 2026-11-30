use std::{collections::BTreeMap, io, str, sync::LazyLock};

use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};
use nara_render_core::shader::{
    WeslError, WeslSource, compile_post_process_wesl, lower_wesl, wesl_library_fingerprint,
};

use super::SpriteMaterialAsset;

/// Registers the WESL sprite hook and full post-process shader importers.
/// Imported modules are scoped to the asset root and the products contain plain WGSL.
/// Sidecar settings may be `()` or a record such as `(features: {"FLAG": true})`.
pub fn register_wesl_importers(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    let mut staged = importers.clone();
    staged.register(WeslImporter::Sprite)?;
    staged.register(WeslImporter::PostProcess)?;
    *importers = staged;
    Ok(())
}

enum WeslImporter {
    Sprite,
    PostProcess,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WeslSettings {
    features: BTreeMap<String, bool>,
}

impl AssetImporter for WeslImporter {
    fn id(&self) -> &str {
        match self {
            Self::Sprite => "nara.shader-wesl",
            Self::PostProcess => "nara.post-process-shader",
        }
    }

    fn version(&self) -> &str {
        static SPRITE: LazyLock<String> =
            LazyLock::new(|| format!("nara.wesl.wgsl.v1.{}", wesl_library_fingerprint()));
        static POST_PROCESS: LazyLock<String> =
            LazyLock::new(|| format!("nara.wesl.wgsl.v2.{}", wesl_library_fingerprint()));
        match self {
            Self::Sprite => SPRITE.as_str(),
            Self::PostProcess => POST_PROCESS.as_str(),
        }
    }

    fn extensions(&self) -> &[&str] {
        match self {
            Self::Sprite => &["wesl"],
            Self::PostProcess => &["post.wesl"],
        }
    }

    fn source_limit(&self) -> usize {
        1024 * 1024
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let project = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
        let settings = if ctx.meta().settings::<()>().is_ok() {
            WeslSettings::default()
        } else {
            ctx.meta()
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
        let read_module = |path: &str, limit: usize| {
            let bytes = project.read_path(path, limit).map_err(|error| {
                let diagnostic = error.to_string();
                read_error = Some(error);
                diagnostic
            })?;
            String::from_utf8(bytes).map_err(|error| error.to_string())
        };
        let (kind, wgsl) = match self {
            Self::Sprite => {
                let shader = lower_wesl(source, read_module)
                    .map_err(|diagnostic| shader_import_error(diagnostic, read_error))?;
                SpriteMaterialAsset::validate_lowered_shader(&shader)
                    .map_err(ImportError::adapter)?;
                (NpakEntryKind::Shader, shader.into_wgsl())
            }
            Self::PostProcess => (
                NpakEntryKind::PostProcessShader,
                compile_post_process_wesl(source, read_module)
                    .map_err(|diagnostic| shader_import_error(diagnostic, read_error))?,
            ),
        };
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            kind,
            wgsl.into_bytes(),
            Vec::new(),
        ))
    }
}

// Keep the filesystem cause available to development reload's transient error classifier.
fn shader_import_error(diagnostic: WeslError, read_error: Option<io::Error>) -> ImportError {
    match read_error {
        Some(source) => ImportError::adapter(ModuleReadError { diagnostic, source }),
        None => ImportError::adapter(diagnostic),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{diagnostic}")]
struct ModuleReadError {
    diagnostic: WeslError,
    #[source]
    source: io::Error,
}

#[cfg(all(
    test,
    feature = "wgpu",
    feature = "sprite-render",
    not(target_family = "wasm")
))]
mod tests;
