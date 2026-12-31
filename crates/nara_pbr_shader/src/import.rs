use std::{collections::BTreeMap, str, sync::LazyLock};

use nara_asset_core::{NpakEntryKind, SHADER_3D_EXTENSIONS, SHADER_3D_IMPORTER};
use nara_asset_formats::authoring::{
    AssetImporter, ImportContext, ImportError, ImportedBundle, ImporterRegistry,
};
use nara_render_frame::shader::{lower_project_wesl_with, wesl_library_fingerprint_with};

use crate::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dOptions, MaterialLayoutTier, NARA_MODULES,
    Shader3dAsset, compile_material_3d, compile_material_3d_lowered,
    material3d::{MAX_MATERIAL_3D_SOURCE_BYTES, material_3d_bases_fingerprint},
};

const UNIFORMITY_RULES_VERSION: u32 = 1;

#[cfg(test)]
#[path = "../tests/unit/import.rs"]
mod tests;

/// Registers the `.3d.wesl` and `.3d.wgsl` importer for NM3S v1 products using hook ABI v1.
pub fn register_material_3d_wesl_importer(
    importers: &mut ImporterRegistry,
) -> Result<(), ImportError> {
    importers.register(Shader3dImporter)
}

struct Shader3dImporter;

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Material3dSettings {
    features: BTreeMap<String, bool>,
    tier: MaterialLayoutTier,
    vertex_bounds_padding: f32,
    uses_scene_color: bool,
}

impl AssetImporter for Shader3dImporter {
    fn id(&self) -> &str {
        SHADER_3D_IMPORTER
    }

    fn version(&self) -> &str {
        static VERSION: LazyLock<String> = LazyLock::new(|| {
            format!(
                "nara.material3d.nm3s.v1.abi{MATERIAL_3D_HOOK_ABI_VERSION}.uniformity{UNIFORMITY_RULES_VERSION}.{}.{}",
                wesl_library_fingerprint_with(NARA_MODULES),
                material_3d_bases_fingerprint(),
            )
        });
        &VERSION
    }

    fn extensions(&self) -> &[&str] {
        SHADER_3D_EXTENSIONS
    }

    fn source_limit(&self) -> usize {
        MAX_MATERIAL_3D_SOURCE_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let settings: Material3dSettings = settings_or_default(context)?;
        let options = Material3dOptions {
            tier: settings.tier,
            vertex_bounds_padding: settings.vertex_bounds_padding,
            uses_scene_color: settings.uses_scene_color,
        };
        let compiled = if is_wgsl(context) {
            if !settings.features.is_empty() {
                return Err(ImportError::adapter(
                    crate::ShaderCompileError::WgslFeatures,
                ));
            }
            let text = str::from_utf8(bytes).map_err(ImportError::adapter)?;
            compile_material_3d(text, None, options)
        } else {
            let lowered =
                lower_project_wesl_with(bytes, context, &settings.features, NARA_MODULES)?;
            compile_material_3d_lowered(&lowered, None, options)
        }
        .map_err(ImportError::adapter)?;
        let cooked = Shader3dAsset::from_compiled(compiled)
            .encode_cooked()
            .map_err(ImportError::adapter)?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            NpakEntryKind::Shader3d,
            cooked,
            Vec::new(),
        ))
    }
}

fn is_wgsl(context: &ImportContext<'_>) -> bool {
    context
        .source_path()
        .and_then(|path| path.as_str().rsplit_once('.'))
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("wgsl"))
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
