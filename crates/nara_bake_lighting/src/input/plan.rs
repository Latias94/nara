use crate::{BakeError, atlas::UvTriangle, invalid, light::Light, trace::Triangle};
use nara_asset::model::{Material3dDescriptor, MeshAsset};
use nara_render_data::RenderLayers;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::{MeshPlacement, Page, geometry, static_triangles};

pub(super) const WORKING_LIMIT: usize = 1024 * 1024 * 1024;
#[derive(Default)]
pub(super) struct BakePlan {
    counts: HashMap<*const MeshAsset, usize>,
    pub(super) placements: Vec<(Arc<MeshAsset>, Arc<Material3dDescriptor>, MeshPlacement)>,
    pub(super) layers: BTreeMap<Page, RenderLayers>,
    pub(super) bytes: usize,
}
impl BakePlan {
    pub(super) fn charge(&mut self, count: usize, stride: usize) -> Result<(), BakeError> {
        self.bytes = count
            .checked_mul(stride)
            .and_then(|n| self.bytes.checked_add(n))
            .filter(|n| *n <= WORKING_LIMIT)
            .ok_or_else(|| invalid("bake working memory budget exceeded"))?;
        Ok(())
    }
    pub(super) fn stage(
        &mut self,
        mesh: &Arc<MeshAsset>,
        material: &Arc<Material3dDescriptor>,
        placement: MeshPlacement,
        dry: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), BakeError> {
        if !static_triangles(mesh)
            || material.alpha_mode.is_blended()
            || placement.binding.is_none() && dry
        {
            return Ok(());
        }
        let count = match self.counts.entry(Arc::as_ptr(mesh)) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                mesh.draw_index_ranges()
                    .try_fold(0usize, |n, r| n.checked_add(r.len() / 3))
                    .ok_or_else(|| invalid("triangle count overflow"))?,
            ),
        };
        self.charge(1, size_of::<MeshPlacement>() * 2)?;
        if !dry {
            self.charge(
                count,
                2 * size_of::<Triangle>() + crate::trace::BVH_BYTES_PER_FACE,
            )?;
        }
        if let Some(binding) = placement.binding {
            self.charge(count, 2 * size_of::<UvTriangle>() + 256)?;
            // Keep the raw expansion charge even when no face survives world-space projection.
            let mut valid = false;
            for (i, vertices) in mesh.draw_triangles().enumerate() {
                if i % 256 == 0 && stop() {
                    return Err(BakeError::Interrupted);
                }
                let points = vertices.map(|v| {
                    placement
                        .frame
                        .world
                        .transform_point3(mesh.positions()[v as usize])
                });
                if points.iter().any(|p| !p.is_finite()) {
                    return Err(invalid(format!(
                        "invalid world position on {}",
                        placement.id
                    )));
                }
                if geometry(points).is_some() {
                    valid = true;
                    break;
                }
            }
            if !valid {
                return Ok(());
            }
            let layers = self
                .layers
                .entry((binding.atlas.unwrap_or(placement.id), binding.layer))
                .or_insert(RenderLayers::NONE);
            *layers = layers.union(placement.frame.layers);
        }
        self.placements
            .push((mesh.clone(), material.clone(), placement));
        Ok(())
    }
    pub(super) fn admit_atlas(
        &mut self,
        report: &crate::BakeLightingReport,
        lights: &[Light],
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<nara_render_data_3d::LightmapPageLayout>, BakeError> {
        let size = report.effective_atlas_size;
        let mut layouts = Vec::new();
        let mut pages = 0usize;
        let mut peak = 0;
        // Reject a provably oversized set before indexing even a single light.
        crate::atlas::check_budget(size, self.layers.len())?;
        let index =
            if !self.layers.is_empty() && report.mode == crate::BakeLightingMode::MixedShadowmask {
                crate::light::ShadowIndex::build(lights, stop)?
            } else {
                Default::default()
            };
        for &layers in self.layers.values() {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            let layout = nara_render_data_3d::LightmapPageLayout {
                directional: report.directional_lightmaps,
                shadowmask_lights: index.select(layers),
            };
            let count = layout.pages_per_set() as usize;
            pages = pages
                .checked_add(count)
                .ok_or_else(|| invalid("page count overflow"))?;
            crate::atlas::check_budget(size, pages)?;
            peak = peak.max(count);
            layouts.push(layout);
        }
        if pages != 0 {
            let cells = (size as usize)
                .checked_pow(2)
                .ok_or_else(|| invalid("atlas size overflow"))?;
            self.charge(cells, 32)?;
            if !report.dry_run {
                let stride = pages
                    .checked_mul(8)
                    .and_then(|archive| peak.checked_add(4)?.checked_mul(16)?.checked_add(archive))
                    .ok_or_else(|| invalid("atlas working memory overflow"))?;
                self.charge(cells, stride)?;
            }
        }
        Ok(layouts)
    }
}
