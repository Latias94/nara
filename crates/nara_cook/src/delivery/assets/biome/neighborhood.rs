//! Resolve an authored grid independently of product-walk order. Read neighbouring
//! documents through the same prefab expander, without recursively cooking their scatter.
use super::super::scene::ExpandedScene;
use super::{CookInputs, Cooker, DeliveryError, Source};
use nara_asset::{SCENE_IMPORTER, cook::ImportCacheOptions};
use nara_core::{AssetId, EntityUuid};
use nara_render_data_3d::BiomeScatter3d;
use nara_scene::{WorldPartitionCellSource, WorldPartitionGridSource, authoring::SceneDocument};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn bounds(cell: &WorldPartitionCellSource, size: f64) -> ([f64; 3], [f64; 3]) {
    let min = cell.coord.to_array().map(|v| f64::from(v) * size);
    cell.bounds
        .map_or((min, min.map(|v| v + size)), |b| (b.min(), b.max()))
}

type Neighborhood = (
    Option<WorldPartitionGridSource>,
    BTreeMap<AssetId, ExpandedScene>,
);

fn grids(
    doc: &SceneDocument,
    source: Source<'_>,
) -> impl Iterator<Item = Result<WorldPartitionGridSource, DeliveryError>> {
    doc.entities.iter().filter_map(move |e| {
        e.typed::<WorldPartitionGridSource>()
            .transpose()
            .map(|g| g.map_err(|e| source.error(e)))
    })
}

impl Cooker {
    pub(super) fn neighborhood(
        &self,
        asset: Source<'_>,
        doc: &SceneDocument,
        generators: &[(EntityUuid, BiomeScatter3d)],
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<Neighborhood, DeliveryError> {
        let mut grid = None;
        let mut neighbours = BTreeMap::new();
        for local in grids(doc, asset) {
            if grid.replace(local?).is_some() {
                return Err(asset.error("ambiguous scatter partition grid"));
            }
        }
        if grid.is_some() {
            return Ok((grid, neighbours));
        }
        // One cell scene can own several disjoint footprints in a delivery root.
        for root in &self.delivery_scenes {
            if root.entry_uuid == asset.id || root.baked_asset_id.is_some() {
                continue;
            }
            let source = self.asset(root.entry_uuid)?;
            if source.meta.importer() != SCENE_IMPORTER {
                continue;
            }
            let expanded = self.expand_scene(source, inputs.as_deref_mut(), options)?;
            let mut matched = false;
            for candidate in grids(&expanded.document, source) {
                let candidate = candidate?;
                if candidate.cells.iter().any(|c| c.scene == asset.id) {
                    if grid.replace(candidate).is_some() {
                        return Err(asset.error("multiple grids own this scatter scene"));
                    }
                    matched = true;
                }
            }
            if matched {
                neighbours.insert(source.id, expanded);
            }
        }
        let Some(mut grid) = grid else {
            return Ok((None, neighbours));
        };
        // A blocker cannot influence a placement beyond the larger exclusion radius.
        // Water distance tests may reach further, including across several narrow cells.
        let radius = generators
            .iter()
            .flat_map(|(_, s)| &s.species)
            .map(|r| {
                r.min_spacing
                    .max(r.cross_species_exclusion)
                    .max(r.bank_distance.map_or(0., |b| b.max))
            })
            .fold(0., f32::max) as f64;
        let size = f64::from(grid.cell_size);
        let owned: Vec<_> = grid
            .cells
            .iter()
            .filter(|c| c.scene == asset.id)
            .map(|c| bounds(c, size))
            .collect();
        let halo: BTreeSet<_> = grid
            .cells
            .iter()
            .filter(|c| {
                if c.scene == asset.id {
                    return false;
                }
                let (lo, hi) = bounds(c, size);
                owned.iter().any(|(a, b)| {
                    lo[1] < b[1]
                        && a[1] < hi[1]
                        && [0, 2]
                            .into_iter()
                            .all(|i| lo[i] <= b[i] + radius && a[i] <= hi[i] + radius)
                })
            })
            .map(|c| c.scene)
            .collect();
        grid.cells.retain(|c| c.scene == asset.id);
        for id in halo {
            crate::delivery::check_stop(options.stop)?;
            let source = self.asset(id)?;
            if source.meta.importer() == SCENE_IMPORTER {
                neighbours.insert(
                    id,
                    self.expand_scene(source, inputs.as_deref_mut(), options)?,
                );
            }
        }
        Ok((Some(grid), neighbours))
    }
}
