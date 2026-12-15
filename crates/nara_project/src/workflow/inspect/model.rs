use nara_asset::model::ModelAsset;

use super::{
    AssetInspection, Diagnostic, IndexedAsset, InspectError, Inspection, ModelAnimationInspection,
    ModelInspection, ModelNodeInspection, ModelPrimitiveInspection, ModelSkinInspection,
    ProductInspection,
};
use nara_cook::source::{import_model, locate_model_warning};

pub(super) fn inspect(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    report: &mut AssetInspection,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), InspectError> {
    let source = index.source();
    let imported = import_model(&source, index.asset_root(), asset, |_| {})?;
    if stop() {
        return Err(super::Cancelled.into());
    }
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
            if stop() {
                return Err(super::Cancelled);
            }
            let mut dependencies = product.dependencies.clone();
            dependencies.sort_unstable();
            dependencies.dedup();
            Ok(ProductInspection {
                reference: product.reference,
                kind: product.kind,
                byte_size: product.bytes.len(),
                dependencies,
            })
        })
        .collect::<Result<_, _>>()?;
    let nodes = model.nodes();
    report.model = Some(ModelInspection {
        nodes: nodes
            .iter()
            .map(|node| {
                if stop() {
                    return Err(super::Cancelled);
                }
                Ok(ModelNodeInspection {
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
            })
            .collect::<Result<_, _>>()?,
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
            .map(|warning| locate_model_warning(warning, index.asset_root(), asset)),
    );
    Ok(())
}
