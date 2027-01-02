use std::{
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use glam::{DVec3, Vec3Swizzles};
use nara_app::{
    App, CoreStage, FixedTime, FrameIntent, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_core::Vec3;
use nara_ecs::{
    Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, With,
    bevy_ecs::system::{ParamBuilder, SystemParamBuilder},
};
use nara_scene::{EntityIdentity, EntityOrderKey, spatial::Transform};

use crate::{
    Nav3dPlugin, Nav3dUpdateSet, NavMesh3dQuery, NavObstacle3d, SolveNavigation, origin,
    pose::{PoseCache, PoseQuery, pose_query_builder},
};

use super::{
    NavMeshTile3d, NavTileBounds, NavTileCoord, NavTileError, TiledNavMesh3d,
    obstacle::{NavTileObstacle, SourceObstacle},
    queue::PendingTile,
};

/// Immutable input to a single tile bake. Bounds and obstacles use the baker's original
/// coordinate frame so static source geometry and in-flight jobs survive origin changes.
#[derive(Clone, Debug)]
pub struct NavTileBakeRequest {
    /// Source grid including the effective backend margin.
    pub grid: super::NavTileConfig,
    pub coord: NavTileCoord,
    pub bounds: NavTileBounds,
    pub border_margin: f32,
    pub obstacles: Vec<NavTileObstacle>,
    pub generation: u64,
}

impl NavTileBakeRequest {
    /// Source and obstacle bounds, including the margin on each side of the tile.
    #[must_use]
    pub fn expanded_bounds(&self) -> NavTileBounds {
        let (min, max) = self.grid.bake_bounds(self.coord);
        super::grid::outward_bounds(min, max)
    }
}

/// A per-tile baker with shared static geometry. Return `Ok(None)` to publish an empty tile.
/// For deterministic fixed steps, the same geometry and request must produce the same result.
pub trait NavTileBaker: Send + Sync + 'static {
    fn bake(
        &self,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError>;

    /// Dispatch has already admitted the grid margin and selected obstacles.
    /// Use that exact margin even if subtracting rounded world coordinates would
    /// produce a slightly different tile size. Standalone callers use bake.
    fn bake_prepared(
        &self,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        self.bake(coord, request)
    }

    /// Optionally bind immutable backend data to this source grid once. Bakers
    /// without an index can use the grid carried by each request directly.
    fn for_grid(&self, _grid: super::NavTileConfig) -> Option<Arc<dyn NavTileBaker>> {
        None
    }

    /// Minimum source and obstacle halo in world units for this tile spacing.
    /// Implementations must return a finite nonnegative value.
    fn minimum_border(&self, _tile_size: f32) -> f32 {
        0.
    }

    /// Bakers with a fixed source envelope can reject an insufficient authored
    /// margin instead of widening it. Dispatch preserves the typed diagnostic.
    fn border_error(&self, _authored: f32) -> Option<NavTileBakeError> {
        None
    }

    /// Clearance above a surface that pending obstacles can block before a bake publishes.
    fn obstacle_clearance_height(&self) -> f32 {
        0.0
    }

    /// A stable digest of the immutable geometry and settings used by this baker, if available.
    fn fingerprint(&self) -> Option<[u8; 32]> {
        None
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavTileBakeError {
    /// The current request cannot be rebuilt. A subsequent edit can submit a new request.
    #[error("navigation tile bake failed: {0}")]
    Failed(String),
    /// A transient error. Dispatch retries the request with bounded exponential backoff.
    #[error("navigation tile bake can be retried: {0}")]
    Retryable(String),
    #[error("navigation tile baker panicked")]
    Panicked,
    #[error(transparent)]
    Tile(#[from] NavTileError),
    /// A terminal error from a bake implementation, with its typed diagnostic as the source.
    #[error("{0}")]
    Baker(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Re-bake counters updated after dispatch. The last failure is retained for diagnostics.
/// These counters include work repeated during resimulation.
#[derive(Debug, Default, Resource)]
pub struct TiledNavMeshStats {
    pub active_tiles: usize,
    pub dirty_queue_len: usize,
    pub in_flight_bakes: usize,
    /// Completed producer swaps, including those awaiting the fixed publication barrier.
    pub completed_swaps: u64,
    pub discarded_stale_bakes: u64,
    pub failed_bakes: u64,
    /// The coordinate, requested generation and error of the last failed bake.
    pub last_failure: Option<(NavTileCoord, u64, NavTileBakeError)>,
}

/// Optional world-space priority point. Only XZ is used. Equal priorities retain FIFO order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Resource)]
pub struct NavTileBakeFocus(pub Option<Vec3>);

/// Tile bake limits and obstacle tracking settings, read on every dispatch pass.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct TiledNavMeshBakeSettings {
    /// Maximum number of in-flight bakes.
    pub max_concurrent_bakes: usize,
    /// Maximum jobs per display frame, or per fixed tick in deterministic mode.
    pub max_dispatches_per_frame: usize,
    /// Dispatches and publishes inline once per fixed tick. Wasm always bakes inline.
    pub deterministic: bool,
    /// Maximum world-space obstacle displacement to coalesce, in scene units.
    pub obstacle_change_epsilon: f32,
}

impl Default for TiledNavMeshBakeSettings {
    fn default() -> Self {
        Self {
            max_concurrent_bakes: 2,
            max_dispatches_per_frame: 2,
            deterministic: false,
            obstacle_change_epsilon: 0.001,
        }
    }
}

/// Installs tiled navigation and bounded bake passes. Deterministic bakes run on fixed ticks.
/// Each installed [`TiledNavMesh3d`] carries its own bake source. The plugin's settings
/// seed [`TiledNavMeshBakeSettings`] when the app has not already supplied the resource.
#[derive(Clone)]
pub struct TiledNavMesh3dPlugin {
    pub max_concurrent_bakes: usize,
    pub max_dispatches_per_frame: usize,
    /// Dispatches and publishes inline once per fixed tick. Wasm always bakes inline.
    pub deterministic: bool,
    /// Maximum world-space obstacle displacement to coalesce, in scene units.
    pub obstacle_change_epsilon: f32,
    baker: Option<Arc<dyn NavTileBaker>>,
}

impl Default for TiledNavMesh3dPlugin {
    fn default() -> Self {
        let settings = TiledNavMeshBakeSettings::default();
        Self {
            max_concurrent_bakes: settings.max_concurrent_bakes,
            max_dispatches_per_frame: settings.max_dispatches_per_frame,
            deterministic: settings.deterministic,
            obstacle_change_epsilon: settings.obstacle_change_epsilon,
            baker: None,
        }
    }
}

impl TiledNavMesh3dPlugin {
    /// Stable prerequisite for plugins that consume the tiled grid.
    pub const ID: PluginId = PluginId::new("nara.nav.tiled.3d");

    /// Identifies the default grid scheduler used by a game plugin group.
    pub fn definition(deterministic: bool) -> nara_app::PluginDefinition {
        if deterministic {
            nara_app::PluginDefinition::infallible(
                nara_app::PluginDefinitionId::new("nara.nav.tiled.deterministic", 1),
                [],
                || Self::default().with_deterministic_bakes(true),
            )
        } else {
            nara_app::PluginDefinition::for_default::<Self>()
        }
    }

    /// Binds a baker to the grid installed during plugin setup. A later grid can supply its own
    /// source with [`TiledNavMesh3d::with_baker`].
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
            PluginDeclaration::new(TiledNavMesh3dPlugin::ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_required_components::<NavObstacle3d, Transform>(
            TiledNavMesh3dPlugin::declaration().id,
        )?;
        if !app.world().contains_resource::<TiledNavMeshBakeSettings>() {
            app.insert_resource(TiledNavMeshBakeSettings {
                max_concurrent_bakes: self.max_concurrent_bakes,
                max_dispatches_per_frame: self.max_dispatches_per_frame,
                deterministic: self.deterministic,
                obstacle_change_epsilon: self.obstacle_change_epsilon,
            })?;
        }
        app.init_resource::<TiledNavMesh3d>()?
            .init_resource::<NavMesh3dQuery>()?
            .init_resource::<TiledNavMeshStats>()?
            .init_resource::<NavTileBakeFocus>()?
            .init_resource::<BakeState>()?
            .add_systems(
                FrameIntent,
                (
                    ParamBuilder,
                    ParamBuilder,
                    ParamBuilder,
                    ParamBuilder,
                    pose_query_builder(),
                )
                    .build_system(dispatch_bakes::<false>)
                    .after(origin::sync_navigation),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    ParamBuilder,
                    ParamBuilder,
                    ParamBuilder,
                    ParamBuilder,
                    pose_query_builder(),
                )
                    .build_system(dispatch_bakes::<true>)
                    .after(origin::sync_navigation)
                    .before(SolveNavigation)
                    .in_set(Nav3dUpdateSet),
            )?;
        if let Some(baker) = &self.baker {
            let mut grid = app.world_mut()?.resource_mut::<TiledNavMesh3d>();
            if grid.baker.is_none() {
                grid.install_baker(Arc::clone(baker));
            }
        }
        if !app.has_plugin(Nav3dPlugin::declaration().id) {
            crate::install_steering(app)?;
        }
        Ok(())
    }
}

#[cfg_attr(feature = "rollback", derive(Clone))]
pub(super) struct BakeSource {
    pub(super) baker: Arc<dyn NavTileBaker>,
    pub(super) frame: super::NavTileConfig,
    minimum: f32,
}
impl BakeSource {
    pub(super) fn new(baker: Arc<dyn NavTileBaker>, mut frame: super::NavTileConfig) -> Self {
        let baker = baker.for_grid(frame).unwrap_or(baker);
        let minimum = baker.minimum_border(frame.tile_size);
        if minimum.is_finite() && baker.border_error(frame.tile_border).is_none() {
            frame.tile_border = frame.tile_border.max(minimum);
        }
        Self {
            baker,
            frame,
            minimum,
        }
    }
    fn check(&self) -> Result<(), NavTileBakeError> {
        if !self.minimum.is_finite() || self.minimum < 0. {
            return Err(NavTileError::InvalidConfig.into());
        }
        if self.frame.tile_border < self.minimum
            && let Some(error) = self.baker.border_error(self.frame.tile_border)
        {
            return Err(error);
        }
        Ok(())
    }
}

impl fmt::Debug for BakeSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("BakeSource").finish_non_exhaustive()
    }
}

#[derive(Default, Resource)]
struct BakeState {
    active_obstacles: Vec<SourceObstacle>,
    obstacle_order: Vec<(EntityOrderKey, Entity)>,
    poses: PoseCache,
    in_flight: Vec<(BakeStamp, BakeTask)>,
}

#[cfg(feature = "rollback")]
pub(super) fn executor_idle(world: &nara_ecs::World) -> bool {
    match world.get_resource::<BakeState>() {
        None => true,
        Some(state) => {
            state.in_flight.is_empty() && world.contains_resource::<TiledNavMeshBakeSettings>()
        }
    }
}

type BakeResult = Result<Option<NavMeshTile3d>, NavTileBakeError>;
#[cfg(test)]
type DeferredResult = Arc<std::sync::Mutex<Option<BakeResult>>>;

struct BakeStamp {
    publication_epoch: Arc<()>,
    baker_generation: u64,
    coord: NavTileCoord,
    entry: PendingTile,
    obstacle_revision: u64,
}

impl BakeStamp {
    fn current(&self, grid: &TiledNavMesh3d) -> bool {
        Arc::ptr_eq(&self.publication_epoch, grid.dirty.publication_epoch())
            && self.baker_generation == grid.baker_generation
    }
}

enum BakeTask {
    Ready(Option<Box<BakeResult>>),
    #[cfg(not(target_arch = "wasm32"))]
    Async(nara_app::tasks::Task<BakeResult>),
    #[cfg(test)]
    Deferred(DeferredResult),
}

impl BakeTask {
    fn spawn(
        baker: Arc<dyn NavTileBaker>,
        coord: NavTileCoord,
        request: NavTileBakeRequest,
        deterministic: bool,
    ) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if !deterministic {
            return Self::Async(
                nara_app::tasks::async_compute_pool()
                    .spawn(async move { run_bake(&*baker, coord, request) }),
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = deterministic;
        Self::Ready(Some(Box::new(run_bake(&*baker, coord, request))))
    }

    fn poll(&mut self) -> Option<BakeResult> {
        match self {
            Self::Ready(result) => result.take().map(|result| *result),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Async(task) => nara_app::tasks::block_on(nara_app::tasks::poll_once(task)),
            #[cfg(test)]
            Self::Deferred(result) => result.lock().unwrap().take(),
        }
    }
}

#[derive(nara_ecs::SystemParam)]
struct BakeResources<'w> {
    grid: ResMut<'w, TiledNavMesh3d>,
    stats: ResMut<'w, TiledNavMeshStats>,
    settings: Res<'w, TiledNavMeshBakeSettings>,
    focus: Res<'w, NavTileBakeFocus>,
    origins: Res<'w, origin::ObstacleOrigins>,
    time: Res<'w, FixedTime>,
}

fn dispatch_bakes<const FIXED: bool>(
    resources: BakeResources<'_>,
    mut state: ResMut<BakeState>,
    obstacles: Query<(Entity, &NavObstacle3d, Option<&crate::NavObstacleIsland>), With<Transform>>,
    identities: Query<&EntityIdentity>,
    poses: PoseQuery<'_, '_>,
) {
    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    let BakeResources {
        mut grid,
        mut stats,
        settings,
        focus,
        origins,
        time,
    } = resources;
    grid.runtime.history.tick = grid.runtime.history.tick.max(time.tick());
    if (!FIXED && (settings.deterministic || grid.baker.is_none()))
        || FIXED && !grid.dirty.enter_fixed_tick(time.tick())
    {
        state.retire_stale(&grid, &mut stats);
        return;
    }
    if FIXED
        && settings.deterministic
        && (!state.in_flight.is_empty() || !grid.completed.is_empty())
    {
        grid.completed.clear();
        // Changing modes must not publish a result on whichever tick the worker finishes.
        state.in_flight.clear();
        let config = grid.source_config;
        grid.dirty.requeue_running(config);
    }
    let BakeState {
        obstacle_order,
        poses: pose_cache,
        ..
    } = &mut *state;
    pose_cache.clear();
    obstacle_order.clear();
    obstacle_order.extend(obstacles.iter().map(|(entity, _, _)| {
        (
            EntityOrderKey::new(entity, identities.get(entity).ok()),
            entity,
        )
    }));
    obstacle_order.sort_unstable();
    let source_to_local = grid.source_to_local;
    let obstacles = obstacle_order
        .iter()
        .copied()
        .filter_map(|(order_key, entity)| {
            let (_, obstacle, island) = obstacles.get(entity).ok()?;
            if island.is_some_and(crate::NavObstacleIsland::is_moving) {
                return None;
            }
            let pose = pose_cache.resolve(entity, &poses)?;
            SourceObstacle::new(
                entity,
                *obstacle,
                pose.affine,
                origins.source_position(pose, source_to_local),
            )
            .map(|source| (order_key, source))
        });
    grid.track_obstacles(settings.obstacle_change_epsilon.max(0.0), obstacles);
    if FIXED && !settings.deterministic {
        state.retire_stale(&grid, &mut stats);
        if grid.runtime.world.provisional_token().is_none() {
            grid.publish_completed(&mut stats);
        }
        grid.step_obstacles(&mut state.active_obstacles, |entity| {
            EntityOrderKey::new(entity, identities.get(entity).ok())
        });
        stats.active_tiles = grid.tile_count();
        return;
    }
    state.run_frame_ordered::<FIXED>(
        &mut grid,
        &mut stats,
        &settings,
        *focus,
        |entity| EntityOrderKey::new(entity, identities.get(entity).ok()),
        |baker, coord, request| BakeTask::spawn(baker, coord, request, settings.deterministic),
    );
}

impl BakeState {
    fn retire_stale(&mut self, grid: &TiledNavMesh3d, stats: &mut TiledNavMeshStats) {
        self.in_flight.retain(|(stamp, _)| {
            let current = stamp.current(grid);
            if !current {
                stats.discarded_stale_bakes += 1;
            }
            current
        });
    }
    #[cfg(test)]
    fn run_frame(
        &mut self,
        grid: &mut TiledNavMesh3d,
        stats: &mut TiledNavMeshStats,
        settings: &TiledNavMeshBakeSettings,
        focus: NavTileBakeFocus,
        spawn: impl FnMut(Arc<dyn NavTileBaker>, NavTileCoord, NavTileBakeRequest) -> BakeTask,
    ) {
        self.run_frame_ordered::<true>(
            grid,
            stats,
            settings,
            focus,
            EntityOrderKey::Runtime,
            spawn,
        );
    }

    fn run_frame_ordered<const FIXED: bool>(
        &mut self,
        grid: &mut TiledNavMesh3d,
        stats: &mut TiledNavMeshStats,
        settings: &TiledNavMeshBakeSettings,
        focus: NavTileBakeFocus,
        order: impl Fn(Entity) -> EntityOrderKey,
        mut spawn: impl FnMut(Arc<dyn NavTileBaker>, NavTileCoord, NavTileBakeRequest) -> BakeTask,
    ) {
        self.retire_stale(grid, stats);
        if grid.runtime.world.provisional_token().is_some() {
            if FIXED {
                grid.step_obstacles(&mut self.active_obstacles, order);
            }
            return;
        }
        let focus = focus
            .0
            .filter(|point| point.is_finite())
            .map(|point| (point.as_dvec3() - grid.source_to_local).xz());
        grid.dirty.advance(grid.source_config);
        self.in_flight.retain_mut(|(stamp, task)| {
            if let Some(result) = task.poll() {
                publish_bake::<FIXED>(grid, stats, stamp, result);
                false
            } else {
                true
            }
        });
        if let Some(baker) = grid.baker.as_ref().map(|baker| Arc::clone(&baker.baker)) {
            let slots = settings
                .max_concurrent_bakes
                .saturating_sub(self.in_flight.len());
            for _ in 0..slots.min(settings.max_dispatches_per_frame) {
                let Some((coord, entry)) = grid.dirty.start(grid.source_config, focus) else {
                    break;
                };
                let stamp = BakeStamp {
                    publication_epoch: Arc::clone(grid.dirty.publication_epoch()),
                    baker_generation: grid.baker_generation,
                    coord,
                    entry,
                    obstacle_revision: grid.obstacles.revision(),
                };
                if let Err(error) = grid.baker.as_ref().expect("installed baker").check() {
                    publish_bake::<FIXED>(grid, stats, &stamp, Err(error));
                    continue;
                }
                let Some(bounds) = grid.source_config.tile_bounds(coord) else {
                    publish_bake::<FIXED>(
                        grid,
                        stats,
                        &stamp,
                        Err(NavTileError::InvalidBounds(coord).into()),
                    );
                    continue;
                };
                let mut obstacles: Vec<_> = grid
                    .obstacles
                    .intersecting(grid.bake_config().context(coord))
                    .filter_map(SourceObstacle::snapshot)
                    .collect();
                obstacles
                    .sort_unstable_by_key(|obstacle| (order(obstacle.entity), obstacle.entity));
                let mut task = spawn(
                    Arc::clone(&baker),
                    coord,
                    NavTileBakeRequest {
                        bounds,
                        grid: grid.bake_config(),
                        coord,
                        border_margin: grid.bake_config().tile_border,
                        obstacles,
                        generation: entry.generation,
                    },
                );
                if matches!(task, BakeTask::Ready(_)) {
                    if let Some(result) = task.poll() {
                        publish_bake::<FIXED>(grid, stats, &stamp, result);
                    }
                } else {
                    self.in_flight.push((stamp, task));
                }
            }
        }
        if FIXED {
            grid.step_obstacles(&mut self.active_obstacles, order);
        }
        stats.active_tiles = grid.tile_count();
        stats.dirty_queue_len = grid.dirty.queued();
        stats.in_flight_bakes = self.in_flight.len();
    }
}

fn run_bake(
    baker: &dyn NavTileBaker,
    coord: NavTileCoord,
    request: NavTileBakeRequest,
) -> BakeResult {
    let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
    catch_unwind(AssertUnwindSafe(|| baker.bake_prepared(coord, request)))
        .unwrap_or(Err(NavTileBakeError::Panicked))
}

fn publish_bake<const FIXED: bool>(
    grid: &mut TiledNavMesh3d,
    stats: &mut TiledNavMeshStats,
    stamp: &BakeStamp,
    result: BakeResult,
) {
    let coord = stamp.coord;
    if !stamp.current(grid) {
        stats.discarded_stale_bakes += 1;
        return;
    }
    let generation = stamp.entry.generation;
    if !grid.accepts_rebuild(coord, stamp.entry) {
        stats.discarded_stale_bakes += 1;
        if !grid.slot_matches(coord, stamp.entry)
            && grid.slots.get(&coord).is_some_and(|slot| slot.loaded)
            && grid.dirty.desired_generation(coord).is_none()
            && let Some(footprint) = grid.obstacle_footprint(coord)
        {
            let _ = grid.queue_tile(coord, Some(footprint));
        }
        return;
    }
    let result = if !FIXED && let Ok(mut tile) = result {
        match grid.prepare_product(
            coord,
            &mut tile,
            DVec3::ZERO,
            generation,
            stamp.obstacle_revision,
        ) {
            Ok(()) => {
                grid.completed
                    .insert(coord, (stamp.entry, tile.map(Arc::new)));
                stats.completed_swaps += 1;
                return;
            }
            Err(error) => Err(error.into()),
        }
    } else {
        result
    };
    let (published, retry) = match result.and_then(|tile| {
        grid.publish(
            coord,
            tile,
            DVec3::ZERO,
            generation,
            stamp.obstacle_revision,
            grid.slots[&coord].product_owner(),
        )
        .map_err(Into::into)
    }) {
        Ok(_) => {
            stats.completed_swaps += 1;
            (true, false)
        }
        Err(error) => {
            let retry = matches!(error, NavTileBakeError::Retryable(_));
            stats.failed_bakes += 1;
            stats.last_failure = Some((coord, generation, error));
            (false, retry)
        }
    };
    grid.dirty
        .finish(coord, grid.source_config, stamp.entry, retry);
    grid.finish_slot(coord, published);
}

impl TiledNavMesh3d {
    // The BTreeMap fixes publication order independently of worker completion order.
    fn publish_completed(&mut self, stats: &mut TiledNavMeshStats) {
        for (coord, (entry, mut tile)) in std::mem::take(&mut self.completed) {
            if !self.accepts_rebuild(coord, entry) {
                stats.discarded_stale_bakes += 1;
                continue;
            }
            if let Some(tile) = &mut tile {
                Arc::make_mut(tile).set_source_to_local(self.source_to_local);
            }
            let owner = self.slots[&coord].product_owner();
            let published = match self.publish_product(coord, tile.as_deref(), owner) {
                Ok(()) => {
                    self.install(coord, tile);
                    true
                }
                Err(error) => {
                    stats.last_failure = Some((coord, entry.generation, error.into()));
                    stats.failed_bakes += 1;
                    false
                }
            };
            self.dirty.finish(coord, self.source_config, entry, false);
            self.finish_slot(coord, published);
        }
    }
}

#[cfg(test)]
mod tests;
