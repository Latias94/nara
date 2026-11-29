use std::collections::HashMap;

use baozi::{NodeId, SkinMatrixSpaces, SkinRef};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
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
    skin: SkinRef<'_>,
    index: usize,
    node_rows: &HashMap<NodeId, u32>,
    nodes: &[ModelNode],
    ctx: &ImportContext<'_>,
    products: &mut Vec<ImportedProduct>,
) -> Result<EncodedSkin, ImportError> {
    if skin.matrix_spaces() != SkinMatrixSpaces::canonical() {
        return Err(invalid(format!(
            "skin {index} requires unsupported noncanonical bind spaces"
        )));
    }
    if !(1..=MAX_SKELETON_JOINTS).contains(&skin.joint_count()) {
        return Err(invalid(format!(
            "skin {index} has an unsupported joint count {}",
            skin.joint_count()
        )));
    }
    let joints: Vec<_> = skin.joints().map(|id| node_rows[&id]).collect();
    let mut palette_slots = HashMap::new();
    for (slot, &joint) in joints.iter().enumerate() {
        if palette_slots.insert(joint, node_index(slot)?).is_some() {
            return Err(invalid(format!(
                "skin {index} repeats model node {joint} in its palette"
            )));
        }
    }

    let identity = Mat4::IDENTITY.as_dmat4();
    let mut collapsed_ancestors = HashMap::new();
    let mut path = Vec::new();
    let mut skeleton = Vec::with_capacity(joints.len());
    for (&index, inverse_bind) in joints.iter().zip(skin.inverse_bind_matrices()) {
        let node = &nodes[index as usize];
        let mut next = node.parent;
        let (parent, mut transform) = loop {
            let Some(ancestor) = next else {
                break (None, identity);
            };
            if let Some(&slot) = palette_slots.get(&ancestor) {
                break (Some(slot), identity);
            }
            if let Some(&cached) = collapsed_ancestors.get(&ancestor) {
                break cached;
            }
            path.push(ancestor);
            next = nodes[ancestor as usize].parent;
        };
        // Fold static model rows between palette entries without inverting any joint pose.
        for ancestor in path.drain(..).rev() {
            transform *= Mat4::from(nodes[ancestor as usize].local_transform).as_dmat4();
            collapsed_ancestors.insert(ancestor, (parent, transform));
        }
        transform *= Mat4::from(node.local_transform).as_dmat4();
        let mut columns = [0.0; 16];
        for (column, value) in columns.iter_mut().zip(transform.to_cols_array()) {
            *column = narrow(value, "joint rest transform")?;
        }
        let local_transform = Affine3A::from_mat4(Mat4::from_cols_array(&columns));
        skeleton.push(SkeletonJoint {
            name: node.name.clone(),
            parent,
            local_transform,
            inverse_bind: affine(inverse_bind)?,
        });
    }
    let asset = SkeletonAsset::new(skeleton).map_err(ImportError::adapter)?;
    let reference = ctx.named_subproduct(&format!("skeleton:{index}"))?;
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
