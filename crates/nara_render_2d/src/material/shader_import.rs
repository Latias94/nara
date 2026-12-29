use std::sync::LazyLock;

use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    SHADER_2D_EXTENSIONS, SHADER_2D_IMPORTER,
};
use nara_render_core::shader::{
    lower_project_wesl, register_compute_wesl_importer, register_post_process_wesl_importer,
    wesl_library_fingerprint,
};

use super::Shader2dAsset;

/// Registers the sprite hook, post-process and compute shader importers atomically.
/// Sidecar settings may be `()` or a record such as `(features: {"FLAG": true})`.
pub fn register_wesl_importers(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    let mut staged = importers.clone();
    staged.register(Shader2dImporter)?;
    register_post_process_wesl_importer(&mut staged)?;
    register_compute_wesl_importer(&mut staged)?;
    *importers = staged;
    Ok(())
}

struct Shader2dImporter;

impl AssetImporter for Shader2dImporter {
    fn id(&self) -> &str {
        SHADER_2D_IMPORTER
    }

    fn version(&self) -> &str {
        static SPRITE: LazyLock<String> =
            LazyLock::new(|| format!("nara.shader-2d.wgsl.v1.{}", wesl_library_fingerprint()));
        &SPRITE
    }

    fn extensions(&self) -> &[&str] {
        SHADER_2D_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        1024 * 1024
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let wgsl = if ctx
            .source_path()
            .and_then(nara_asset::classify_authoring_suffix)
            .is_some_and(|s| s.suffix().ends_with("wgsl"))
        {
            ctx.meta().settings::<()>().map_err(ImportError::adapter)?;
            bytes.to_vec()
        } else {
            let shader = lower_project_wesl(bytes, ctx)?;
            if shader.has_module_directives() {
                return Err(ImportError::adapter(super::ShaderCompileError::Interface(
                    "material hooks cannot add module-wide shader directives".into(),
                )));
            }
            shader.into_wgsl().into_bytes()
        };
        Shader2dAsset::from_cooked(&wgsl).map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            NpakEntryKind::Shader2d,
            wgsl,
            Vec::new(),
        ))
    }
}

#[cfg(all(
    test,
    feature = "wgpu",
    feature = "sprite-render",
    not(target_family = "wasm")
))]
mod tests;
