//! Scene-owned procedural terrain and vegetation, published at partition handoff.
use crate::{
    BiomeScatter3d, BiomeTerrainSample3d, HydrologyField3d, Terrain3d, TerrainSettings3d,
    WorldRectXz3d,
};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_core::{Affine3A, AssetId, Quat, Vec3};
use nara_ecs::{
    Commands, DetectChanges, Entity, IntoScheduleConfigs, Local, Query, Ref, Res, ResMut, Resource,
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    BiomeTerrainSampler3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
};
use nara_scene::{
    SceneActivationKey, SceneManager, WorldPartitionState,
    partition::{PartitionActivationLedger, PartitionAttemptToken, PartitionCommitOutcome},
    spatial::{
        GlobalTransform, InheritedVisibility, SpatialConsumerSet, SpatialRoots, SpatialTaskSet,
        Transform, WorldOriginOffset3d,
    },
};
use std::collections::BTreeMap;

/// Optional procedural payload for a scene that does not already contain authored terrain.
#[derive(Clone, Debug)]
pub struct StreamedTerrain3d {
    pub center: [f64; 3],
    pub terrain: Terrain3d,
    pub scatter: Option<BiomeScatter3d>,
}

/// Configure before streaming. Keys are the actual scene products (detail or proxy).
#[derive(Resource, Default)]
pub struct WorldStreamingCatalog(pub BTreeMap<AssetId, StreamedTerrain3d>);

/// Counts are current except for cumulative retirements. Each stitched pair counts once.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorldStreamingDiagnostics {
    pub mounted_chunks: usize,
    pub pending_chunks: usize,
    pub retired_chunks: usize,
    pub hlod_active_chunks: usize,
    pub active_terrain_tiles: usize,
    pub stitched_apron_edges: usize,
    pub active_vista_cutouts: usize,
}

#[derive(Default)]
pub struct WorldStreamingRuntimePlugin;
impl Plugin for WorldStreamingRuntimePlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECL: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.world.3d.streaming"),
            PluginCategory::Runtime,
        )
        .requires_plugins(&[nara_scene::spatial::SPATIAL_PLUGIN_ID])
        .with_rollback_compatibility(RollbackCompatibility::Incompatible {
            reason: "Asynchronous partition scene publication",
        });
        &DECL
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Topology>()?
            .init_resource::<ScatterState>()?
            .init_resource::<WorldStreamingRuntime>()?
            .init_resource::<WorldStreamingCatalog>()?
            .init_resource::<WorldStreamingDiagnostics>()?
            .add_systems(
                CoreStage::PostUpdate,
                (publish, footprints, scatter)
                    .chain()
                    .after(SpatialConsumerSet::PublishResidency),
            )?
            .add_systems(
                CoreStage::TaskUpdate,
                (publish, footprints, scatter)
                    .chain()
                    .after(SpatialTaskSet::Terrain)
                    .run_if(|time: Res<FixedTime>| time.is_exact_frame()),
            )?;
        Ok(())
    }
}

struct Visit {
    ticket: Option<PartitionAttemptToken>,
    proxy: bool,
    seen: bool,
}
#[derive(Default, Resource)]
pub struct WorldStreamingRuntime {
    ledger: PartitionActivationLedger<Option<Entity>>,
    visits: BTreeMap<SceneActivationKey, Visit>,
}
impl WorldStreamingRuntime {
    /// The current layer and optional procedural terrain entity for an absolute cell.
    pub fn mounted(&self, coord: [i32; 3]) -> Option<(SceneActivationKey, Option<Entity>)> {
        self.ledger
            .published(coord)
            .map(|(key, payload)| (key, *payload))
    }
}

fn publish(
    mut commands: Commands,
    mut state: ResMut<WorldStreamingRuntime>,
    mut stats: ResMut<WorldStreamingDiagnostics>,
    partition: Option<Res<WorldPartitionState>>,
    manager: Option<Res<SceneManager>>,
    catalog: Res<WorldStreamingCatalog>,
    origin: Res<WorldOriginOffset3d>,
) {
    let WorldStreamingRuntime { ledger, visits } = &mut *state;
    for visit in visits.values_mut() {
        visit.seen = false;
    }
    stats.pending_chunks = 0;
    if let (Some(partition), Some(manager)) = (partition, manager) {
        stats.pending_chunks = partition.pending_chunks(&manager);
        for (key, ready, proxy) in partition.streaming_visits(&manager) {
            let coord = key.region.coord();
            if let std::collections::btree_map::Entry::Vacant(entry) = visits.entry(key) {
                let Some(bounds) = partition.streaming_bounds(key.region.scene) else {
                    continue;
                };
                entry.insert(Visit {
                    ticket: Some(ledger.begin_prepare(key, coord, bounds)),
                    proxy,
                    seen: true,
                });
            }
            let visit = visits.get_mut(&key).unwrap();
            visit.seen = true;
            if ready && let Some(ticket) = visit.ticket.take() {
                let payload = catalog.0.get(&key.region.scene).map(|chunk| {
                    let pose = Transform::from_translation(origin.world_f64_to_local(chunk.center));
                    let mut e = commands.spawn((
                        chunk.terrain.clone(),
                        pose,
                        GlobalTransform::from_transform(pose),
                    ));
                    if let Some(rules) = &chunk.scatter {
                        e.insert(rules.clone());
                    }
                    e.id()
                });
                match ledger.commit_ready(ticket, payload) {
                    PartitionCommitOutcome::Published { replaced } => {
                        if let Some(Some(e)) = replaced {
                            commands.entity(e).try_despawn();
                        }
                    }
                    PartitionCommitOutcome::Rejected(payload) => {
                        if let Some(e) = payload {
                            commands.entity(e).try_despawn();
                        }
                        visit.seen = false;
                    }
                }
            }
        }
    }
    stats.mounted_chunks = 0;
    stats.hlod_active_chunks = 0;
    visits.retain(|&key, visit| {
        if !visit.seen {
            stats.retired_chunks += usize::from(visit.ticket.is_none());
            for e in ledger.retire_activation(key).into_iter().flatten() {
                commands.entity(e).try_despawn();
            }
        } else if visit.ticket.is_none() {
            stats.mounted_chunks += 1;
            stats.hlod_active_chunks += usize::from(visit.proxy);
        }
        visit.seen
    });
}

#[derive(Clone, Copy, PartialEq)]
struct Tile {
    entity: Entity,
    rect: WorldRectXz3d,
    center: [f64; 3],
    scale: Vec3,
    layers: RenderLayers,
    pitch: [f64; 2],
}
impl Tile {
    fn new(
        entity: Entity,
        terrain: &Terrain3d,
        pose: &GlobalTransform,
        offset: [f64; 3],
    ) -> Option<Self> {
        let m = pose.affine().matrix3;
        let scale = Vec3::new(m.x_axis.x, m.y_axis.y, m.z_axis.z);
        if scale.min_element() <= 0.
            || m.x_axis.y != 0.
            || m.x_axis.z != 0.
            || m.y_axis.x != 0.
            || m.y_axis.z != 0.
            || m.z_axis.x != 0.
            || m.z_axis.y != 0.
        {
            return None;
        }
        let center = crate::coordinates::WorldCoordResolver::new(offset, false)
            .origin()
            .local_to_world_f64(pose.translation());
        let f = &terrain.heightfield;
        let x = f64::from(f.size().x) * f64::from(scale.x);
        let z = f64::from(f.size().y) * f64::from(scale.z);
        let rect = WorldRectXz3d {
            min_x: center[0] - x * 0.5,
            max_x: center[0] + x * 0.5,
            min_z: center[2] - z * 0.5,
            max_z: center[2] + z * 0.5,
        };
        rect.is_valid().then_some(Self {
            entity,
            center,
            rect,
            scale,
            layers: terrain.settings.render_layers,
            pitch: [x / (f.columns() - 1) as f64, z / (f.rows() - 1) as f64],
        })
    }
    fn stitched(self, b: Self) -> bool {
        let eps = self.pitch[0].max(self.pitch[1]).max(1e-6) * 1e-3;
        if self.layers != b.layers || (0..2).any(|i| (self.pitch[i] - b.pitch[i]).abs() > eps * 0.1)
        {
            return false;
        }
        let (a, b) = (self.rect, b.rect);
        let eq = |x: f64, y: f64| (x - y).abs() <= eps;
        (eq(a.min_z, b.min_z)
            && eq(a.max_z, b.max_z)
            && (eq(a.min_x, b.max_x) || eq(a.max_x, b.min_x)))
            || (eq(a.min_x, b.min_x)
                && eq(a.max_x, b.max_x)
                && (eq(a.min_z, b.max_z) || eq(a.max_z, b.min_z)))
    }
}

// Merge only whole shared edges. Bounding boxes of L shapes would carve the missing corner.
fn compact(rects: &mut Vec<WorldRectXz3d>) {
    let mut i = 0;
    while i < rects.len() {
        let a = rects[i];
        if let Some(j) = (i + 1..rects.len()).find(|&j| {
            let b = rects[j];
            (a.min_x == b.min_x && a.max_x == b.max_x && a.min_z <= b.max_z && b.min_z <= a.max_z)
                || (a.min_z == b.min_z
                    && a.max_z == b.max_z
                    && a.min_x <= b.max_x
                    && b.min_x <= a.max_x)
        }) {
            let b = rects.remove(j);
            rects[i] = WorldRectXz3d {
                min_x: a.min_x.min(b.min_x),
                max_x: a.max_x.max(b.max_x),
                min_z: a.min_z.min(b.min_z),
                max_z: a.max_z.max(b.max_z),
            };
            i = 0;
        } else {
            i += 1;
        }
    }
}

#[derive(Resource, Default)]
struct Topology {
    tiles: Vec<Tile>,
    changed: Vec<Tile>,
}

fn footprints(
    mut terrains: Query<(
        Entity,
        &mut Terrain3d,
        &GlobalTransform,
        &InheritedVisibility,
    )>,
    origin: Res<WorldOriginOffset3d>,
    mut roots: SpatialRoots,
    mut topology: ResMut<Topology>,
    mut tiles: Local<Vec<Tile>>,
    mut rects: Local<Vec<WorldRectXz3d>>,
    mut stats: ResMut<WorldStreamingDiagnostics>,
) -> nara_ecs::SystemResult {
    tiles.clear();
    for (e, t, pose, visible) in terrains.iter() {
        if visible.get()
            && !t.settings.is_vista
            && let Some(tile) = Tile::new(
                e,
                t,
                pose,
                if roots.is_exempt(e) {
                    [0.; 3]
                } else {
                    origin.accumulated_offset
                },
            )
        {
            tiles.push(tile);
        }
    }
    tiles.sort_unstable_by(|a, b| {
        a.rect
            .min_z
            .total_cmp(&b.rect.min_z)
            .then(a.rect.min_x.total_cmp(&b.rect.min_x))
            .then(a.entity.cmp(&b.entity))
    });
    let topology = &mut *topology;
    topology.changed.clear();
    if topology.tiles != *tiles {
        topology.changed.extend(
            topology
                .tiles
                .iter()
                .filter(|old| !tiles.contains(old))
                .copied(),
        );
        topology.changed.extend(
            tiles
                .iter()
                .filter(|new| !topology.tiles.contains(new))
                .copied(),
        );
        topology.tiles.clone_from(&tiles);
    }
    stats.active_terrain_tiles = tiles.len();
    if !topology.changed.is_empty() {
        stats.stitched_apron_edges = tiles
            .iter()
            .enumerate()
            .map(|(i, a)| tiles[..i].iter().filter(|&&b| a.stitched(b)).count())
            .sum();
    }
    stats.active_vista_cutouts = 0;
    for (e, mut t, pose, visible) in &mut terrains {
        if !visible.get() || !t.settings.is_vista {
            continue;
        }
        let Some(vista) = Tile::new(
            e,
            &t,
            pose,
            if roots.is_exempt(e) {
                [0.; 3]
            } else {
                origin.accumulated_offset
            },
        ) else {
            continue;
        };
        let v = vista.rect;
        rects.clear();
        rects.extend(
            tiles
                .iter()
                .filter(|tile| vista.layers.intersects(tile.layers))
                .map(|tile| tile.rect)
                .filter(|r| {
                    r.min_x < v.max_x && r.max_x > v.min_x && r.min_z < v.max_z && r.max_z > v.min_z
                }),
        );
        let limit =
            TerrainSettings3d::MAX_CUTOUTS - usize::from(t.settings.vista_cutout_rect.is_some());
        if rects.len() > limit {
            compact(&mut rects);
        }
        if rects.len() > limit {
            return Err("resident terrain needs more than 16 disjoint vista cutouts".into());
        }
        if t.settings.vista_cutout_rects != *rects {
            t.settings.vista_cutout_rects.clone_from(&rects);
        }
        stats.active_vista_cutouts += t.settings.cutouts().count();
    }
    Ok(())
}

type TerrainQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, Terrain3d>,
        &'static GlobalTransform,
        Option<Ref<'static, BiomeScatter3d>>,
    ),
>;
struct Neighborhood<'a, 'w, 's> {
    tiles: &'a [Tile],
    query: &'a TerrainQuery<'w, 's>,
    layers: RenderLayers,
}
impl BiomeTerrainSampler3d for Neighborhood<'_, '_, '_> {
    fn sample_terrain(&self, point: [f64; 2]) -> Option<BiomeTerrainSample3d> {
        let tile = self
            .tiles
            .iter()
            .find(|t| t.layers == self.layers && t.rect.contains(point))?;
        let (_, terrain, _, _) = self.query.get(tile.entity).ok()?;
        let f = &terrain.heightfield;
        let x = (point[0] - tile.center[0]) / f64::from(tile.scale.x);
        let z = (point[1] - tile.center[2]) / f64::from(tile.scale.z);
        let col = ((point[0] - tile.rect.min_x) / tile.pitch[0]) as usize;
        let row = ((point[1] - tile.rect.min_z) / tile.pitch[1]) as usize;
        let index = row.min(f.rows() - 2) * (f.columns() - 1) + col.min(f.columns() - 2);
        if terrain
            .settings
            .holes
            .get(index / 8)
            .is_some_and(|b| b & (1 << (index % 8)) != 0)
        {
            return None;
        }
        let mut sample = f.sample_terrain([x, z])?;
        sample.ground_y = sample.ground_y * f64::from(tile.scale.y) + tile.center[1];
        sample.normal = (sample.normal / tile.scale).normalize_or_zero();
        Some(sample)
    }
}

#[derive(Default, Resource)]
struct ScatterState {
    batches: BTreeMap<Entity, Vec<Entity>>,
}

fn scatter(
    mut commands: Commands,
    terrains: TerrainQuery,
    mut state: ResMut<ScatterState>,
    mut topology: ResMut<Topology>,
    origin: Res<WorldOriginOffset3d>,
    water: Option<Res<HydrologyField3d>>,
) -> nara_ecs::SystemResult {
    let Topology { tiles, changed } = &mut *topology;
    for tile in tiles.iter() {
        if terrains.get(tile.entity)?.1.is_changed() {
            changed.push(*tile);
        }
    }
    state.batches.retain(|e, entities| {
        let active = terrains
            .get(*e)
            .is_ok_and(|(_, terrain, _, rules)| !terrain.settings.is_vista && rules.is_some())
            && tiles.iter().any(|t| t.entity == *e);
        if !active {
            for &e in entities.iter() {
                commands.entity(e).try_despawn();
            }
        }
        active
    });
    let dry = HydrologyField3d::default();
    let mut prepared = Vec::new();
    for tile in tiles.iter() {
        let (_, _, _, Some(rules)) = terrains.get(tile.entity)? else {
            continue;
        };
        // Only changes inside this solver's exclusion halo can alter this batch.
        if state.batches.contains_key(&tile.entity) && !rules.is_changed() {
            let radius = rules
                .species
                .iter()
                .map(|r| f64::from(r.min_spacing.max(r.cross_species_exclusion)))
                .fold(0., f64::max);
            let a = tile.rect;
            if !changed.iter().any(|t| {
                let b = t.rect;
                tile.layers == t.layers
                    && a.min_x - radius < b.max_x
                    && b.min_x - radius < a.max_x
                    && a.min_z - radius < b.max_z
                    && b.min_z - radius < a.max_z
            }) {
                continue;
            }
        }
        let sampler = Neighborhood {
            tiles,
            query: &terrains,
            layers: tile.layers,
        };
        let placements = rules.solve(tile.rect, &sampler, water.as_deref().unwrap_or(&dry))?;
        let mut batches = Vec::new();
        for species in &rules.species {
            let Some(mesh) = species.mesh else { continue };
            let hash = species.stable_hash();
            let rows: Vec<_> = placements
                .iter()
                .filter(|p| p.species_hash == hash)
                .map(|p| {
                    let local = Vec3::from_array(std::array::from_fn(|i| {
                        (p.position[i] - tile.center[i]) as f32
                    }));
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
                .collect();
            if rows.is_empty() {
                continue;
            }
            let mut batch = MultiMesh3d::new(mesh, MultiMesh3dInstances::new(rows)?)
                .with_layer_mask(tile.layers.0);
            batch.material = species.material.map(Into::into);
            batches.push(batch);
        }
        prepared.push((*tile, batches));
    }
    for (tile, batches) in prepared {
        let pose = Transform::from_translation(origin.world_f64_to_local(tile.center));
        let entities = batches
            .into_iter()
            .map(|batch| {
                commands
                    .spawn((batch, pose, GlobalTransform::from_transform(pose)))
                    .id()
            })
            .collect();
        if let Some(old) = state.batches.insert(tile.entity, entities) {
            for e in old {
                commands.entity(e).try_despawn();
            }
        }
    }
    Ok(())
}
