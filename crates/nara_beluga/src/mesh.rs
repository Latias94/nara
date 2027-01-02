use crate::{BelugaAsset, BelugaError};
use beluga_core::{
    AlphaEncoding, AttachmentData, BlendMode, ClipScope, RenderTape, RenderVertex, RigInstance,
    emit_render_tape,
};
use nara_asset::TextureRef;
use nara_render_data::{
    AlphaEncoding2d, DynamicBlend2d, DynamicDraw2d, DynamicMesh2d, DynamicVertex2d,
    mesh2d::{MAX_MESH2D_INDICES, MAX_MESH2D_VERTICES},
};

const _: () = {
    use std::mem::{align_of, offset_of, size_of};
    assert!(size_of::<RenderVertex>() == size_of::<DynamicVertex2d>());
    assert!(align_of::<RenderVertex>() == align_of::<DynamicVertex2d>());
    assert!(offset_of!(RenderVertex, position) == offset_of!(DynamicVertex2d, position));
    assert!(offset_of!(RenderVertex, uv) == offset_of!(DynamicVertex2d, uv));
    assert!(offset_of!(RenderVertex, color) == offset_of!(DynamicVertex2d, color));
    assert!(offset_of!(RenderVertex, dark_color) == offset_of!(DynamicVertex2d, dark_color));
};

/// Reusable per-system scratch buffer holding a [`RenderTape`] for zero-steady-state-allocation
/// publication into Nara's [`DynamicMesh2d`].
#[derive(Default)]
pub struct BelugaRenderScratch {
    tape: RenderTape,
}

impl BelugaRenderScratch {
    /// Creates an empty reusable render scratch buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the last emitted [`RenderTape`].
    pub fn tape(&self) -> &RenderTape {
        &self.tape
    }

    /// Emits `rig` into the reusable [`RenderTape`] and publishes a complete double-buffered
    /// [`DynamicMesh2d`] snapshot. On error, the previous published snapshot remains intact.
    pub fn sync(
        &mut self,
        rig: &RigInstance,
        asset: &BelugaAsset,
        mesh: &mut DynamicMesh2d,
    ) -> Result<(), BelugaError> {
        preflight_capacity(rig)?;
        emit_render_tape(rig, &mut self.tape);

        if self.tape.vertices.len() > MAX_MESH2D_VERTICES
            || self.tape.indices.len() > MAX_MESH2D_INDICES
        {
            return Err(BelugaError::Capacity {
                vertices: self.tape.vertices.len(),
                max_vertices: MAX_MESH2D_VERTICES,
                indices: self.tape.indices.len(),
                max_indices: MAX_MESH2D_INDICES,
            });
        }

        mesh.begin_write();
        for draw in &self.tape.draws {
            let (mask_texture, mask_invert, mask_uv_bounds) = match draw.clip_scope {
                ClipScope::None | ClipScope::CpuConvex => (None, false, None),
                ClipScope::MaskedDraw { mask_id, invert } => {
                    let mask = asset
                        .mask_texture(mask_id)
                        .ok_or(BelugaError::MissingMask { mask_id })?
                        .clone();
                    (Some(mask), invert, asset.mask_uv_bounds(mask_id))
                }
                unsupported @ ClipScope::IsolatedGroup { .. } => {
                    return Err(BelugaError::UnsupportedClipScope(unsupported));
                }
            };

            let page = asset
                .page(draw.atlas_page)
                .ok_or(BelugaError::MissingPage {
                    index: draw.atlas_page,
                })?;

            if matches!(page.texture, TextureRef::RenderTarget(_))
                && draw.alpha_encoding == AlphaEncoding::Straight
            {
                return Err(BelugaError::RenderTargetStraightAlpha {
                    index: draw.atlas_page,
                });
            }

            let normal_texture = match draw.normal_page {
                Some(normal_idx) => asset
                    .page(normal_idx)
                    .ok_or(BelugaError::MissingPage { index: normal_idx })?
                    .normal
                    .clone(),
                None => None,
            };

            let mut batch =
                DynamicDraw2d::new(page.texture.clone(), draw.first_index, draw.index_count);
            batch.blend = match draw.blend {
                BlendMode::Normal => DynamicBlend2d::Normal,
                BlendMode::Additive => DynamicBlend2d::Additive,
                BlendMode::Multiply => DynamicBlend2d::Multiply,
                BlendMode::Screen => DynamicBlend2d::Screen,
            };
            batch.alpha_encoding = match draw.alpha_encoding {
                AlphaEncoding::Straight => AlphaEncoding2d::Straight,
                AlphaEncoding::Premultiplied => AlphaEncoding2d::Premultiplied,
            };
            batch.two_color = draw.two_color;
            batch.normal_texture = normal_texture;
            batch.lit = draw.lit && batch.normal_texture.is_some();
            batch.mask_texture = mask_texture;
            batch.mask_invert = mask_invert;
            batch.mask_uv_bounds = mask_uv_bounds;
            mesh.push_draw(batch);
        }

        let vertices: &[DynamicVertex2d] = bytemuck::cast_slice(&self.tape.vertices);
        mesh.extend_vertices(vertices);
        mesh.extend_indices(&self.tape.indices);
        mesh.finish_write()?;
        Ok(())
    }
}

fn preflight_capacity(rig: &RigInstance) -> Result<(), BelugaError> {
    let mut total_verts: usize = 0;
    let mut total_indices: usize = 0;
    let data = &rig.data;

    for &slot_idx in rig.effective_draw_order() {
        let s_idx = slot_idx as usize;
        let (Some(slot_state), Some(slot_data)) =
            (rig.effective_slots().get(s_idx), data.slots.get(s_idx))
        else {
            continue;
        };
        if !rig
            .active_bones
            .get(slot_data.bone as usize)
            .copied()
            .unwrap_or(true)
        {
            continue;
        }
        let Some(att_idx) = slot_state.attachment else {
            continue;
        };
        let Some(attachment) = data.attachments.get(att_idx as usize) else {
            continue;
        };
        let (v_count, i_count) = match attachment {
            AttachmentData::Region { .. } => (4usize, 6usize),
            AttachmentData::WeightedMesh {
                vertices, indices, ..
            } => (vertices.len(), indices.len()),
            AttachmentData::BoundingBox { .. }
            | AttachmentData::Point { .. }
            | AttachmentData::Path { .. } => (0, 0),
        };
        total_verts = total_verts
            .checked_add(v_count)
            .ok_or(BelugaError::Capacity {
                vertices: usize::MAX,
                max_vertices: MAX_MESH2D_VERTICES,
                indices: total_indices,
                max_indices: MAX_MESH2D_INDICES,
            })?;
        total_indices = total_indices
            .checked_add(i_count)
            .ok_or(BelugaError::Capacity {
                vertices: total_verts,
                max_vertices: MAX_MESH2D_VERTICES,
                indices: usize::MAX,
                max_indices: MAX_MESH2D_INDICES,
            })?;
        if total_verts > MAX_MESH2D_VERTICES || total_indices > MAX_MESH2D_INDICES {
            return Err(BelugaError::Capacity {
                vertices: total_verts,
                max_vertices: MAX_MESH2D_VERTICES,
                indices: total_indices,
                max_indices: MAX_MESH2D_INDICES,
            });
        }
    }
    Ok(())
}
