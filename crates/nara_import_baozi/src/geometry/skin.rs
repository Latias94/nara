use std::collections::HashMap;

use baozi::{Scene, scene::Skin};
use nara_asset::{
    AssetProductRef, ImportError, ImportedProduct, NpakEntryKind,
    model::{MAX_SKELETON_JOINTS, ModelNode, SkeletonAsset, SkeletonJoint},
};
use nara_core::{Affine3A, Mat4};

use super::{affine, invalid, narrow, node_index};

pub(super) struct EncodedSkin {
    pub(super) asset: SkeletonAsset,
    pub(super) reference: AssetProductRef,
    pub(super) joints: Vec<u32>,
}

pub(super) fn encode(
    scene: &Scene,
    skin: &Skin,
    reference: AssetProductRef,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    products: &mut Vec<ImportedProduct>,
) -> Result<EncodedSkin, ImportError> {
    if !(1..=MAX_SKELETON_JOINTS).contains(&skin.joints.len()) {
        return Err(invalid(format!(
            "skeleton {reference} has an unsupported joint count {}",
            skin.joints.len()
        )));
    }
    let joints: Vec<u32> = skin
        .joints
        .iter()
        .map(|id| node_to_model[id.index()])
        .collect();
    let mut palette_slots = HashMap::new();
    for (slot, &joint) in joints.iter().enumerate() {
        if palette_slots.insert(joint, node_index(slot)?).is_some() {
            return Err(invalid(format!(
                "skeleton {reference} repeats model node {joint} in its palette"
            )));
        }
    }

    let palette_parents = skin.joint_parents(scene);
    let identity = Mat4::IDENTITY.as_dmat4();
    let mut collapsed_ancestors = HashMap::new();
    let mut path = Vec::new();
    let mut skeleton = Vec::with_capacity(joints.len());
    for ((&joint_id, &palette_parent), &inverse_bind) in skin
        .joints
        .iter()
        .zip(&palette_parents)
        .zip(&skin.inverse_bind_matrices)
    {
        let joint_model_idx = node_to_model[joint_id.index()];
        let node = &nodes[joint_model_idx as usize];
        let parent = palette_parent.map(node_index).transpose()?;
        let expected_parent_node = palette_parent.map(|slot| skin.joints[slot]);
        let local_transform = if scene[joint_id].parent == expected_parent_node {
            // Fast path when the scene parent matches the palette parent (e.g. PromoteToJoints).
            node.local_transform
        } else {
            // Preserve fallback or external non-joint root ancestors above the skin root:
            // fold intermediate static model rows in f64 without inverting any joint pose.
            let mut next = node.parent;
            let mut transform = loop {
                let Some(ancestor) = next else {
                    break identity;
                };
                if palette_slots.contains_key(&ancestor) {
                    debug_assert_eq!(
                        expected_parent_node.map(|id| node_to_model[id.index()]),
                        Some(ancestor)
                    );
                    break identity;
                }
                if let Some(&cached) = collapsed_ancestors.get(&ancestor) {
                    break cached;
                }
                path.push(ancestor);
                next = nodes[ancestor as usize].parent;
            };
            for ancestor in path.drain(..).rev() {
                transform *= Mat4::from(nodes[ancestor as usize].local_transform).as_dmat4();
                collapsed_ancestors.insert(ancestor, transform);
            }
            transform *= Mat4::from(node.local_transform).as_dmat4();
            let mut columns = [0.0; 16];
            for (column, value) in columns.iter_mut().zip(transform.to_cols_array()) {
                *column = narrow(value, "joint rest transform")?;
            }
            Affine3A::from_mat4(Mat4::from_cols_array(&columns))
        };
        skeleton.push(SkeletonJoint {
            name: node.name.clone(),
            parent,
            local_transform,
            inverse_bind: affine(inverse_bind)?,
        });
    }
    let asset = SkeletonAsset::new(skeleton).map_err(ImportError::adapter)?;
    products.push(ImportedProduct::new(
        reference,
        NpakEntryKind::Skeleton,
        asset.encode_cooked().map_err(ImportError::adapter)?,
        Vec::new(),
    ));
    Ok(EncodedSkin {
        asset,
        reference,
        joints,
    })
}
