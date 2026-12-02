use std::sync::LazyLock;

use nara_asset::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
};
use nara_render_core::shader::{
    lower_project_wesl, register_post_process_wesl_importer, wesl_library_fingerprint,
};

use super::SpriteMaterialAsset;

/// Registers the WESL sprite hook and full post-process shader importers.
/// Imported modules are scoped to the asset root and the products contain plain WGSL.
/// Sidecar settings may be `()` or a record such as `(features: {"FLAG": true})`.
pub fn register_wesl_importers(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    let mut staged = importers.clone();
    staged.register(SpriteWeslImporter)?;
    register_post_process_wesl_importer(&mut staged)?;
    *importers = staged;
    Ok(())
}

struct SpriteWeslImporter;

impl AssetImporter for SpriteWeslImporter {
    fn id(&self) -> &str {
        "nara.shader-wesl"
    }

    fn version(&self) -> &str {
        static SPRITE: LazyLock<String> =
            LazyLock::new(|| format!("nara.wesl.wgsl.v2.{}", wesl_library_fingerprint()));
        &SPRITE
    }

    fn extensions(&self) -> &[&str] {
        &["wesl"]
    }

    fn source_limit(&self) -> usize {
        1024 * 1024
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let shader = lower_project_wesl(bytes, ctx)?;
        SpriteMaterialAsset::validate_lowered_shader(&shader).map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            ctx.source_id(),
            NpakEntryKind::Shader,
            shader.into_wgsl().into_bytes(),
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
