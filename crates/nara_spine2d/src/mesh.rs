use crate::{SpineError, SpinePlayer};
use nara_core::Color;
use nara_render_data::{
    DynamicBlend2d, DynamicDraw2d, DynamicMesh2d, DynamicMesh2dError, DynamicVertex2d,
};
use spine2d::{BlendMode, DrawList, SkeletonRenderer, Vertex};

/// Reuse for any number of players. Their immutable assets own the indexed page tables.
#[derive(Default)]
pub struct SpineRenderScratch {
    renderer: SkeletonRenderer,
    list: DrawList,
    pma: Vec<bool>,
}
impl SpineRenderScratch {
    /// Publish one complete pose. An unresolved region or invalid frame leaves the
    /// previous snapshot visible. The next begin_write discards partial staging.
    pub fn sync(
        &mut self,
        player: &SpinePlayer,
        mesh: &mut DynamicMesh2d,
    ) -> Result<(), SpineError> {
        let asset = player.asset();
        let skeleton = player.skeleton();
        self.renderer
            .render(skeleton, Some(asset.atlas()), &mut self.list);
        let list = &self.list;
        use nara_render_data::mesh2d::{MAX_MESH2D_INDICES, MAX_MESH2D_VERTICES};
        if list.vertices.len() > MAX_MESH2D_VERTICES || list.indices.len() > MAX_MESH2D_INDICES {
            return Err(DynamicMesh2dError::Capacity.into());
        }
        self.pma.clear();
        self.pma.resize(list.vertices.len(), false);
        // PMA black dark tint and absent dark tint have identical vertex bytes.
        // Conservatively enable two-color for PMA batches when black is active.
        let black_dark = skeleton
            .slots()
            .iter()
            .any(|s| s.applied_has_dark_color() && s.applied_dark_color() == [0.; 3]);
        mesh.begin_write();
        for draw in &list.draws {
            let page = draw
                .atlas_id
                .zip(draw.page_index)
                .and_then(|(id, index)| asset.page(id, index))
                .ok_or_else(|| SpineError::UnresolvedRegion(draw.texture_path.clone()))?;
            let first =
                u32::try_from(draw.first_index).map_err(|_| DynamicMesh2dError::Capacity)?;
            let count =
                u32::try_from(draw.index_count).map_err(|_| DynamicMesh2dError::Capacity)?;
            let mut batch = DynamicDraw2d::new(page.textures.texture.clone(), first, count);
            // Keep the full-page normal clamp. Clipped or merged geometry
            // cannot recover the original atlas region boundaries.
            batch.normal_texture = page.textures.normal.clone();
            batch.lit = batch.normal_texture.is_some();
            batch.alpha_encoding = page.encoding;
            batch.blend = match draw.blend {
                BlendMode::Normal => DynamicBlend2d::Normal,
                BlendMode::Additive => DynamicBlend2d::Additive,
                BlendMode::Multiply => DynamicBlend2d::Multiply,
                BlendMode::Screen => DynamicBlend2d::Screen,
            };
            let pma = draw.premultiplied_alpha;
            batch.two_color = pma && black_dark;
            // Merged batches may contain differently tinted slots. Each attachment
            // owns its vertices, but a triangle can revisit the same index.
            for &index in &list.indices[draw.first_index..draw.first_index + draw.index_count] {
                let i = index as usize;
                let v = list
                    .vertices
                    .get(i)
                    .ok_or(DynamicMesh2dError::InvalidIndex(i))?;
                batch.two_color |= v.dark_color != [0., 0., 0., 1.];
                self.pma[i] = pma;
            }
            mesh.push_draw(batch);
        }
        // Keep the original vertex order (including unused vertices for bounds).
        // Decode each distinct run of slot colors only once.
        let mut last = None;
        let mut buffer = [DynamicVertex2d::default(); 64];
        for (vertices, flags) in list.vertices.chunks(64).zip(self.pma.chunks(64)) {
            for ((out, v), &pma) in buffer.iter_mut().zip(vertices).zip(flags) {
                let key = (v.color, v.dark_color, pma);
                let (color, dark_color) = match last {
                    Some((k, colors)) if k == key => colors,
                    _ => {
                        let colors = tints(v, pma);
                        last = Some((key, colors));
                        colors
                    }
                };
                *out = DynamicVertex2d {
                    position: v.position,
                    uv: v.uv,
                    color,
                    dark_color,
                };
            }
            mesh.extend_vertices(&buffer[..vertices.len()]);
        }
        mesh.extend_indices(&list.indices);
        mesh.finish_write()?;
        Ok(())
    }
}

// spine2d 0.6 multiplies normalized export channels and then applies light
// opacity to BOTH encoded RGB triples on PMA pages. Undo that before ADR-003.
fn tints(v: &Vertex, pma: bool) -> ([f32; 4], [f32; 4]) {
    let a = v.color[3];
    let decode = |[r, g, b, _]: [f32; 4], alpha| {
        let divisor = if pma && a != 0. { a } else { 1. };
        Color::srgba(r / divisor, g / divisor, b / divisor, alpha).to_array()
    };
    (
        decode(v.color, a),
        decode(v.dark_color, if pma { 1. } else { 0. }),
    )
}
