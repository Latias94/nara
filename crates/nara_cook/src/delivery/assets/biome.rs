//! Offline scatter consumes generators after prefab expansion. Only the generator component is
//! removed, preserving the entity's UUID, children and other components. The resulting NSCN
//! carries ordinary product-backed batches, so a runtime generator query cannot spawn them again.
mod neighborhood;
mod terrain;

use super::{Cooker, DeliveryError, source::Source};
use crate::delivery::freshness::CookInputs;
use nara_asset::{AssetProductRef, Heightfield3dAsset, NpakEntryKind, cook::ImportCacheOptions};
use nara_core::{Affine3A, EntityUuid, Quat, Vec3};
use nara_reflect::Schema;
use nara_render_data_3d::{
    BiomePlacement3d, BiomeScatter3d, BiomeSpeciesRule3d, HydrologyField3d, HydrologyWaterBody3d,
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, River3d,
    Terrain3dSource, Water3d, WorldRectXz3d,
};
use nara_scene::{
    WorldPartitionGridSource,
    authoring::{SceneDocument, SceneEntity, prefab::MAX_EXPANDED_ENTITIES},
    spatial::Transform,
};
use std::collections::{BTreeMap, BTreeSet};
use terrain::{Terrain, Tile};

/// Bump for changes to the solver, sampling, chunk layout or lowering policy.
pub(in crate::delivery) const SOLVER_VERSION: u32 = 2;
const DEFAULT_CHUNK_SIZE: f64 = 64.;

pub(super) struct Biome {
    generators: Vec<(EntityUuid, BiomeScatter3d)>,
    tiles: Vec<Tile>,
    water: HydrologyField3d,
    grid: Option<WorldPartitionGridSource>,
}

fn world_transform<'a>(
    asset: Source<'_>,
    rows: &BTreeMap<EntityUuid, &'a SceneEntity>,
    mut row: &'a SceneEntity,
) -> Result<Affine3A, DeliveryError> {
    let mut world = Affine3A::IDENTITY;
    for _ in 0..rows.len() {
        let local = row
            .typed::<Transform>()
            .map_err(|e| asset.error(e))?
            .unwrap_or_default();
        world = local.affine() * world;
        let Some(parent) = row.parent else {
            return Ok(world);
        };
        row = rows
            .get(&parent)
            .ok_or_else(|| asset.error("missing terrain or water parent"))?;
    }
    Err(asset.error("cyclic terrain or water hierarchy"))
}

impl Cooker {
    /// The document and transitive prefabs already key the cache by rules, transforms,
    /// indexed splats, partition geometry and hydrology. Add the actual NTER products,
    /// including embedded splats and every neighbour reachable by the solver's halo.
    pub(super) fn biome_inputs(
        &self,
        asset: Source<'_>,
        doc: &SceneDocument,
        version: &mut String,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<Option<Biome>, DeliveryError> {
        if !doc.entities.iter().any(|row| {
            row.components
                .keys()
                .any(|id| id.as_str() == BiomeScatter3d::COMPONENT_ID)
        }) {
            return Ok(None);
        }
        let mut generators = Vec::new();
        let mut tiles = Vec::new();
        let mut rivers = Vec::new();
        let mut bodies = Vec::new();
        let mut fields = BTreeMap::<AssetProductRef, Heightfield3dAsset>::new();
        let mut digest = blake3::Hasher::new_derive_key("nara.biome.scene");
        digest.update(&SOLVER_VERSION.to_le_bytes());
        let rows: BTreeMap<_, _> = doc.entities.iter().map(|e| (e.id, e)).collect();
        for (&id, &row) in &rows {
            crate::delivery::check_stop(options.stop)?;
            if let Some(scatter) = row.typed::<BiomeScatter3d>().map_err(|e| asset.error(e))? {
                scatter.validate().map_err(|e| asset.error(e))?;
                for rule in &scatter.species {
                    if rule.mesh.is_none()
                        || rule.material.is_none()
                        || rule.impostor.is_some() != rule.impostor_material.is_some()
                        || rule.impostor_manifest.is_some() && rule.impostor.is_none()
                    {
                        return Err(asset.error(format!(
                            "species {} requires mesh/material product pairs",
                            rule.species_id
                        )));
                    }
                }
                generators.push((id, scatter));
            }
        }
        let (grid, neighbours) =
            self.neighborhood(asset, doc, &generators, inputs.as_deref_mut(), options)?;
        for (id, scene) in &neighbours {
            digest.update(id.as_uuid().as_bytes());
            digest.update(blake3::hash(&scene.source).as_bytes());
            digest.update(&(scene.version.len() as u64).to_le_bytes());
            digest.update(scene.version.as_bytes());
        }
        let mut documents: BTreeMap<_, _> = neighbours
            .iter()
            .map(|(&id, scene)| (id, &scene.document))
            .collect();
        documents.insert(asset.id, doc);
        for doc in documents.into_values() {
            let rows: BTreeMap<_, _> = doc.entities.iter().map(|e| (e.id, e)).collect();
            for &row in rows.values() {
                crate::delivery::check_stop(options.stop)?;
                if let Some(river) = row.typed::<River3d>().map_err(|e| asset.error(e))? {
                    rivers.push(river);
                }
                if let Some(water) = row.typed::<Water3d>().map_err(|e| asset.error(e))? {
                    bodies.push(
                        HydrologyWaterBody3d {
                            water,
                            world_from_local: world_transform(asset, &rows, row)?,
                            origin_offset: [0.; 3],
                            seconds: 0.,
                            wind: None,
                        }
                        .calm(),
                    );
                }
                let Some(terrain) = row.typed::<Terrain3dSource>().map_err(|e| asset.error(e))?
                else {
                    continue;
                };
                if terrain.settings.is_vista {
                    continue;
                }
                let Some(key) = terrain.heightfield else {
                    continue;
                };
                if let std::collections::btree_map::Entry::Vacant(slot) = fields.entry(key) {
                    let source = self.asset(key.source_id())?;
                    if matches!(
                        source.meta.importer(),
                        nara_asset::SCENE_IMPORTER | nara_asset::PREFAB_IMPORTER
                    ) {
                        return Err(asset.error("expected a heightfield product"));
                    }
                    let (bundle, _) =
                        self.cook_asset(source, None, inputs.as_deref_mut(), options)?;
                    let product = bundle.get(key).ok_or_else(|| {
                        self.missing_product(key, Some(AssetProductRef::primary(asset.id)))
                    })?;
                    if product.kind != NpakEntryKind::Heightfield {
                        return Err(DeliveryError::WrongProductKind {
                            owner: AssetProductRef::primary(asset.id),
                            reference: key,
                            expected: NpakEntryKind::Heightfield,
                            actual: product.kind,
                        });
                    }
                    digest.update(blake3::hash(&product.bytes).as_bytes());
                    slot.insert(
                        Heightfield3dAsset::from_cooked(&product.bytes)
                            .map_err(|e| source.error(e))?,
                    );
                }
                let world = world_transform(asset, &rows, row)?;
                let field = &fields[&key];
                let settings = terrain.settings;
                if !settings.valid_holes(field.rows(), field.columns()) {
                    return Err(asset.error("terrain hole mask does not match heightfield cells"));
                }
                digest.update(&(settings.holes.len() as u64).to_le_bytes());
                digest.update(&settings.holes);
                tiles.push(
                    Tile::new(
                        field.clone(),
                        settings.material_splat,
                        settings.holes,
                        world,
                    )
                    .ok_or_else(|| asset.error("scatter requires upright, invertible terrain"))?,
                );
            }
        }
        if tiles.is_empty() && generators.iter().any(|(_, g)| !g.species.is_empty()) {
            return Err(asset.error("BiomeScatter3d requires a terrain heightfield"));
        }
        let mut water = HydrologyField3d::default();
        water.rebuild(&rivers, bodies, Default::default());
        version.push_str(&digest.finalize().to_hex());
        Ok(Some(Biome {
            generators,
            tiles,
            water,
            grid,
        }))
    }
}

struct Chunk {
    coord: [i32; 3],
    rect: WorldRectXz3d,
    vertical: Option<std::ops::Range<f64>>,
}

impl Biome {
    fn chunks(&self, asset: Source<'_>) -> Result<Vec<Chunk>, DeliveryError> {
        let size = self
            .grid
            .as_ref()
            .map_or(DEFAULT_CHUNK_SIZE, |g| f64::from(g.cell_size));
        if let Some(grid) = &self.grid
            && !grid.cells.is_empty()
        {
            let mut chunks = Vec::new();
            for cell in &grid.cells {
                let coord = cell.coord.to_array();
                let ([min_x, low, min_z], [max_x, high, max_z]) = neighborhood::bounds(cell, size);
                if min_x >= max_x || min_z >= max_z || low >= high {
                    continue;
                }
                chunks.push(Chunk {
                    coord,
                    rect: WorldRectXz3d {
                        min_x,
                        min_z,
                        max_x,
                        max_z,
                    },
                    vertical: Some(low..high),
                });
            }
            chunks.sort_by_key(|c| {
                (
                    c.coord,
                    c.rect.min_x.to_bits(),
                    c.rect.min_z.to_bits(),
                    c.rect.max_x.to_bits(),
                    c.rect.max_z.to_bits(),
                    c.vertical
                        .as_ref()
                        .map(|y| (y.start.to_bits(), y.end.to_bits())),
                )
            });
            return Ok(chunks);
        }
        let mut coords = BTreeSet::new();
        for tile in &self.tiles {
            let r = tile.rect;
            let grid = |v: f64| -> Result<i32, DeliveryError> {
                let n = (v / size).floor();
                if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n) {
                    return Err(asset.error("scatter grid coordinate overflow"));
                }
                Ok(n as i32)
            };
            for x in grid(r.min_x)?..=grid(r.max_x.next_down())? {
                for z in grid(r.min_z)?..=grid(r.max_z.next_down())? {
                    coords.insert([x, 0, z]);
                    if coords.len() > MAX_EXPANDED_ENTITIES {
                        return Err(asset.error("scatter chunk budget exceeded"));
                    }
                }
            }
        }
        Ok(coords
            .into_iter()
            .map(|coord| {
                let [min_x, _, min_z] = coord.map(|v| f64::from(v) * size);
                Chunk {
                    coord,
                    rect: WorldRectXz3d {
                        min_x,
                        min_z,
                        max_x: min_x + size,
                        max_z: min_z + size,
                    },
                    vertical: None,
                }
            })
            .collect())
    }

    pub(super) fn expand(
        self,
        asset: Source<'_>,
        mut doc: SceneDocument,
    ) -> Result<SceneDocument, DeliveryError> {
        let chunks = self.chunks(asset)?;
        for row in &mut doc.entities {
            row.components
                .retain(|id, _| id.as_str() != BiomeScatter3d::COMPONENT_ID);
        }
        let mut coord_counts = BTreeMap::<[i32; 3], usize>::new();
        for chunk in &chunks {
            *coord_counts.entry(chunk.coord).or_default() += 1;
        }
        for (generator, scatter) in self.generators {
            let rules: BTreeMap<_, _> = scatter
                .species
                .iter()
                .map(|r| (r.stable_hash(), r))
                .collect();
            let mut owned = BTreeSet::new();
            for (chunk_idx, chunk) in chunks.iter().enumerate() {
                let terrain = Terrain {
                    tiles: &self.tiles,
                    vertical: chunk.vertical.as_ref(),
                };
                let Some(rect) = terrain.coverage(chunk.rect) else {
                    continue;
                };
                let mut batches = BTreeMap::<u64, Vec<BiomePlacement3d>>::new();
                for p in scatter
                    .solve(rect, &terrain, &self.water)
                    .map_err(|e| asset.error(e))?
                {
                    if chunk
                        .vertical
                        .as_ref()
                        .is_some_and(|y| !y.contains(&p.position[1]))
                    {
                        continue;
                    }
                    // Authored bounds may overlap. The lowest coordinate owns the candidate.
                    if chunk.vertical.is_some()
                        && !owned.insert((
                            p.species_hash,
                            p.cell_ix,
                            p.cell_iz,
                            p.position[1].to_bits(),
                        ))
                    {
                        continue;
                    }
                    batches.entry(p.species_hash).or_default().push(p);
                }
                for (hash, placements) in batches {
                    if doc.entities.len() >= MAX_EXPANDED_ENTITIES {
                        return Err(asset.error("scatter entity budget exceeded"));
                    }
                    let key = if coord_counts[&chunk.coord] > 1 {
                        format!(
                            "biome/{generator}/{:?}/{chunk_idx}/{hash:016x}",
                            chunk.coord
                        )
                    } else {
                        format!("biome/{generator}/{:?}/{hash:016x}", chunk.coord)
                    };
                    let uuid = AssetProductRef::named(asset.id, &key)
                        .and_then(|r| r.product().as_subproduct())
                        .expect("nonempty batch identity");
                    let id = EntityUuid::try_from_uuid(uuid).map_err(|e| asset.error(e))?;
                    let mut row = SceneEntity::new(id, key);
                    emit(asset, &mut row, chunk, rules[&hash], placements)?;
                    doc.entities.push(row);
                }
            }
        }
        Ok(doc)
    }
}

fn emit(
    asset: Source<'_>,
    row: &mut SceneEntity,
    chunk: &Chunk,
    rule: &BiomeSpeciesRule3d,
    placements: Vec<BiomePlacement3d>,
) -> Result<(), DeliveryError> {
    let r = chunk.rect;
    let heights = placements.iter().map(|p| p.position[1]);
    let y = heights
        .clone()
        .fold(f64::INFINITY, f64::min)
        .midpoint(heights.fold(f64::NEG_INFINITY, f64::max));
    let anchor = Vec3::new(
        r.min_x.midpoint(r.max_x) as f32,
        y as f32,
        r.min_z.midpoint(r.max_z) as f32,
    );
    row.set(&Transform::from_translation(anchor))
        .map_err(|e| asset.error(e))?;
    let records = placements
        .into_iter()
        .map(|p| {
            let [x, y, z] = p.position;
            let local = Vec3::new(
                (x - f64::from(anchor.x)) as f32,
                (y - f64::from(anchor.y)) as f32,
                (z - f64::from(anchor.z)) as f32,
            );
            MultiMesh3dInstance {
                transform: Affine3A::from_scale_rotation_translation(
                    Vec3::splat(p.scale),
                    Quat::from_rotation_y(p.yaw_radians),
                    local,
                ),
                custom: p.custom,
                ..Default::default()
            }
        })
        .collect::<Vec<_>>();
    let instances = MultiMesh3dInstances::new(records).map_err(|e| asset.error(e))?;
    let mut batch = MultiMesh3d::new(rule.mesh.expect("validated mesh"), instances);
    batch.material = rule.material.map(Into::into);
    batch.displacement_margin = (rule.wind.sway + rule.wind.flutter).max(0.0);
    let [middle, far, terminal] = rule.lod_distances.unwrap_or([32., 64., 128.]);
    for (mesh, material, min_distance) in [
        (rule.lod1, None, middle),
        (rule.lod2, None, far),
        (rule.impostor, rule.impostor_material, terminal),
    ] {
        if let Some(mesh) = mesh {
            batch.lods.push(MultiMeshLod3d {
                mesh: mesh.into(),
                material: material.map(Into::into),
                min_distance,
                max_screen_fraction: None,
            });
        }
    }
    if !batch.lods.is_empty() {
        batch.lod_transition_width = rule.lod_transition_width.unwrap_or_else(|| {
            // Include the base band at zero and skip thresholds without a mesh.
            let mut start = 0.;
            let mut width = 4.0_f32;
            for level in &batch.lods {
                width = width.min((level.min_distance - start) * 0.5);
                start = level.min_distance;
            }
            width
        });
    }
    row.set(&batch).map_err(|e| asset.error(e))
}
