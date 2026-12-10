use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use bevy_ecs::{
    change_detection::{DetectChanges, Ref, Tick},
    prelude::{Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, Resource},
};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{AssetServer, AssetStates};
use nara_core::{AssetId, Mat3};

use crate::{
    SCENE_PLUGIN_ID, SceneInstanceId, SceneLoadProgress, SceneLoadState, SceneManager,
    ScenePreloadId, WorldOriginRebaseSet,
    runtime::SceneRetryStamp,
    spatial::{
        GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, StreamingSource3d, StreamingVolume3d,
        StreamingVolumeShape3d, WorldOriginOffset3d, WorldPartitionCell, WorldPartitionGrid,
        WorldPartitionGridSource,
    },
};

/// Streams additive scenes using the scene manager and absolute 3D world distances.
#[derive(Default)]
pub struct WorldPartitionPlugin;

impl Plugin for WorldPartitionPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.scene.world-partition"),
            PluginCategory::Runtime,
        )
        .requires_plugins(&[SCENE_PLUGIN_ID, SPATIAL_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<WorldPartitionGrid>()?
            .init_resource::<WorldPartitionState>()?
            .add_systems(
                CoreStage::PostUpdate,
                stream_chunks.after(WorldOriginRebaseSet),
            )?;
        Ok(())
    }
}

enum ChunkPhase {
    Preloading(ScenePreloadId),
    Activating(SceneInstanceId),
    Backoff {
        retry_at: u64,
        inputs: Option<SceneRetryStamp>,
    },
}

struct Chunk {
    phase: ChunkPhase,
    failures: u8,
}

impl Chunk {
    fn back_off(&mut self, frame: u64, inputs: Option<SceneRetryStamp>) {
        self.failures = self.failures.saturating_add(1);
        let delay = 2_u64 << self.failures.min(5);
        self.phase = ChunkPhase::Backoff {
            retry_at: frame.saturating_add(delay),
            inputs,
        };
    }
}

/// Runtime residency requests owned by the partition. Instances remain owned by `SceneManager`.
#[derive(Default, Resource)]
pub struct WorldPartitionState {
    chunks: BTreeMap<AssetId, Chunk>,
    pinned_volumes: BTreeSet<Entity>,
    frame: u64,
}

impl WorldPartitionState {
    #[must_use]
    pub fn instance(&self, scene: AssetId) -> Option<SceneInstanceId> {
        match self.chunks.get(&scene)?.phase {
            ChunkPhase::Activating(instance) => Some(instance),
            _ => None,
        }
    }

    #[must_use]
    pub fn preload_count(&self) -> usize {
        self.chunks
            .values()
            .filter(|chunk| matches!(chunk.phase, ChunkPhase::Preloading(_)))
            .count()
    }
}

#[derive(Clone, Copy)]
struct Demand {
    pinned: bool,
    priority: i32,
    distance2: f64,
}

impl Demand {
    fn order(self, other: Self) -> std::cmp::Ordering {
        other
            .pinned
            .cmp(&self.pinned)
            .then_with(|| other.priority.cmp(&self.priority))
            .then_with(|| self.distance2.total_cmp(&other.distance2))
    }
}

type GridInputs<'w, 's> = (
    Res<'w, WorldPartitionGrid>,
    Query<'w, 's, (Entity, Ref<'static, WorldPartitionGridSource>)>,
    Local<'s, Option<(Entity, Tick, WorldPartitionGrid)>>,
);

fn stream_chunks(
    (grid, authored, mut last_authored): GridInputs,
    origin: Res<WorldOriginOffset3d>,
    sources: Query<(&StreamingSource3d, &GlobalTransform3d)>,
    volumes: Query<(Entity, &StreamingVolume3d, &GlobalTransform3d)>,
    mut manager: ResMut<SceneManager>,
    mut state: ResMut<WorldPartitionState>,
    (server, asset_states): (Res<AssetServer>, Res<AssetStates>),
) {
    state.frame = state.frame.saturating_add(1);
    let frame = state.frame;
    let grid = if let Some((entity, source)) = authored.iter().min_by_key(|(id, _)| id.to_bits()) {
        let changed = source.last_changed();
        if last_authored
            .as_ref()
            .is_none_or(|(last, tick, _)| *last != entity || *tick != changed)
        {
            *last_authored = Some((entity, changed, WorldPartitionGrid::from(&*source)));
        }
        &last_authored.as_ref().expect("authored grid cached").2
    } else {
        *last_authored = None;
        &*grid
    };
    let sources: Vec<_> = sources
        .iter()
        .filter_map(|(source, pose)| {
            let local = pose.translation();
            local
                .is_finite()
                .then(|| (origin.local_to_world_f64(local), source.radius_override))
        })
        .collect();
    let mut desired = BTreeMap::<AssetId, Demand>::new();
    if grid.has_valid_distances() {
        let size = f64::from(grid.cell_size);
        let margin = f64::from(grid.unload_radius) - f64::from(grid.load_radius);
        for cell in &grid.cells {
            let retain = state.chunks.contains_key(&cell.scene);
            let (min, max) = cell_bounds(cell, size);
            for &(position, radius) in &sources {
                let radius = f64::from(
                    radius
                        .filter(|radius| radius.is_finite() && *radius >= 0.0)
                        .unwrap_or(grid.load_radius),
                );
                let radius = if retain { radius + margin } else { radius };
                let distance2 = distance_to_box2(position, min, max);
                if distance2 <= radius * radius {
                    let demand = Demand {
                        pinned: false,
                        priority: cell.priority,
                        distance2,
                    };
                    let best = desired.entry(cell.scene).or_insert(demand);
                    if demand.order(*best).is_lt() {
                        *best = demand;
                    }
                }
            }
        }
    }
    let mut pinned_volumes = BTreeSet::new();
    for (entity, volume, pose) in &volumes {
        if !pose.affine().is_finite() {
            continue;
        }
        let inverse = Mat3::from(pose.affine().matrix3).as_dmat3().inverse();
        let center = origin.local_to_world_f64(pose.translation());
        let margin = if state.pinned_volumes.contains(&entity) && volume.exit_margin.is_finite() {
            f64::from(volume.exit_margin.max(0.0))
        } else {
            0.0
        };
        let overlaps = inverse.is_finite()
            && sources.iter().any(|(position, _)| {
                let local = inverse.x_axis * (position[0] - center[0])
                    + inverse.y_axis * (position[1] - center[1])
                    + inverse.z_axis * (position[2] - center[2]);
                match volume.shape {
                    StreamingVolumeShape3d::Sphere { radius } => {
                        let radius = f64::from(radius);
                        radius.is_finite()
                            && radius >= 0.0
                            && local.length_squared() <= (radius + margin).powi(2)
                    }
                    StreamingVolumeShape3d::Box { bounds } => {
                        distance_to_box2(
                            local.to_array(),
                            bounds.min().to_array().map(f64::from),
                            bounds.max().to_array().map(f64::from),
                        ) <= margin * margin
                    }
                }
            });
        if overlaps {
            pinned_volumes.insert(entity);
            for &scene in &volume.scenes {
                desired.insert(
                    scene,
                    Demand {
                        pinned: true,
                        priority: 0,
                        distance2: 0.0,
                    },
                );
            }
        }
    }
    state.pinned_volumes = pinned_volumes;
    state.chunks.retain(|scene, chunk| {
        if !desired.contains_key(scene) {
            match chunk.phase {
                ChunkPhase::Preloading(preload) => {
                    manager.cancel_preload(preload);
                }
                ChunkPhase::Activating(instance) => manager.despawn_scene(instance),
                ChunkPhase::Backoff { .. } => {}
            }
            return false;
        }
        match chunk.phase {
            ChunkPhase::Preloading(preload) => match manager.preload_progress(preload) {
                Some(SceneLoadProgress::Failed(_)) => {
                    chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
                }
                Some(SceneLoadProgress::Stale) | None => {
                    manager.cancel_preload(preload);
                    return false;
                }
                _ => {}
            },
            ChunkPhase::Activating(instance) => match manager.state(instance) {
                Some(SceneLoadState::Failed(_)) => {
                    chunk.back_off(frame, manager.take_failed_activation_inputs(instance));
                }
                Some(SceneLoadState::Ready) => chunk.failures = 0,
                None => return false,
                _ => {}
            },
            ChunkPhase::Backoff { .. } => {}
        }
        true
    });

    let mut desired: Vec<_> = desired.into_iter().collect();
    desired.sort_unstable_by(|(a, lhs), (b, rhs)| lhs.order(*rhs).then_with(|| a.cmp(b)));
    let mut activation_budget = grid.max_activations_per_frame;
    for &(scene, _) in &desired {
        if activation_budget == 0 {
            break;
        }
        if let Some(chunk) = state.chunks.get_mut(&scene)
            && let ChunkPhase::Preloading(preload) = chunk.phase
            && manager.preload_progress(preload) == Some(&SceneLoadProgress::Ready)
        {
            activation_budget -= 1;
            if let Ok(instance) = manager.add_partition_scene(preload) {
                chunk.phase = ChunkPhase::Activating(instance);
            } else {
                chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
            }
        }
    }
    let mut preload_budget = grid
        .max_concurrent_preloads
        .saturating_sub(state.preload_count());
    for (scene, _) in desired {
        if preload_budget == 0 {
            break;
        }
        match state.chunks.entry(scene) {
            Entry::Vacant(entry) => {
                preload_budget -= 1;
                entry.insert(Chunk {
                    phase: ChunkPhase::Preloading(manager.preload_scene(scene)),
                    failures: 0,
                });
            }
            Entry::Occupied(mut entry) => {
                if let ChunkPhase::Backoff { retry_at, inputs } = &entry.get().phase {
                    let changed = inputs
                        .as_ref()
                        .is_some_and(|inputs| inputs.changed(&server, &asset_states));
                    if changed || frame >= *retry_at {
                        preload_budget -= 1;
                        let chunk = entry.get_mut();
                        if changed {
                            chunk.failures = 0;
                        }
                        chunk.phase = ChunkPhase::Preloading(manager.preload_scene(scene));
                    }
                }
            }
        }
    }
}

fn cell_bounds(cell: &WorldPartitionCell, size: f64) -> ([f64; 3], [f64; 3]) {
    cell.bounds.map_or_else(
        || {
            let min = cell.coord.map(|coord| f64::from(coord) * size);
            (min, min.map(|origin| origin + size))
        },
        |bounds| (bounds.min(), bounds.max()),
    )
}

fn distance_to_box2(point: [f64; 3], min: [f64; 3], max: [f64; 3]) -> f64 {
    (0..3)
        .map(|i| (min[i] - point[i]).max(point[i] - max[i]).max(0.0).powi(2))
        .sum()
}
