use crate::{BelugaAsset, BelugaError};
use beluga_core::{
    AlphaEncoding, AttachmentData, BlendMode, ClipScope, RenderScratch, RenderTape, RenderVertex,
    RigInstance, emit_render_tape, emit_slots_render_tape_with_scratch,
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

/// Reusable per-system scratch buffer holding [`RenderTape`]s for zero-steady-state-allocation
/// publication into Nara's [`DynamicMesh2d`].
#[derive(Default)]
pub struct BelugaRenderScratch {
    tape: RenderTape,
    mask_tape: RenderTape,
    render_scratch: RenderScratch,
}

impl BelugaRenderScratch {
    /// Creates an empty reusable render scratch buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the last emitted main [`RenderTape`].
    pub fn tape(&self) -> &RenderTape {
        &self.tape
    }

    /// Returns the last emitted mask-source [`RenderTape`].
    pub fn mask_tape(&self) -> &RenderTape {
        &self.mask_tape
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

    /// Emits only the `source_slots` of Tier C clip mask `mask_id` in their current deformed pose
    /// into the reusable mask [`RenderTape`] (preserving full `GlueData` seam parity with zero
    /// steady-state allocations) and publishes them into `mask_mesh` as unlit normal-blended draws.
    ///
    /// Returns the tight rig-local AABB `[min_x, min_y, max_x, max_y]` of the emitted mask
    /// geometry, or `None` when no active vertices were emitted. On error, the previous published
    /// snapshot in `mask_mesh` remains intact.
    pub fn sync_mask_source(
        &mut self,
        rig: &RigInstance,
        mask_id: u16,
        asset: &BelugaAsset,
        mask_mesh: &mut DynamicMesh2d,
    ) -> Result<Option<[f32; 4]>, BelugaError> {
        let mask = rig
            .data
            .clip_masks
            .iter()
            .find(|m| m.mask_id == mask_id)
            .ok_or(BelugaError::MissingMaskDefinition { mask_id })?;

        if !rig.data.glues.is_empty() {
            preflight_capacity(rig)?;
        }
        preflight_slots_capacity(rig, &mask.source_slots)?;
        emit_slots_render_tape_with_scratch(
            rig,
            &mask.source_slots,
            &mut self.render_scratch,
            &mut self.mask_tape,
        );

        if self.mask_tape.vertices.len() > MAX_MESH2D_VERTICES
            || self.mask_tape.indices.len() > MAX_MESH2D_INDICES
        {
            return Err(BelugaError::Capacity {
                vertices: self.mask_tape.vertices.len(),
                max_vertices: MAX_MESH2D_VERTICES,
                indices: self.mask_tape.indices.len(),
                max_indices: MAX_MESH2D_INDICES,
            });
        }

        mask_mesh.begin_write();
        for draw in &self.mask_tape.draws {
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

            let mut batch =
                DynamicDraw2d::new(page.texture.clone(), draw.first_index, draw.index_count);
            batch.blend = DynamicBlend2d::Normal;
            batch.alpha_encoding = match draw.alpha_encoding {
                AlphaEncoding::Straight => AlphaEncoding2d::Straight,
                AlphaEncoding::Premultiplied => AlphaEncoding2d::Premultiplied,
            };
            batch.two_color = false;
            batch.normal_texture = None;
            batch.lit = false;
            batch.mask_texture = None;
            batch.mask_invert = false;
            batch.mask_uv_bounds = None;
            mask_mesh.push_draw(batch);
        }

        let vertices: &[DynamicVertex2d] = bytemuck::cast_slice(&self.mask_tape.vertices);
        mask_mesh.extend_vertices(vertices);
        mask_mesh.extend_indices(&self.mask_tape.indices);
        mask_mesh.finish_write()?;

        Ok(compute_vertices_aabb(&self.mask_tape.vertices))
    }
}

fn compute_vertices_aabb(vertices: &[RenderVertex]) -> Option<[f32; 4]> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for v in vertices {
        let [x, y] = v.position;
        if !x.is_finite() || !y.is_finite() {
            continue;
        }
        if x < min_x {
            min_x = x;
        }
        if y < min_y {
            min_y = y;
        }
        if x > max_x {
            max_x = x;
        }
        if y > max_y {
            max_y = y;
        }
    }
    if min_x <= max_x && min_y <= max_y {
        Some([min_x, min_y, max_x, max_y])
    } else {
        None
    }
}

fn preflight_capacity(rig: &RigInstance) -> Result<(), BelugaError> {
    preflight_slots_capacity(rig, rig.effective_draw_order())
}

fn preflight_slots_capacity(rig: &RigInstance, slots: &[u16]) -> Result<(), BelugaError> {
    let mut total_verts: usize = 0;
    let mut total_indices: usize = 0;
    let data = &rig.data;

    for &slot_idx in slots {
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
