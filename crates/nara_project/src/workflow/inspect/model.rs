use nara_asset::{AssetPathScope, ImportContext, ImportDependencyIo, model::ModelAsset};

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
    let bytes = asset
        .read(&source, ImportDependencyIo::MAX_FILE_BYTES as u64)
        .map_err(|error| {
            asset.locate(Diagnostic::error(
                "nara.import.read_source",
                "import",
                error.to_string(),
            ))
        })?;
    let platform = ExportTarget::Host.platform();
    let context = ImportContext::new(asset.meta, &platform)
        .with_project_source(&source, AssetPathScope::under(index.asset_root.clone()));
    let imported = nara_import_baozi::import_with_report(&bytes, &context)
        .map_err(|error| asset.locate(Diagnostic::from(&error)))?;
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
    });
    report
        .diagnostics
        .extend(imported.warnings.iter().map(|warning| {
            let mut diagnostic = Diagnostic::from(warning);
            if let Some(relative) = diagnostic.path.as_deref()
                && let Ok(parsed) = nara_asset::AssetSourcePath::new(relative)
                && !relative.starts_with(&format!("{}/", index.asset_root.as_str()))
            {
                diagnostic.path = Some(index.asset_root.joined(&parsed).to_string());
            }
            asset.locate(diagnostic)
        }));
    Ok(())
}
