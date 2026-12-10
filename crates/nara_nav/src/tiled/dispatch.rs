use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use glam::Vec3Swizzles;
use nara_app::{
    App, FrameIntent, FrameIntentSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, Resource, With};
use nara_scene::spatial::Transform3d;

use crate::{
    Nav3dPlugin, NavMeshQuery, NavObstacle3d,
    steering::pose::{PoseCache, PoseQuery},
};

use super::{
    DirtyNavTiles, NavMeshTile3d, NavTileBounds, NavTileCoord, NavTileError, TiledNavMesh3d,
    obstacle::{NavTileObstacle, ObstacleTracking},
};

/// Immutable input to a single tile bake. XZ bounds describe the published tile interior.
#[derive(Clone, Debug)]
pub struct NavTileBakeRequest {
    pub bounds: NavTileBounds,
    pub border_margin: f32,
    pub obstacles: Vec<NavTileObstacle>,
    pub generation: u64,
}

impl NavTileBakeRequest {
    /// Source and obstacle bounds, including the margin on each side of the tile.
    #[must_use]
    pub fn expanded_bounds(&self) -> NavTileBounds {
        self.bounds.expanded(self.border_margin)
    }
}

/// A per-tile baker with shared static geometry. Return `Ok(None)` to publish an empty tile.
pub trait NavTileBaker: Send + Sync + 'static {
    fn bake(
        &self,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError>;
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavTileBakeError {
    #[error("navigation tile bake failed: {0}")]
    Failed(String),
    #[error("navigation tile baker panicked")]
    Panicked,
    #[error(transparent)]
    Tile(#[from] NavTileError),
    #[cfg(feature = "nav-bake")]
    #[error(transparent)]
    Recast(#[from] crate::bake::NavBakeError),
}

/// Re-bake counters updated once per frame. The last failure is retained for diagnostics.
#[derive(Debug, Default, Resource)]
pub struct TiledNavMeshStats {
    pub active_tiles: usize,
    pub dirty_queue_len: usize,
    pub in_flight_bakes: usize,
    pub completed_swaps: u64,
    pub discarded_stale_bakes: u64,
    pub failed_bakes: u64,
    /// The coordinate, requested generation and error of the last failed bake.
    pub last_failure: Option<(NavTileCoord, u64, NavTileBakeError)>,
}

/// Optional world-space priority point. Only XZ is used. Equal priorities retain FIFO order.
#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct NavTileBakeFocus(pub Option<Vec3>);

/// Installs tiled navigation and one bounded bake pass per frame, including exact fixed-step
/// frames. Insert a [`TiledNavMesh3d`] for a custom grid and call [`Self::with_baker`] to re-bake.
#[derive(Clone)]
pub struct TiledNavMesh3dPlugin {
    pub max_concurrent_bakes: usize,
    pub max_dispatches_per_frame: usize,
    /// Runs each dispatched bake inline. Wasm always uses this mode.
    pub deterministic: bool,
    /// Absolute world-affine tolerance for transform changes, in scene units or matrix entries.
    pub obstacle_change_epsilon: f32,
    baker: Option<Arc<dyn NavTileBaker>>,
}

impl Default for TiledNavMesh3dPlugin {
    fn default() -> Self {
        Self {
            max_concurrent_bakes: 2,
            max_dispatches_per_frame: 2,
            deterministic: false,
            obstacle_change_epsilon: 0.001,
            baker: None,
        }
    }
}

impl TiledNavMesh3dPlugin {
    #[must_use]
    pub fn with_baker(mut self, baker: impl NavTileBaker) -> Self {
        self.baker = Some(Arc::new(baker));
        self
    }

    #[must_use]
    pub fn with_limits(
        mut self,
        max_concurrent_bakes: usize,
        max_dispatches_per_frame: usize,
    ) -> Self {
        self.max_concurrent_bakes = max_concurrent_bakes;
        self.max_dispatches_per_frame = max_dispatches_per_frame;
        self
    }

    #[must_use]
    pub fn with_deterministic_bakes(mut self, deterministic: bool) -> Self {
        self.deterministic = deterministic;
        self
    }
}

impl Plugin for TiledNavMesh3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.nav.tiled.3d"), PluginCategory::Runtime);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_required_components::<NavObstacle3d, Transform3d>(
            TiledNavMesh3dPlugin::declaration().id,
        )?;
        app.init_resource::<TiledNavMesh3d>()?
            .init_resource::<NavMeshQuery>()?
            .init_resource::<DirtyNavTiles>()?
            .init_resource::<TiledNavMeshStats>()?
            .init_resource::<NavTileBakeFocus>()?
            .insert_resource(BakeSettings(self.clone()))?
            .add_systems(FrameIntent, dispatch_bakes.after(FrameIntentSet::Collect))?;
        if !app.has_plugin(Nav3dPlugin::declaration().id) {
            crate::install_steering(app)?;
        }
        Ok(())
    }
}

#[derive(Resource)]
struct BakeSettings(TiledNavMesh3dPlugin);

#[derive(Default)]
struct BakeState {
    grid: Option<Arc<()>>,
    tracking: ObstacleTracking,
    poses: PoseCache,
    #[cfg(not(target_arch = "wasm32"))]
    in_flight: Vec<(BakeStamp, nara_app::tasks::Task<BakeResult>)>,
}

type BakeResult = Result<Option<NavMeshTile3d>, NavTileBakeError>;

struct BakeStamp {
    grid: Arc<()>,
    coord: NavTileCoord,
    generation: u64,
    base_generation: u64,
    footprints: Vec<NavTileBounds>,
}

#[derive(nara_ecs::SystemParam)]
struct BakeResources<'w> {
    grid: ResMut<'w, TiledNavMesh3d>,
    dirty: ResMut<'w, DirtyNavTiles>,
    stats: ResMut<'w, TiledNavMeshStats>,
    settings: Res<'w, BakeSettings>,
    focus: Res<'w, NavTileBakeFocus>,
}

fn dispatch_bakes(
    resources: BakeResources<'_>,
    mut state: Local<BakeState>,
    obstacles: Query<(Entity, &NavObstacle3d), With<Transform3d>>,
    poses: PoseQuery<'_, '_>,
) {
    let BakeResources {
        mut grid,
        mut dirty,
        mut stats,
        settings,
        focus,
    } = resources;
    let settings = &settings.0;
    let state = &mut *state;
    if !state
        .grid
        .as_ref()
        .is_some_and(|identity| Arc::ptr_eq(identity, &grid.identity))
    {
        state.grid = Some(Arc::clone(&grid.identity));
        state.tracking = ObstacleTracking::default();
    }
    state.poses.clear();
    let obstacles = obstacles.iter().filter_map(|(entity, obstacle)| {
        let pose = state.poses.resolve(entity, &poses)?;
        NavTileObstacle::new(entity, *obstacle, pose.affine)
    });
    state.tracking.update(
        &grid,
        &mut dirty,
        settings.obstacle_change_epsilon.max(0.0),
        obstacles,
    );

    // A failed bake joins the queue for the next frame, including failures from polled tasks.
    let dispatch_before = dirty.next_sequence();
    #[cfg(not(target_arch = "wasm32"))]
    state.in_flight.retain_mut(|(stamp, task)| {
        let Some(result) = nara_app::tasks::block_on(nara_app::tasks::poll_once(task)) else {
            return true;
        };
        publish_bake(&mut grid, &mut dirty, &mut stats, stamp, result);
        false
    });

    if let Some(baker) = &settings.baker {
        let slots = settings
            .max_concurrent_bakes
            .saturating_sub(in_flight(state));
        for _ in 0..slots.min(settings.max_dispatches_per_frame) {
            let Some(coord) = next_tile(&grid, &dirty, *focus, dispatch_before) else {
                break;
            };
            let base_generation = grid.revision_at(coord);
            let (generation, footprints) = dirty.dispatch(coord, base_generation);
            let mut stamp = BakeStamp {
                grid: Arc::clone(&grid.identity),
                coord,
                generation,
                base_generation,
                footprints,
            };
            let Some(bounds) = grid.config.tile_bounds(coord) else {
                publish_bake(
                    &mut grid,
                    &mut dirty,
                    &mut stats,
                    &mut stamp,
                    Err(NavTileError::InvalidBounds(coord).into()),
                );
                continue;
            };
            let expanded = bounds.expanded(grid.config.tile_border);
            let request = NavTileBakeRequest {
                bounds,
                border_margin: grid.config.tile_border,
                obstacles: state
                    .tracking
                    .active
                    .values()
                    .copied()
                    .filter(|obstacle| {
                        expanded.min.cmple(obstacle.max.xz()).all()
                            && obstacle.min.xz().cmple(expanded.max).all()
                    })
                    .collect(),
                generation,
            };
            #[cfg(not(target_arch = "wasm32"))]
            if !settings.deterministic {
                let baker = Arc::clone(baker);
                let task = nara_app::tasks::io_pool()
                    .spawn(async move { run_bake(&*baker, coord, request) });
                state.in_flight.push((stamp, task));
                continue;
            }
            let result = run_bake(&**baker, coord, request);
            publish_bake(&mut grid, &mut dirty, &mut stats, &mut stamp, result);
        }
    }
    stats.active_tiles = grid.tile_count();
    stats.dirty_queue_len = dirty.queued();
    stats.in_flight_bakes = in_flight(state);
}

fn in_flight(state: &BakeState) -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        state.in_flight.len()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = state;
        0
    }
}

fn next_tile(
    grid: &TiledNavMesh3d,
    dirty: &DirtyNavTiles,
    focus: NavTileBakeFocus,
    dispatch_before: u64,
) -> Option<NavTileCoord> {
    let focus = focus
        .0
        .filter(|point| point.is_finite())
        .map(|point| point.as_dvec3().xz());
    let distance = |coord| {
        focus
            .and_then(|point| {
                let bounds = grid.config.tile_bounds(coord)?;
                let center = bounds.min.as_dvec2().midpoint(bounds.max.as_dvec2());
                Some(center.distance_squared(point))
            })
            .unwrap_or(0.0)
    };
    dirty
        .pending
        .iter()
        .filter(|(_, entry)| entry.sequence < dispatch_before)
        .map(|(&coord, entry)| (distance(coord), entry.sequence, coord))
        .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)))
        .map(|(_, _, coord)| coord)
}

fn run_bake(
    baker: &dyn NavTileBaker,
    coord: NavTileCoord,
    request: NavTileBakeRequest,
) -> BakeResult {
    catch_unwind(AssertUnwindSafe(|| baker.bake(coord, request)))
        .unwrap_or(Err(NavTileBakeError::Panicked))
}

fn publish_bake(
    grid: &mut TiledNavMesh3d,
    dirty: &mut DirtyNavTiles,
    stats: &mut TiledNavMeshStats,
    stamp: &mut BakeStamp,
    result: BakeResult,
) {
    let BakeStamp {
        coord,
        generation,
        base_generation,
        grid: ref identity,
        ..
    } = *stamp;
    if !Arc::ptr_eq(identity, &grid.identity)
        || dirty.desired_generation(coord) != Some(generation)
        || grid.revision_at(coord) != base_generation
    {
        stats.discarded_stale_bakes += 1;
        return;
    }
    match result.and_then(|tile| grid.publish(coord, tile, generation).map_err(Into::into)) {
        Ok(_) => stats.completed_swaps += 1,
        Err(error) => {
            stats.failed_bakes += 1;
            stats.last_failure = Some((coord, generation, error));
            dirty.retry(coord, generation, std::mem::take(&mut stamp.footprints));
        }
    }
}
