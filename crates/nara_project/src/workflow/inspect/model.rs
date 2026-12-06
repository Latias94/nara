use std::path::Path;

use nara_asset::{
    AssetPathScope, AssetScanError, AssetSourcePath, ImportContext, ImportDependencyIo,
    MODEL_IMPORTER, ProjectAssetDatabase, model::ModelAsset, source::ProjectAssetSource,
};
use nara_core::vfs::DirAssetSource;
use nara_import_baozi::{BaoziImportSettings, ModelImportReport, ModelImportWarning};

use super::{
    AssetInspection, Diagnostic, IndexedAsset, InspectError, Inspection, ModelAnimationInspection,
    ModelInspection, ModelNodeInspection, ModelPrimitiveInspection, ModelSkinInspection,
    ProductInspection,
};
use crate::workflow::delivery::ExportTarget;

pub(super) fn inspect(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    report: &mut AssetInspection,
) -> Result<(), InspectError> {
    let source = index.source();
    let imported = import(&source, &index.asset_root, asset, |_| {})?;
    let model = ModelAsset::from_cooked(&imported.bundle.primary().bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.import.decode_model",
            "import",
            error.to_string(),
        ))
    })?;

    report.products = imported
        .bundle
        .products()
        .map(|product| {
            let mut dependencies = product.dependencies.clone();
            dependencies.sort_unstable();
            dependencies.dedup();
            ProductInspection {
                reference: product.reference,
                kind: product.kind,
                byte_size: product.bytes.len(),
                dependencies,
            }
        })
        .collect();
    let nodes = model.nodes();
    report.model = Some(ModelInspection {
        nodes: nodes
            .iter()
            .map(|node| ModelNodeInspection {
                id: node.id,
                name: node.name.clone(),
                parent: node.parent.map(|parent| nodes[parent as usize].id),
                primitives: node
                    .primitives
                    .iter()
                    .map(|primitive| ModelPrimitiveInspection {
                        mesh: primitive.mesh,
                        material: primitive.material,
                    })
                    .collect(),
                skin: node.skin.as_ref().map(|skin| ModelSkinInspection {
                    skeleton: skin.skeleton,
                    joints: skin
                        .joints
                        .iter()
                        .map(|&joint| nodes[joint as usize].id)
                        .collect(),
                }),
                has_camera: node.camera.is_some(),
                has_light: node.light.is_some(),
            })
            .collect(),
        animations: imported
            .animations
            .into_iter()
            .map(|animation| ModelAnimationInspection {
                name: animation.name,
                clip: animation.clip,
            })
            .collect(),
        material_slots: imported.material_slots,
        texture_slots: imported.texture_slots,
    });
    report.diagnostics.extend(
        imported
            .warnings
            .iter()
            .map(|warning| locate_warning(warning, &index.asset_root, asset)),
    );
    Ok(())
}

pub(in crate::workflow) fn check_settings(
    project: &Path,
    asset_root: &AssetSourcePath,
    database: &ProjectAssetDatabase,
) -> Result<Vec<Diagnostic>, AssetScanError> {
    let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
        operation: "open project directory",
        path: project.to_owned(),
        source,
    })?;
    let source = ProjectAssetSource::new(&directory, database);
    let platform = ExportTarget::Host.platform();
    let mut diagnostics = Vec::new();
    for asset in database
        .records()
        .filter_map(IndexedAsset::new)
        .filter(|asset| asset.meta.importer() == MODEL_IMPORTER)
    {
        let context = ImportContext::new(asset.meta, &platform);
        match BaoziImportSettings::read(&context) {
            Ok(settings)
                if settings.material_overrides.is_empty()
                    && settings.texture_overrides.is_empty() =>
            {
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                diagnostics.push(asset.locate(Diagnostic::from(&error)));
                continue;
            }
        }
        match import(&source, asset_root, asset, |_| {}) {
            Ok(report) => diagnostics.extend(
                report
                    .warnings
                    .iter()
                    .map(|warning| locate_warning(warning, asset_root, asset)),
            ),
            Err(error) => diagnostics.extend(error.diagnostics),
        }
    }
    diagnostics.sort_unstable();
    Ok(diagnostics)
}

pub(super) fn import(
    source: &ProjectAssetSource<'_>,
    asset_root: &AssetSourcePath,
    asset: IndexedAsset<'_>,
    observe_source: impl FnOnce(&[u8]),
) -> Result<ModelImportReport, InspectError> {
    let bytes = asset
        .read(source, ImportDependencyIo::MAX_FILE_BYTES as u64)
        .map_err(|error| {
            asset.locate(Diagnostic::error(
                "nara.import.read_source",
                "import",
                error.to_string(),
            ))
        })?;
    observe_source(&bytes);
    let platform = ExportTarget::Host.platform();
    let context = ImportContext::new(asset.meta, &platform)
        .with_project_source(source, AssetPathScope::under(asset_root.clone()));
    nara_import_baozi::import_with_report(&bytes, &context)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

fn locate_warning(
    warning: &ModelImportWarning,
    asset_root: &AssetSourcePath,
    asset: IndexedAsset<'_>,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::from(warning);
    if let Some(relative) = diagnostic.path.as_deref()
        && let Ok(parsed) = AssetSourcePath::new(relative)
        && !relative.starts_with(&format!("{}/", asset_root.as_str()))
    {
        diagnostic.path = Some(asset_root.joined(&parsed).to_string());
    }
    asset.locate(diagnostic)
}
