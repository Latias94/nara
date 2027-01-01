//! Scene-owned procedural terrain and vegetation, published at partition handoff.
use crate::{
    BiomeScatter3d, BiomeTerrainSample3d, HydrologyField3d, Terrain3d, TerrainSettings3d,
    WorldRectXz3d,
};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_core::{Affine3A, AssetId, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{
    Commands, DetectChanges, Entity, IntoScheduleConfigs, Local, Query, Ref, Res, ResMut, Resource,
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    BiomeTerrainSampler3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
    TerrainMaterialSplat3d,
};
use nara_scene::{
    SceneActivationKey, SceneManager, WorldPartitionState,
    partition::{PartitionActivationLedger, PartitionAttemptToken, PartitionCommitOutcome},
    spatial::{
        GlobalTransform, InheritedVisibility, OriginExempt, SpatialConsumerSet, SpatialRoots,
        SpatialTaskSet, Transform, WorldOriginOffset3d,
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
    /// Disjoint pairs conservatively combined this frame to fit the GPU limit.
    pub approximated_vista_cutouts: usize,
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
    mounted: bool,
    entity: Option<Entity>,
    proxy: bool,
    seen: bool,
}
#[derive(Default, Resource)]
pub struct WorldStreamingRuntime {
    ledger: PartitionActivationLedger<()>,
    visits: BTreeMap<SceneActivationKey, Visit>,
}
impl WorldStreamingRuntime {
    /// The current layer and optional procedural terrain entity for an absolute cell.
    pub fn mounted(&self, coord: [i32; 3]) -> Option<(SceneActivationKey, Option<Entity>)> {
        self.ledger
            .published(coord)
            .map(|(key, ())| (key, self.visits[&key].entity))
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
    stats.pending_chunks = 0;
    if let (Some(partition), Some(manager)) = (partition, manager) {
        stats.pending_chunks = partition.pending_chunks(&manager);
        let Ok(snapshot) = partition.residency_snapshot(&manager) else {
            return;
        };
        state.ledger.reconcile_snapshot(&snapshot);
        state.admit(
            partition.streaming_visits(&manager),
            |scene| partition.streaming_bounds(scene),
            |key| {
                catalog.0.get(&key.region.scene).map(|chunk| {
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
                })
            },
        );
    }
    state.finish_frame(&mut stats, |e| {
        commands.entity(e).try_despawn();
    });
}

impl WorldStreamingRuntime {
    fn admit(
        &mut self,
        current: impl Iterator<Item = (SceneActivationKey, bool, bool)>,
        bounds: impl Fn(AssetId) -> Option<nara_scene::WorldPartitionBounds3d>,
        mut spawn: impl FnMut(SceneActivationKey) -> Option<Entity>,
    ) {
        // Only ready layers are admitted by the snapshot. Register competing
        // attempts before spawning so only the winning ticket can publish.
        for (key, ready, proxy) in current {
            if let Some(visit) = self.visits.get_mut(&key) {
                visit.seen = true;
            } else if ready && let Some(bounds) = bounds(key.region.scene) {
                self.visits.insert(
                    key,
                    Visit {
                        ticket: Some(self.ledger.begin_prepare(key, key.region.coord(), bounds)),
                        proxy,
                        seen: true,
                        mounted: false,
                        entity: None,
                    },
                );
            }
        }
        for (&key, visit) in &mut self.visits {
            if let Some(ticket) = visit.ticket.take()
                && let PartitionCommitOutcome::Published { .. } =
                    self.ledger.commit_ready(ticket, ())
            {
                visit.mounted = true;
                visit.entity = spawn(key);
            }
        }
    }

    fn finish_frame(
        &mut self,
        stats: &mut WorldStreamingDiagnostics,
        mut despawn: impl FnMut(Entity),
    ) {
        let Self { ledger, visits } = self;
        stats.mounted_chunks = 0;
        stats.hlod_active_chunks = 0;
        visits.retain(|&key, visit| {
            if visit.mounted
                && (!visit.seen
                    || ledger
                        .published(key.region.coord())
                        .is_none_or(|(current, _)| current != key))
            {
                visit.mounted = false;
                stats.retired_chunks += 1;
                ledger.retire_activation(key);
                if let Some(e) = visit.entity.take() {
                    despawn(e);
                }
            } else if visit.mounted {
                stats.mounted_chunks += 1;
                stats.hlod_active_chunks += usize::from(visit.proxy);
            }
            std::mem::take(&mut visit.seen)
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Tile {
    entity: Entity,
    rect: WorldRectXz3d,
    center: [f64; 3],
    scale: Vec3,
    layers: RenderLayers,
    pitch: [f64; 2],
    exempt: bool,
}
impl Tile {
    fn new(
        entity: Entity,
        terrain: &Terrain3d,
        pose: &GlobalTransform,
        origin: [f64; 3],
        exempt: bool,
        poses: &mut BTreeMap<Entity, TilePose>,
    ) -> Option<Self> {
        let m = pose.affine().matrix3;
        let scale = Vec3::new(m.x_axis.x, m.y_axis.y, m.z_axis.z);
        if !scale.is_finite()
            || scale.min_element() <= 0.
            || m.x_axis.y != 0.
            || m.x_axis.z != 0.
            || m.y_axis.x != 0.
            || m.y_axis.z != 0.
            || m.z_axis.x != 0.
            || m.z_axis.y != 0.
        {
            return None;
        }
        let offset = if exempt { [0.; 3] } else { origin };
        let local = pose.translation().to_array();
        if !local.iter().all(|v| v.is_finite()) {
            return None;
        }
        let previous = poses.get(&entity);
        let center = std::array::from_fn(|i| {
            if let Some(old) = previous
                && old.exempt == exempt
                && (f64::from(old.local[i]) + (old.offset[i] - offset[i])) as f32 == local[i]
            {
                old.center[i]
            } else {
                offset[i] + f64::from(local[i])
            }
        });
        poses.insert(
            entity,
            TilePose {
                offset,
                local,
                center,
                exempt,
            },
        );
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
            exempt,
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

fn union(a: WorldRectXz3d, b: WorldRectXz3d) -> WorldRectXz3d {
    WorldRectXz3d {
        min_x: a.min_x.min(b.min_x),
        max_x: a.max_x.max(b.max_x),
        min_z: a.min_z.min(b.min_z),
        max_z: a.max_z.max(b.max_z),
    }
}

// Preserve missing corners until exact merges have been exhausted. Only then
// accept extra uncovered area, choosing the least costly pair each time.
fn compact(rects: &mut Vec<WorldRectXz3d>, eps: f64, limit: usize) -> usize {
    let eq = |x: f64, y: f64| (x - y).abs() <= eps;
    let area = |r: WorldRectXz3d| (r.max_x - r.min_x) * (r.max_z - r.min_z);
    let mut approximated = 0;
    loop {
        let mut best = None;
        let mut cost = f64::INFINITY;
        'pairs: for (i, &a) in rects.iter().enumerate() {
            for (j, &b) in rects.iter().enumerate().skip(i + 1) {
                if (eq(a.min_x, b.min_x)
                    && eq(a.max_x, b.max_x)
                    && a.min_z <= b.max_z + eps
                    && b.min_z <= a.max_z + eps)
                    || (eq(a.min_z, b.min_z)
                        && eq(a.max_z, b.max_z)
                        && a.min_x <= b.max_x + eps
                        && b.min_x <= a.max_x + eps)
                {
                    best = Some((i, j, false));
                    break 'pairs;
                }
                if rects.len() > limit {
                    let overlap = (a.max_x.min(b.max_x) - a.min_x.max(b.min_x)).max(0.)
                        * (a.max_z.min(b.max_z) - a.min_z.max(b.min_z)).max(0.);
                    let extra = area(union(a, b)) - area(a) - area(b) + overlap;
                    if extra < cost {
                        cost = extra;
                        best = Some((i, j, true));
                    }
                }
            }
        }
        let Some((i, j, lossy)) = best else { break };
        approximated += usize::from(lossy);
        rects[i] = union(rects[i], rects.remove(j));
    }
    approximated
}

struct TilePose {
    offset: [f64; 3],
    local: [f32; 3],
    center: [f64; 3],
    exempt: bool,
}

#[derive(Resource, Default)]
struct Topology {
    poses: BTreeMap<Entity, TilePose>,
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
) {
    tiles.clear();
    topology.poses.retain(|e, _| terrains.contains(*e));
    for (e, t, pose, visible) in terrains.iter() {
        if visible.get()
            && !t.settings.is_vista
            && let Some(tile) = Tile::new(
                e,
                t,
                pose,
                origin.accumulated_offset,
                roots.is_exempt(e),
                &mut topology.poses,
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
    stats.approximated_vista_cutouts = 0;
    for (e, mut t, pose, visible) in &mut terrains {
        if !visible.get() || !t.settings.is_vista {
            continue;
        }
        let Some(vista) = Tile::new(
            e,
            &t,
            pose,
            origin.accumulated_offset,
            roots.is_exempt(e),
            &mut topology.poses,
        ) else {
            continue;
        };
        let v = vista.rect;
        rects.clear();
        let mut eps = f64::INFINITY;
        for tile in tiles.iter().filter(|t| vista.layers.intersects(t.layers)) {
            let r = tile.rect;
            if r.min_x < v.max_x && r.max_x > v.min_x && r.min_z < v.max_z && r.max_z > v.min_z {
                eps = eps.min(tile.pitch[0].max(tile.pitch[1]).max(1e-6) * 1e-3);
                rects.push(r);
            }
        }
        let limit =
            TerrainSettings3d::MAX_CUTOUTS - usize::from(t.settings.vista_cutout_rect.is_some());
        stats.approximated_vista_cutouts += compact(&mut rects, eps, limit);
        if t.settings.vista_cutout_rects != *rects {
            t.settings.vista_cutout_rects.clone_from(&rects);
        }
        stats.active_vista_cutouts += t.settings.cutouts().count();
    }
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
        if terrain.settings.valid_holes(f.rows(), f.columns())
            && terrain
                .settings
                .holes
                .get(index / 8)
                .is_some_and(|b| b & (1 << (index % 8)) != 0)
        {
            return None;
        }
        let mut sample = f.sample_terrain([x, z])?;
        if let Some(grid) = &terrain.settings.material_splat {
            if !grid.has_valid_dimensions() {
                return None;
            }
            sample.splat = palette_weights(
                grid,
                Vec2::new(x as f32, z as f32) / f.size() + Vec2::splat(0.5),
            );
        }
        sample.ground_y = sample.ground_y * f64::from(tile.scale.y) + tile.center[1];
        sample.normal = (sample.normal / tile.scale).normalize_or_zero();
        Some(sample)
    }
}

// The species schema addresses the first four palette layers. Normalize against all layers.
fn palette_weights(grid: &TerrainMaterialSplat3d, uv: Vec2) -> Vec4 {
    let last = [grid.columns - 1, grid.rows - 1];
    let p = uv.clamp(Vec2::ZERO, Vec2::ONE) * Vec2::from_array(last.map(|n| n as f32));
    let [x, z] = p.to_array().map(|n| n as u32);
    let sample = |x: u32, z: u32| {
        let offset = ((z.min(last[1]) * grid.columns + x.min(last[0])) * 2) as usize;
        let indices = grid.texels.0[offset].to_le_bytes();
        let weights = grid.texels.0[offset + 1].to_le_bytes().map(f32::from);
        let sum: f32 = weights.iter().sum();
        if sum == 0. {
            return Vec4::X;
        }
        let mut result = Vec4::ZERO;
        for (index, weight) in indices.into_iter().zip(weights) {
            if index < 4 {
                result[index as usize] += weight / sum;
            }
        }
        result
    };
    let row = |z| sample(x, z).lerp(sample(x + 1, z), p.x.fract());
    row(z).lerp(row(z + 1), p.y.fract())
}

#[derive(Default, Resource)]
struct ScatterState {
    water_tick: Option<nara_ecs::bevy_ecs::change_detection::Tick>,
    batches: BTreeMap<Entity, Vec<Entity>>,
}

fn scatter(
    mut commands: Commands,
    terrains: TerrainQuery,
    mut state: ResMut<ScatterState>,
    mut topology: ResMut<Topology>,
    origin: Res<WorldOriginOffset3d>,
    water: Option<Res<HydrologyField3d>>,
    existing: Query<&MultiMesh3d>,
) -> nara_ecs::SystemResult {
    let tick = water.as_ref().map(|w| w.last_changed());
    let water_changed = state.water_tick != tick;
    let Topology { tiles, changed, .. } = &mut *topology;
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
        let water_sensitive = water_changed
            && rules.species.iter().any(|r| {
                r.bank_distance.is_some() || r.inside_water.is_some() || r.submersion.is_some()
            });
        let mut water_only = false;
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
                if !water_sensitive {
                    continue;
                }
                water_only = true;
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
            batch.displacement_margin = (species.wind.sway + species.wind.flutter).max(0.0);
            let [middle, far, terminal] = species.lod_distances.unwrap_or([32., 64., 128.]);
            for (mesh, material, min_distance) in [
                (species.lod1, None, middle),
                (species.lod2, None, far),
                (species.impostor, species.impostor_material, terminal),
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
                batch.lod_transition_width = species.lod_transition_width.unwrap_or_else(|| {
                    batch
                        .lods
                        .windows(2)
                        .map(|pair| pair[1].min_distance - pair[0].min_distance)
                        .fold(4., f32::min)
                });
            }
            batches.push(batch);
        }
        if water_only
            && let Some(previous) = state.batches.get(&tile.entity)
            && previous.len() == batches.len()
            && previous
                .iter()
                .zip(&batches)
                .all(|(&e, b)| existing.get(e).is_ok_and(|old| old == b))
        {
            continue;
        }
        prepared.push((*tile, batches));
    }
    for (tile, batches) in prepared {
        let pose = Transform::from_translation(if tile.exempt {
            Vec3::from_array(tile.center.map(|v| v as f32))
        } else {
            origin.world_f64_to_local(tile.center)
        });
        let entities = batches
            .into_iter()
            .map(|batch| {
                let mut entity =
                    commands.spawn((batch, pose, GlobalTransform::from_transform(pose)));
                if tile.exempt {
                    entity.insert(OriginExempt);
                }
                entity.id()
            })
            .collect();
        if let Some(old) = state.batches.insert(tile.entity, entities) {
            for e in old {
                commands.entity(e).try_despawn();
            }
        }
    }
    state.water_tick = tick;
    Ok(())
}

#[test]
fn rejected_and_displaced_visits_never_respawn_or_inflate_retirements() {
    use nara_scene::{
        RegionId, SceneInstanceId, WorldPartitionBounds3d, WorldPartitionCell,
        partition::PartitionResidencySnapshot,
    };
    let keys = [1, 2, 3].map(|b| {
        SceneActivationKey::new(
            RegionId::new(AssetId::try_from_bytes([b; 16]).unwrap(), [0; 3]),
            SceneInstanceId::from_raw(b.into()),
            1,
        )
    });
    let bounds = WorldPartitionBounds3d::new([0.; 3], [10.; 3]).unwrap();
    let mut runtime = WorldStreamingRuntime::default();
    let mut stats = WorldStreamingDiagnostics::default();
    let mut world = nara_ecs::World::new();
    let (mut spawned, mut removed) = (0, 0);
    for (count, expected) in [(2, (1, 0, 0)), (3, (2, 1, 1)), (0, (2, 2, 2))] {
        let snapshot = PartitionResidencySnapshot::from_cells(
            10.,
            keys[..count].iter().map(|&key| {
                (
                    WorldPartitionCell {
                        scene: key.region.scene,
                        coord: [0; 3],
                        hlod_scene: None,
                        bounds: Some(bounds),
                        priority: 0,
                    },
                    Some(key),
                    false,
                )
            }),
        )
        .unwrap();
        for _ in 0..20 {
            runtime.ledger.reconcile_snapshot(&snapshot);
            runtime.admit(
                keys[..count].iter().map(|&k| (k, true, false)),
                |_| Some(bounds),
                |_| {
                    spawned += 1;
                    Some(world.spawn_empty().id())
                },
            );
            runtime.finish_frame(&mut stats, |e| {
                removed += 1;
                world.despawn(e);
            });
            assert_eq!((spawned, removed, stats.retired_chunks), expected);
            assert_eq!(runtime.visits.len(), count);
            assert_eq!(stats.mounted_chunks, usize::from(count > 0));
        }
    }
}

#[test]
fn rounded_rebase_preserves_tile_identity_but_real_motion_changes_it() {
    let entity = nara_ecs::World::new().spawn_empty().id();
    let mut poses = BTreeMap::new();
    let terrain =
        Terrain3d::new(crate::Heightfield3dAsset::flat(3, 3, Vec2::splat(10.), 0.).unwrap());
    let mut locate = |x: f32, offset: f64| {
        Tile::new(
            entity,
            &terrain,
            &GlobalTransform::from_transform(Transform::from_xyz(x, 0., 0.)),
            [offset, 0., 0.],
            false,
            &mut poses,
        )
        .unwrap()
    };
    let before = locate(0.1, 0.);
    let after = locate(0.1 - 16384., 16384.);
    assert!(before == after);
    assert_ne!(before.center, locate(0.11 - 16384., 16384.).center);
}
