//! Derived render children of authoritative grid maps.
mod kits;
pub use kits::GridKitPickMap;
use kits::Regions;
use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{
    ChildOf, Commands, Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs,
    Query, Ref, ResMut, Resource,
};
use nara_gridmap_3d::{
    BakeOptions, ChunkDirtyDomains as Dirty, FloorLayerSlice, GridChunkCoord, GridMap3d,
    GridMap3dError, GridMaterialBinding, GridMaterialSlotId, PublicationToken, TerrainMeshingMode,
    bake_chunk_with_options,
};
use nara_render_data_3d::{Mesh3d, NotShadowCaster, StandardMaterial};
use nara_scene::spatial::{SpatialSet, Transform};
use std::collections::{BTreeMap, BTreeSet};

/// Optional runtime overrides for logical terrain slots. Product materials
/// carry their own cooked AO flags. Only inline descriptors are editable.
#[derive(Component, Clone, Debug, Default)]
pub struct GridMaterialPalette(pub BTreeMap<GridMaterialSlotId, StandardMaterial>);

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridMapRenderConfig {
    /// Show cells in this discrete Y-layer cutaway range.
    pub floor_slice: Option<FloorLayerSlice>,
    pub meshing: TerrainMeshingMode,
    /// Per map. Zero pauses baking but still retires unloaded chunks.
    pub max_chunks_per_frame: usize,
    /// Edge length of an instance region in chunks. Zero selects one chunk. Large spans
    /// are subdivided to keep sub-cell offsets representable.
    pub region_chunks: u32,
    pub enable_vertex_ao: bool,
}
impl Default for GridMapRenderConfig {
    fn default() -> Self {
        Self {
            floor_slice: None,
            meshing: TerrainMeshingMode::default(),
            max_chunks_per_frame: 8,
            region_chunks: 4,
            enable_vertex_ao: true,
        }
    }
}

/// Generated children are read-only. Edit the parent map instead.
#[derive(Component, Debug)]
pub struct GridMapRenderProxy;

#[derive(Default, Resource)]
pub struct GridMapRenderHydrator {
    maps: BTreeMap<Entity, MapState>,
}
impl GridMapRenderHydrator {
    /// The latest instance validation error for the region containing this chunk.
    pub fn kit_error(
        &self,
        map: Entity,
        chunk: GridChunkCoord,
    ) -> Option<nara_render_data_3d::MultiMesh3dInstancesError> {
        self.maps.get(&map)?.regions.error(chunk)
    }

    /// Failed chunks retain their previous publication until a new edit.
    pub fn error(&self, map: Entity, chunk: GridChunkCoord) -> Option<&GridMap3dError> {
        self.maps
            .get(&map)?
            .errors
            .get(&chunk)
            .map(|failure| &failure.error)
    }
}

struct Chunk {
    token: PublicationToken,
    terrain: BTreeMap<GridMaterialBinding, Entity>,
}
struct FailedBake {
    token: Option<PublicationToken>,
    error: GridMap3dError,
}
#[derive(Default)]
struct MapState {
    epoch: Option<(u64, u64)>,
    chunks: BTreeMap<GridChunkCoord, Chunk>,
    regions: Regions,
    config: GridMapRenderConfig,
    overrides: bool,
    pending: BTreeSet<GridChunkCoord>,
    errors: BTreeMap<GridChunkCoord, FailedBake>,
}
impl MapState {
    fn retire(&mut self, commands: &mut Commands) {
        for chunk in self.chunks.values() {
            for &id in chunk.terrain.values() {
                commands.entity(id).try_despawn();
            }
        }
        self.regions.retire(commands);
    }

    fn refresh(&mut self, map: &GridMap3d, commands: &mut Commands, all: bool) {
        // A restored or replaced map can have a clean ledger and identical coordinates.
        let epoch = map.publication_epoch();
        if self.epoch.replace(epoch).is_some_and(|old| old != epoch) {
            self.retire(commands);
            self.regions = Regions::default();
            self.chunks.clear();
            self.pending.clear();
            self.errors.clear();
        }
        self.chunks.retain(|&coord, chunk| {
            let keep = map.chunk(coord).is_some()
                && map.ledger().stamp(coord).residency_gen == chunk.token.residency_gen;
            if !keep {
                for &id in chunk.terrain.values() {
                    commands.entity(id).try_despawn();
                }
                self.regions.replace(coord, Vec::new());
            }
            keep
        });
        self.pending.retain(|&c| map.chunk(c).is_some());
        self.errors.retain(|&c, failure| {
            map.chunk(c).is_some() && failure.token == map.publication_token(c).ok()
        });
        for c in map.occupied_chunks() {
            if self.errors.contains_key(&c) {
                continue;
            }
            let dirty = map.chunk(c).unwrap().dirty;
            if all
                || !self
                    .chunks
                    .get(&c)
                    .is_some_and(|chunk| map.is_token_current(&chunk.token))
                || dirty.contains(Dirty::RENDER_TERRAIN)
                || dirty.contains(Dirty::RENDER_INSTANCES)
            {
                self.pending.insert(c);
            }
        }
    }

    fn publish(
        &mut self,
        commands: &mut Commands,
        owner: Entity,
        map: &mut GridMap3d,
        palette: Option<&GridMaterialPalette>,
        bake_options: &BakeOptions,
        c: GridChunkCoord,
    ) -> Result<(), GridMap3dError> {
        let snapshot = map.snapshot(c)?;
        let output = match self.config.meshing {
            TerrainMeshingMode::CulledOnly => bake_chunk_with_options(&snapshot, bake_options)?,
        };
        let mut parts = Vec::new();
        if let Some(mesh) = output.mesh {
            if mesh.slots.len() == 1 {
                parts.push((mesh.slots[0], Mesh3d::from_mesh(mesh.mesh)));
            } else if let Some(assembly) = mesh.into_assembly()? {
                for part in assembly.parts {
                    parts.push((
                        mesh.slots[part.slot_id.raw() as usize],
                        Mesh3d::from_mesh(part.mesh),
                    ));
                }
            }
        }
        // acknowledge calls is_token_current on the entire token, including halo dependencies.
        if !map.acknowledge(
            &output.token,
            Dirty::RENDER_TERRAIN | Dirty::RENDER_INSTANCES,
        ) {
            return Err(GridMap3dError::StalePatch);
        }
        let mut old = self
            .chunks
            .remove(&c)
            .map(|v| v.terrain)
            .unwrap_or_default();
        let mut terrain = BTreeMap::new();
        for (binding, mesh) in parts {
            let mut material = palette
                .and_then(|p| p.0.get(&binding.slot))
                .cloned()
                .or_else(|| binding.material.map(StandardMaterial::product))
                .unwrap_or_default();
            if material.0.inline_asset().is_some_and(|asset| {
                asset.descriptor().vertex_alpha_as_ao != self.config.enable_vertex_ao
            }) {
                material = material.vertex_alpha_as_ao(self.config.enable_vertex_ao);
            }
            let mut proxy = if let Some(id) = old.remove(&binding) {
                commands.entity(id)
            } else {
                commands.spawn((GridMapRenderProxy, ChildOf(owner)))
            };
            proxy.insert((mesh, material, Transform::from_translation(output.origin)));
            if !binding.cast_shadow {
                proxy.insert(NotShadowCaster);
            }
            terrain.insert(binding, proxy.id());
        }
        for id in old.into_values() {
            commands.entity(id).try_despawn();
        }
        self.chunks.insert(
            c,
            Chunk {
                token: output.token,
                terrain,
            },
        );
        self.regions.replace(c, output.kit_instances);
        Ok(())
    }
}

type Transforms<'w, 's> = nara_ecs::InclusiveQuery<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static ChildOf>,
        Option<&'static nara_scene::spatial::SpatialAffineOverride>,
    ),
>;
type Maps<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut GridMap3d,
        Option<&'static GridMapRenderConfig>,
        Option<Ref<'static, GridMaterialPalette>>,
    ),
>;
fn compute_slot_vertex_ao(
    map: &GridMap3d,
    palette: Option<&GridMaterialPalette>,
    enable_vertex_ao: bool,
) -> Option<BTreeSet<GridMaterialSlotId>> {
    if !enable_vertex_ao {
        return None;
    }
    let mut slots = BTreeSet::new();
    for entry in map.palette().iter() {
        if let Some((_, materials, _)) = entry.visual.block() {
            slots.extend([
                materials.top,
                materials.bottom,
                materials.pos_x,
                materials.neg_x,
                materials.pos_z,
                materials.neg_z,
            ]);
        }
    }
    for binding in map.palette().bindings() {
        slots.insert(binding.slot);
    }
    if let Some(p) = palette {
        slots.extend(p.0.keys().copied());
    }
    let total = slots.len();
    slots.retain(|&slot| {
        let binding = map.palette().binding(slot);
        let is_cooked = match palette.and_then(|p| p.0.get(&slot)) {
            Some(mat) => mat.0.inline_asset().is_none(),
            None => binding.material.is_some(),
        };
        !(is_cooked && !binding.vertex_alpha_as_ao)
    });
    (slots.len() != total).then_some(slots)
}

fn hydrate(
    mut commands: Commands,
    mut state: ResMut<GridMapRenderHydrator>,
    mut maps: Maps,
    transforms: Transforms,
    mut kits: kits::Proxies,
) {
    state.maps.retain(|&id, cache| {
        if maps.contains(id) {
            true
        } else {
            cache.retire(&mut commands);
            false
        }
    });
    for (owner, mut map, config, palette) in &mut maps {
        let config = config.copied().unwrap_or_default();
        let entry = state.maps.entry(owner);
        let fresh = matches!(entry, std::collections::btree_map::Entry::Vacant(_));
        let cache = entry.or_default();
        let all = cache.config.enable_vertex_ao != config.enable_vertex_ao
            || cache.config.floor_slice != config.floor_slice
            || cache.config.meshing != config.meshing
            || cache.overrides != palette.is_some()
            || palette.as_ref().is_some_and(|p| p.is_changed());
        // Failures belong to one config revision. A budget-only change can
        // retry failed chunks without invalidating healthy publications.
        let retry = !cache.errors.is_empty() && (all || cache.config != config);
        if retry {
            cache.pending.extend(cache.errors.keys().copied());
            cache.errors.clear();
        }
        cache.config = config;
        cache.overrides = palette.is_some();
        if fresh || all || retry || map.is_changed() {
            cache.refresh(&map, &mut commands, all);
        }
        let budget = config.max_chunks_per_frame.min(cache.pending.len());
        if budget > 0 {
            let bake_options = BakeOptions {
                simulation: false,
                floor_slice: config.floor_slice,
                vertex_ao: config.enable_vertex_ao,
                slot_vertex_ao: compute_slot_vertex_ao(
                    &map,
                    palette.as_deref(),
                    config.enable_vertex_ao,
                ),
            };
            for _ in 0..budget {
                let Some(c) = cache.pending.pop_first() else {
                    break;
                };
                cache.errors.remove(&c);
                if let Err(err) = cache.publish(
                    &mut commands,
                    owner,
                    map.bypass_change_detection(),
                    palette.as_deref(),
                    &bake_options,
                    c,
                ) {
                    cache.errors.insert(
                        c,
                        FailedBake {
                            token: map.publication_token(c).ok(),
                            error: err,
                        },
                    );
                }
            }
        }
        cache.regions.flush(
            &mut commands,
            owner,
            &map,
            config.region_chunks,
            &transforms,
            &mut kits,
        );
    }
}

pub(crate) fn register(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<GridMapRenderHydrator>()?.add_systems(
        CoreStage::PostUpdate,
        hydrate
            .after(SpatialSet::Restore)
            .before(SpatialSet::SpatialPropagateInitial),
    )?;
    Ok(())
}
