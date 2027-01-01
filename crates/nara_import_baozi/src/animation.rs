//! Assign stable animation product IDs and keep property and skeletal clips in source order.

mod database;
mod diagnostics;
mod property;
mod sampling;
mod skeletal;
#[cfg(test)]
mod tests;

pub use database::{
    CookedPoseDatabase, CookedPoseDatabaseChunk, PoseDatabaseBudget, PoseDatabaseChunkTier,
    PoseDatabasePlan, cook_pose_database,
};

use crate::{ModelImportAnimation, ModelImportWarning};
use baozi::Scene;
use baozi::formats::gltf::{animation_source_index, unique_animation_name};
use nara_asset::{
    ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{ModelClipKind, ModelNode, ModelTypedClip, named_animation_product},
};
use std::collections::HashMap;

pub(super) struct Targets<'a> {
    pub nodes: &'a [ModelNode],
    pub node_to_model: &'a [u32],
    pub instance_nodes: &'a [usize],
}

pub(super) fn encode(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    targets: Targets<'_>,
    mut bounds: Option<crate::bounds::ModelBounds<'_>>,
    lenient: bool,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<(Vec<ModelImportAnimation>, Vec<ModelTypedClip>), ImportError> {
    let Targets {
        nodes,
        node_to_model,
        instance_nodes,
    } = targets;
    let mut name_counts = HashMap::new();
    for name in scene
        .animations
        .iter()
        .filter_map(|clip| clip.name.as_deref())
    {
        *name_counts.entry(name).or_insert(0_usize) += 1;
    }

    let emit_skeletal =
        !scene.animations.is_empty() && (!scene.skins.is_empty() || scene.vrm.is_some());
    let skeletal_context = emit_skeletal
        .then(|| skeletal::SkeletalCook::new(scene, lenient, warnings))
        .transpose()?;

    let mut animations = Vec::with_capacity(scene.animations.len());
    let mut typed_clips = Vec::new();
    for (id, clip) in scene.animations_iter() {
        let animation = property::encode_clip(clip, nodes, node_to_model, instance_nodes)?;
        let source_index = animation_source_index(scene, id);
        let name = if source_index.is_some() {
            unique_animation_name(scene, id)
        } else {
            clip.name
                .as_deref()
                .filter(|name| name_counts.get(name) == Some(&1))
        };
        let reference = match name.and_then(|name| named_animation_product(ctx.source_id(), name)) {
            Some(reference) => reference,
            None => {
                let key = source_index.map_or_else(
                    || format!("animation:index:{}", id.index()),
                    |index| format!("animation:gltf:{index}"),
                );
                ctx.named_subproduct(&key)?
            }
        };
        products.push(ImportedProduct::new(
            reference,
            NpakEntryKind::PropertyAnimation,
            animation.encode_cooked().map_err(ImportError::adapter)?,
            Vec::new(),
        ));

        let mut report_entry = if let Some(bounds) = &mut bounds {
            bounds.sample(
                nodes,
                &animation,
                clip.name.clone(),
                reference,
                clip.duration as f32,
            )?
        } else {
            ModelImportAnimation {
                name: None,
                clip: reference,
                skeletal_clip: None,
                duration_secs: clip.duration as f32,
                sampled_bounds: None,
                bounds_drift_ratio: None,
                root_motion_displacement: None,
            }
        };
        if let Some(skeletal) = &skeletal_context {
            let bytes = skeletal.cook(scene, id.index(), warnings)?;
            let skeletal_key = match name {
                Some(unique) => format!("skeletal_clip:name:{unique}"),
                None => source_index.map_or_else(
                    || format!("skeletal_clip:index:{}", id.index()),
                    |index| format!("skeletal_clip:gltf:{index}"),
                ),
            };
            let skeletal_ref = ctx.named_subproduct(&skeletal_key)?;
            products.push(ImportedProduct::new(
                skeletal_ref,
                NpakEntryKind::SkeletalClip,
                bytes,
                Vec::new(),
            ));
            typed_clips.push(ModelTypedClip {
                product: skeletal_ref,
                kind: ModelClipKind::SkeletalClip,
            });
            report_entry.skeletal_clip = Some(skeletal_ref);
        }

        animations.push(report_entry);
    }

    Ok((animations, typed_clips))
}
