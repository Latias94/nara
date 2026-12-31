#[cfg(feature = "2d")]
use crate::picking2d::presented::{FlatFrame, TileCapture};
use nara_app::{App, PluginError};
use nara_app::{FrameExecutionStart, RuntimeGeneration};
use nara_core::Vec3;
use nara_ecs::{
    DetectChanges, Entity, Has, IntoScheduleConfigs, Query, QueryState, Res, ResMut, Resource,
    SystemParam, World,
    bevy_ecs::{
        change_detection::Tick,
        entity::{Entities, EntityHashMap, EntityHashSet},
        query::ReadOnlyQueryData,
        system::{ReadOnlySystemParam, SystemAccess, SystemMeta, SystemParamValidationError},
        world::unsafe_world_cell::UnsafeWorldCell,
    },
    query_including_disabled,
};
use nara_render_frame::{
    ExtractedViews, RenderImageTargets, RenderTarget, ViewOverrides,
    view_values::{CameraCanvasSet, MergedCameraViews, OverrideSnapshot},
};
use nara_render_frame::{
    RenderFramePacket, RenderImageRegistration, RenderPresentationStamp as Stamp, RenderViewId,
};
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{ChildOf, GlobalTransform, OriginExempt, OriginRebaseHandlerSet},
};
use std::sync::Arc;
use std::{collections::HashMap, sync::Weak};

struct InclusiveQuery<'w, 's, D: ReadOnlyQueryData>(Query<'w, 's, D>);

// SAFETY: All access is registered and fetched through Query with the same inclusive state.
unsafe impl<D: ReadOnlyQueryData + 'static> SystemParam for InclusiveQuery<'_, '_, D> {
    type State = QueryState<D>;
    type Item<'w, 's> = InclusiveQuery<'w, 's, D>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<D>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: The caller provides the access registered for this query state.
        unsafe { Query::<D>::get_param(state, meta, world, tick) }.map(InclusiveQuery)
    }
}

// SAFETY: The wrapped query reads components only.
unsafe impl<D: ReadOnlyQueryData + 'static> ReadOnlySystemParam for InclusiveQuery<'_, '_, D> {}

#[derive(SystemParam)]
pub(crate) struct OriginDomains<'w, 's> {
    nodes: InclusiveQuery<'w, 's, (Option<&'static ChildOf>, Has<OriginExempt>)>,
    entities: &'w Entities,
}

impl OriginDomains<'_, '_> {
    pub(crate) fn is_exempt(&self, mut entity: Entity) -> bool {
        for _ in 0..self.entities.len() {
            let Ok((parent, exempt)) = self.nodes.0.get(entity) else {
                break;
            };
            if exempt {
                return true;
            }
            let Some(parent) = parent else { break };
            entity = parent.parent();
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub(crate) struct CaptureRebase;

#[derive(Default, Resource)]
struct Installed;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<Installed>() {
        let freeze = mark_pending
            .in_set(CameraCanvasSet::Freeze)
            .after(CameraCanvasSet::Merge)
            .after(nara_scene::spatial::SpatialExtractSet::PublishViews);
        #[cfg(feature = "2d")]
        let freeze = freeze
            .after(nara_render_data::AtmosphereFreezeSet::Reset)
            .after(nara_render_data::AtmosphereFreezeSet::Capture);
        app.init_resource::<OriginHistory>()?
            .init_resource::<Installed>()?
            .init_resource::<ViewOverrides<Arc<Capture>>>()?
            .add_systems(
                nara_app::CoreStage::First,
                reconcile.before(nara_app::FrameIngress),
            )?
            .add_systems(
                nara_app::FrameIntent,
                reconcile.before(nara_input::InputSet::ProjectInput),
            )?
            .add_systems(
                nara_app::CoreStage::FixedUpdate,
                remember_origin
                    .in_set(nara_app::FixedUpdateSet::Finalize)
                    .after(nara_scene::spatial::SpatialFixedSet::CameraSolve)
                    .before(nara_scene::spatial::WorldOriginRebaseSet),
            )?
            .add_systems(
                nara_app::CoreStage::PostUpdate,
                remember_origin
                    .after(nara_scene::spatial::SpatialSet::CameraBrain)
                    .before(nara_scene::spatial::WorldOriginRebaseSet),
            )?
            .add_systems(nara_app::CoreStage::Extract, freeze)?
            .add_systems(
                WorldOriginRebase,
                capture_rebase
                    .in_set(CaptureRebase)
                    .in_set(OriginRebaseHandlerSet::Picking),
            )?;
    }
    Ok(())
}

/// Keep this lease with a pending packet or an externally retained RTT.
#[derive(Clone, Debug)]
pub struct PickOriginLease(Arc<u64>);
impl PickOriginLease {
    pub fn epoch(&self) -> u64 {
        *self.0
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickUnavailable {
    RetiredOrigin,
    MissingPresentation,
}

/// Cumulative displacement at each live capture. A packet pins one epoch, even
/// across many rebases. Unreferenced intermediate epochs need no replay log.
#[derive(Default, Resource)]
pub struct OriginHistory {
    epoch: Arc<u64>,
    prefix: [f64; 3],
    captured: EntityHashSet,
    scratch: EntityHashSet,
    samples: Vec<Checkpoint>,
    offset: [f64; 3],
    candidates: HashMap<(RenderTarget, Stamp), Weak<Capture>>,
    displayed: HashMap<RenderTarget, (Stamp, Arc<Capture>)>,
    retained: HashMap<RenderTarget, (Stamp, Arc<Capture>)>,
    committed_generation: u64,
}
struct Capture {
    generation: u64,
    lease: PickOriginLease,
    #[cfg(feature = "2d")]
    offset: [f64; 3],
    #[cfg(feature = "2d")]
    canvas: Option<nara_render_frame::WorldCanvasFrame>,
    views: HashMap<RenderViewId, CapturedView>,
    registration: Option<RenderImageRegistration>,
    gpu_epoch: Option<nara_render_frame::frame::PresentationEpoch>,
}
#[derive(Clone)]
enum CapturedView {
    #[cfg(feature = "2d")]
    Flat(Arc<FlatFrame>),
    Other,
}

impl CapturedView {
    fn new(view: &nara_render_frame::ExtractedView, parallax: bool) -> Self {
        #[cfg(feature = "2d")]
        if view.mapping_2d().is_some() {
            return Self::Flat(Arc::new(FlatFrame::new(*view, parallax)));
        }
        #[cfg(not(feature = "2d"))]
        let _ = (view, parallax);
        Self::Other
    }
}
impl Capture {
    fn live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
            && self
                .gpu_epoch
                .as_ref()
                .is_none_or(nara_render_frame::frame::PresentationEpoch::is_live)
    }
}
struct Checkpoint {
    epoch: Arc<u64>,
    before: [f64; 3],
    prefix: [f64; 3],
    changes: EntityHashMap<Correction>,
}
#[derive(Default)]
struct Correction {
    exception: [f64; 3],
    lifecycle: [f64; 3],
}

fn capture_rebase(
    entities: Query<Entity, nara_ecs::With<GlobalTransform>>,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut history: ResMut<OriginHistory>,
    live: &Entities,
    receipts: Receipts,
) {
    history.reconcile(&receipts);
    history.advance(
        event.accumulated_offset,
        (-event.delta).as_dvec3().to_array(),
        entities.iter().filter_map(|entity| {
            // Cancel the large nominal shift inside the pose calculation. Only
            // the small hierarchy residual crosses the f32 return boundary.
            let residual = poses.translate_position(entity, event.delta, Vec3::splat(f32::NAN));
            (!residual.is_nan()).then_some((
                entity,
                (residual.as_dvec3() - event.delta.as_dvec3()).to_array(),
            ))
        }),
    );
    // A departure may be a despawn rather than a temporary loss of the pose.
    for sample in &mut history.samples {
        sample
            .changes
            .retain(|entity, _| live.contains_spawned(*entity));
    }
}

fn remember_origin(
    origin: Option<Res<nara_scene::WorldOriginOffset3d>>,
    mut history: ResMut<OriginHistory>,
) {
    if let Some(origin) = origin {
        history.offset = origin.accumulated_offset;
    }
}

#[derive(SystemParam)]
struct Receipts<'w, 's> {
    pointer: nara_render_frame::WorldPointer<'w, 's>,
    committed: Res<'w, ViewOverrides<Arc<Capture>>>,
    images: Option<Res<'w, RenderImageTargets>>,
}
fn reconcile(
    mut history: ResMut<OriginHistory>,
    receipts: Receipts,
    #[cfg(feature = "2d")] tiles: TileCapture,
) {
    history.reconcile(&receipts);
    // Manually bound packets have no extraction overrides. Freeze on first
    // observation, before pointer edges can mutate the scene.
    #[cfg(feature = "2d")]
    for (stamp, capture) in history.displayed.values().chain(history.retained.values()) {
        if stamp.submission_id.is_some() {
            for view in capture.views.values() {
                if let CapturedView::Flat(frame) = view {
                    frame.freeze(&tiles);
                }
            }
        }
    }
}

#[derive(SystemParam)]
struct CaptureSource<'w> {
    runtime: Option<Res<'w, RuntimeGeneration>>,
    frame: Option<Res<'w, FrameExecutionStart>>,
    primary: Option<Res<'w, nara_window::PrimaryWindowId>>,
    #[cfg(feature = "2d")]
    origin: Option<Res<'w, nara_scene::WorldOriginOffset3d>>,
}

// The immutable override table owns each candidate. Only successful submission
// advances the committed table, independently of the presence of a sprite pass.
fn mark_pending(
    mut history: ResMut<OriginHistory>,
    views: Option<Res<ExtractedViews>>,
    merged: Option<Res<MergedCameraViews>>,
    snapshot: Option<ResMut<OverrideSnapshot>>,
    source: CaptureSource,
    receipts: Receipts,
    #[cfg(feature = "2d")] (tiles, windows, prepared): (
        TileCapture,
        Query<&nara_window::Window>,
        Option<Res<nara_render_2d::PreparedFlatViews>>,
    ),
) {
    history.reconcile(&receipts);
    let (Some(views), Some(merged), Some(mut snapshot)) = (views, merged, snapshot) else {
        return;
    };
    if !merged.is_changed() || views.captured_time().is_none() {
        return;
    }
    let generation = merged.generation;
    if snapshot.generation() != generation {
        *snapshot = OverrideSnapshot::new(generation);
    }
    let mut pins = ViewOverrides::default();
    let mut captures = ViewOverrides::default();
    pins.begin(generation);
    captures.begin(generation);
    let mut targets: HashMap<_, Vec<_>> = HashMap::new();
    for view in views.as_slice() {
        let target = view
            .target
            .window_id(source.primary.as_ref().map(|p| p.0))
            .map_or(view.target, RenderTarget::Window);
        targets.entry(target).or_default().push(*view);
    }
    for (target, group) in targets {
        let visible = nara_render_frame::composited_views(&group);
        let capture = Arc::new(Capture {
            generation,
            lease: history.lease(),
            #[cfg(feature = "2d")]
            offset: source
                .origin
                .as_ref()
                .map_or([0.; 3], |origin| origin.accumulated_offset),
            #[cfg(feature = "2d")]
            canvas: target
                .window_id(source.primary.as_ref().map(|p| p.0))
                .and_then(|id| {
                    let window = windows.iter().find(|w| w.id == id)?;
                    nara_render_frame::WorldCanvasFrame::new(
                        views.world_canvas()?,
                        window.resolution,
                    )
                }),
            views: visible
                .iter()
                .map(|v| {
                    #[cfg(feature = "2d")]
                    let fixed = prepared
                        .as_ref()
                        .is_some_and(|p| p.views_without_parallax().contains(&v.id));
                    #[cfg(not(feature = "2d"))]
                    let fixed = false;
                    let view = CapturedView::new(v, !fixed);
                    #[cfg(feature = "2d")]
                    if let CapturedView::Flat(frame) = &view {
                        frame.freeze(&tiles);
                    }
                    (v.id, view)
                })
                .collect(),
            registration: match target {
                RenderTarget::Image(image) => views
                    .image_targets()
                    .get(image)
                    .and_then(|p| views.image_targets().registration(p)),
                _ => None,
            },
            gpu_epoch: None,
        });
        if let (Some(runtime), Some(frame)) = (&source.runtime, &source.frame) {
            let stamp = Stamp {
                source_generation: (**runtime).into(),
                frame_index: frame.frame(),
                submission_id: None,
            };
            history
                .candidates
                .insert((target, stamp), Arc::downgrade(&capture));
        }
        for v in group {
            pins.insert(v.id, capture.lease.clone());
            captures.insert(v.id, capture.clone());
        }
    }
    snapshot.capture(&pins);
    snapshot.capture(&captures);
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PresentationShift<'a> {
    sample: Option<&'a Checkpoint>,
    captured: Option<&'a EntityHashSet>,
    nominal: [f64; 3],
    recorded: [f64; 3],
}
impl OriginHistory {
    pub fn lease(&self) -> PickOriginLease {
        PickOriginLease(self.epoch.clone())
    }
    pub fn cursor(&self) -> u64 {
        *self.epoch
    }
    /// Cumulative world offset at the capture epoch.
    pub fn origin_at(&self, epoch: u64) -> Result<[f64; 3], PickUnavailable> {
        if epoch == self.cursor() {
            return Ok(self.offset);
        }
        self.samples
            .iter()
            .find(|sample| *sample.epoch == epoch)
            .map(|sample| sample.before)
            .ok_or(PickUnavailable::RetiredOrigin)
    }
    fn reconcile(&mut self, receipts: &Receipts) {
        // A retained image can become active again before its next successful render.
        // In either state its last successful capture is the one that owns the lease.
        let retained = |target| {
            receipts
                .images
                .as_ref()
                .is_some_and(|r| r.is_retained_target(target))
        };
        self.displayed
            .extend(self.retained.extract_if(|target, _| !retained(*target)));
        self.retained.retain(|_, (_, c)| c.live());
        self.displayed.retain(|target, (stamp, c)| match target {
            RenderTarget::Window(id) => {
                c.live() && receipts.pointer.presentation_stamp(*id) == Some(*stamp)
            }
            _ => c.live(),
        });
        let generation = receipts.committed.generation();
        self.candidates.retain(|&(target, stamp), weak| {
            let Some(c) = weak.upgrade().filter(|c| c.live()) else {
                return false;
            };
            match target {
                RenderTarget::Window(id) => {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        self.displayed.entry(target)
                        && let Some(actual) = receipts
                            .pointer
                            .presentation_stamp(id)
                            .filter(|s| s.extracted() == stamp)
                    {
                        entry.insert((actual, c));
                    }
                }
                RenderTarget::Image(_)
                    if generation != self.committed_generation
                        && self
                            .displayed
                            .get(&target)
                            .or_else(|| self.retained.get(&target))
                            .is_none_or(|(_, current)| current.generation < generation)
                        && c.views.keys().any(|id| {
                            receipts
                                .committed
                                .get(*id)
                                .is_some_and(|other| Arc::ptr_eq(other, &c))
                        }) =>
                {
                    self.displayed.insert(target, (stamp, c));
                }
                _ => {}
            }
            true
        });
        self.committed_generation = generation;
        self.retained
            .extend(self.displayed.extract_if(|target, _| retained(*target)));
    }
    /// Register a successful host presentation, including independently numbered streams.
    /// For manual packets supply the lease taken when the camera views were captured.
    pub fn bind_presentation(
        &mut self,
        packet: &RenderFramePacket,
        lease: &PickOriginLease,
    ) -> Result<(), PickUnavailable> {
        if !Arc::ptr_eq(&self.epoch, &lease.0)
            && !self.samples.iter().any(|s| Arc::ptr_eq(&s.epoch, &lease.0))
        {
            return Err(PickUnavailable::RetiredOrigin);
        }
        let mut views = HashMap::new();
        for v in packet.composited_views() {
            if let Some(frozen) = packet.view_override::<PickOriginLease>(v.id)
                && !Arc::ptr_eq(&frozen.0, &lease.0)
            {
                return Err(PickUnavailable::RetiredOrigin);
            }
            let policy = packet
                .view_override::<Arc<Capture>>(v.id)
                .and_then(|c| c.views.get(&v.id))
                .cloned()
                .unwrap_or_else(|| CapturedView::new(v, true));
            views.insert(v.id, policy);
        }
        let c = Arc::new(Capture {
            generation: packet.override_generation(),
            lease: lease.clone(),
            #[cfg(feature = "2d")]
            offset: packet.world_origin_offset(),
            #[cfg(feature = "2d")]
            canvas: packet.world_canvas(),
            views,
            registration: packet.image_registration().cloned(),
            gpu_epoch: packet.presentation_epoch().cloned(),
        });
        if !c.live() {
            return Err(PickUnavailable::MissingPresentation);
        }
        self.retained.remove(&packet.presentation_target());
        self.displayed.insert(
            packet.presentation_target(),
            (packet.presentation_stamp(), c),
        );
        Ok(())
    }
    /// Bind the exact receipt to the lease frozen by the picking plugin during extraction.
    pub fn bind_extracted_presentation(
        &mut self,
        packet: &RenderFramePacket,
    ) -> Result<(), PickUnavailable> {
        let lease = packet
            .views()
            .iter()
            .find_map(|v| packet.view_override::<PickOriginLease>(v.id))
            .ok_or(PickUnavailable::RetiredOrigin)?;
        self.bind_presentation(packet, lease)
    }
    /// Withdraw a host receipt without affecting a newer output on this target.
    pub fn retire_presentation(&mut self, target: RenderTarget, stamp: Stamp) {
        self.candidates.remove(&(target, stamp.extracted()));
        for table in [&mut self.displayed, &mut self.retained] {
            if table.get(&target).is_some_and(|(s, _)| *s == stamp) {
                table.remove(&target);
            }
        }
    }
    // Only called after WorldPointer or PresentedMeshes3d has checked the full
    // receipt. The frozen extraction key includes the producer and physical target.
    fn capture(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<Arc<Capture>> {
        self.displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))
            .filter(|(s, _)| {
                *s == stamp
                    || (matches!(target, RenderTarget::Image(_))
                        && *s == stamp.extracted()
                        && s.source_generation.runtime_generation().is_some())
            })
            .map(|(_, c)| c.clone())
            .or_else(|| self.candidates.get(&(target, stamp.extracted()))?.upgrade())
            .filter(|c| c.live() && c.views.contains_key(&view))
    }
    #[cfg(feature = "2d")]
    pub(crate) fn validate(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
        epoch: u64,
    ) -> Result<(), PickUnavailable> {
        let (actual, c) = self
            .displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))
            .ok_or(PickUnavailable::MissingPresentation)?;
        if *actual != stamp
            || !c.live()
            || !matches!(c.views.get(&view), Some(CapturedView::Flat(_)))
        {
            return Err(PickUnavailable::MissingPresentation);
        }
        if c.lease.epoch() != epoch {
            return Err(PickUnavailable::RetiredOrigin);
        }
        self.require_epoch(epoch)
    }
    #[cfg(feature = "2d")]
    pub(crate) fn flat_frame(
        &self,
        target: RenderTarget,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<(Arc<FlatFrame>, Option<nara_render_frame::WorldCanvasFrame>)> {
        // Direct picks have no independent renderer-side receipt check for tiles.
        // Never fall back to a pending extraction or a different submission.
        let (actual, c) = self
            .displayed
            .get(&target)
            .or_else(|| self.retained.get(&target))?;
        if *actual != stamp || !c.live() {
            return None;
        }
        let CapturedView::Flat(frame) = c.views.get(&view)? else {
            return None;
        };
        Some((frame.clone(), c.canvas))
    }
    #[cfg(feature = "2d")]
    pub(crate) fn window_origin(
        &self,
        window: nara_window::WindowId,
        stamp: Stamp,
        view: RenderViewId,
    ) -> Option<(u64, [f64; 3], Arc<FlatFrame>)> {
        let c = self.capture(RenderTarget::Window(window), stamp, view)?;
        let epoch = c.lease.epoch();
        let CapturedView::Flat(frame) = &c.views[&view] else {
            return None;
        };
        Some((epoch, c.offset, frame.clone()))
    }
    pub fn require_epoch(&self, epoch: u64) -> Result<(), PickUnavailable> {
        if self.is_live(epoch) {
            Ok(())
        } else {
            Err(PickUnavailable::RetiredOrigin)
        }
    }
    pub fn is_live(&self, epoch: u64) -> bool {
        epoch == self.cursor() || self.samples.iter().any(|s| *s.epoch == epoch)
    }
    fn advance(
        &mut self,
        after: [f64; 3],
        nominal: [f64; 3],
        entities: impl Iterator<Item = (Entity, [f64; 3])>,
    ) {
        let epoch = self.cursor();
        self.samples.push(Checkpoint {
            epoch: self.epoch.clone(),
            before: self.offset,
            prefix: self.prefix,
            changes: Default::default(),
        });
        self.offset = after;
        self.epoch = Arc::new(epoch + 1);
        // The just-completed epoch is available to rebase handlers in this schedule.
        // Older checkpoints survive exactly as long as a packet or target holds a lease.
        self.samples
            .retain(|s| *s.epoch == epoch || Arc::strong_count(&s.epoch) > 1);
        self.scratch.clear();
        for (entity, actual) in entities {
            self.scratch.insert(entity);
            if actual != nominal {
                for sample in &mut self.samples {
                    let change = sample.changes.entry(entity).or_default();
                    change.exception = add(change.exception, subtract(actual, nominal));
                }
            }
        }
        // For exempt entities use the latest membership as the baseline. A transition
        // corrects only the prefix preceding that change. Ordinary entities need no rows.
        for &entity in self.captured.symmetric_difference(&self.scratch) {
            for sample in &mut self.samples {
                let delta = subtract(self.prefix, sample.prefix);
                if delta == [0.; 3] {
                    continue;
                }
                let change = sample.changes.entry(entity).or_default();
                change.lifecycle = if self.scratch.contains(&entity) {
                    subtract(change.lifecycle, delta)
                } else {
                    add(change.lifecycle, delta)
                };
            }
        }
        std::mem::swap(&mut self.captured, &mut self.scratch);
        self.prefix = add(self.prefix, nominal);
    }
    pub(crate) fn since(
        &self,
        epoch: u64,
        nominal: [f64; 3],
    ) -> Result<PresentationShift<'_>, PickUnavailable> {
        let sample = if epoch == self.cursor() {
            None
        } else {
            Some(
                self.samples
                    .iter()
                    .find(|s| *s.epoch == epoch)
                    .ok_or(PickUnavailable::RetiredOrigin)?,
            )
        };
        Ok(PresentationShift {
            sample,
            captured: Some(&self.captured),
            nominal,
            recorded: sample.map_or([0.; 3], |s| subtract(self.prefix, s.prefix)),
        })
    }
    #[cfg(feature = "3d")]
    pub(crate) fn for_packet(
        &self,
        ray: nara_render_frame::PresentedRay3d,
        presented: [f64; 3],
        current: [f64; 3],
    ) -> Result<PresentationShift<'_>, PickUnavailable> {
        let epoch = self
            .capture(ray.target, ray.presentation, ray.view)
            .ok_or(PickUnavailable::RetiredOrigin)?
            .lease
            .epoch();
        self.since(epoch, subtract(presented, current))
    }
}
impl PresentationShift<'_> {
    #[cfg(feature = "3d")]
    pub(crate) fn without_history(presented: [f64; 3], current: [f64; 3]) -> Self {
        Self {
            nominal: subtract(presented, current),
            ..Default::default()
        }
    }
    #[cfg(feature = "physics-3d")]
    pub(crate) fn movable(self) -> [f64; 3] {
        self.nominal
    }
    #[cfg(feature = "physics-3d")]
    pub(crate) fn exceptions(self) -> impl Iterator<Item = Entity> + 'static {
        self.sample
            .into_iter()
            .flat_map(|s| s.changes.keys().copied())
            .collect::<Vec<_>>()
            .into_iter()
    }
    pub(crate) fn for_entity(self, entity: Entity, domains: &OriginDomains) -> [f64; 3] {
        let change = self.sample.and_then(|s| s.changes.get(&entity));
        let mut delta = if self.captured.is_some_and(|c| c.contains(&entity)) {
            self.recorded
        } else {
            [0.; 3]
        };
        if let Some(c) = change {
            delta = add(delta, c.lifecycle);
        }
        if delta != self.nominal && !domains.is_exempt(entity) {
            delta = self.nominal;
        }
        change.map_or(delta, |c| add(delta, c.exception))
    }
}

#[test]
fn epochs_retire_without_growing_under_a_pinned_target() {
    let mut h = OriginHistory::default();
    let lease = h.lease();
    for i in 1..=10000 {
        h.advance(
            [i as f64; 3],
            [-1.; 3],
            std::iter::once((Entity::PLACEHOLDER, [-1.; 3])),
        );
    }
    assert_eq!(h.samples.len(), 2);
    assert!(h.samples.iter().all(|s| s.changes.is_empty()));
    assert!(h.since(lease.epoch(), [-10000.; 3]).is_ok());
    drop(lease);
    h.advance([10001.; 3], [-1.; 3], std::iter::empty());
    assert!(matches!(
        h.since(0, [0.; 3]),
        Err(PickUnavailable::RetiredOrigin)
    ));
}

#[test]
fn preinitialization_keeps_exact_origin_across_large_rebases() {
    use nara_scene::{
        FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.init_resource::<OriginHistory>().unwrap();
    app.add_plugins((SpatialPlugin, nara_input::InputPlugin, crate::PickingPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[0] = f64::from(0.1_f32);
    world.resource_mut::<FloatingOriginSettings3d>().grid_snap = 0.;
    let lease = world.resource::<OriginHistory>().lease();
    world.spawn((
        FloatingOrigin3d,
        Transform::from_xyz((1_u32 << 30) as f32, 0., 0.),
    ));
    app.step_fixed(std::time::Duration::from_millis(17))
        .unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.cursor(), 1);
    assert_eq!(history.samples[0].before, [f64::from(0.1_f32), 0., 0.]);
    assert!(history.require_epoch(lease.epoch()).is_ok());
}

#[cfg(feature = "3d")]
#[test]
fn independent_producers_with_the_same_index_cannot_reuse_a_retired_epoch() {
    use nara_core::{Mat4, Ray3d, Vec2};
    use nara_render_frame::{
        ExtractedView, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        ViewMapping3d, ViewportRect, build_image_render_frame_packet,
    };
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let view = RenderViewId::try_acquire().unwrap();
    let mut world = World::new();
    let entity = world.spawn_empty().id();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        view,
        entity,
        nara_core::RenderLayerMask::DEFAULT,
        target,
        ViewportRect::from_extent(image.extent()).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    ));
    let packet = || {
        build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap()
    };
    let old = packet();
    let mid = packet().with_world_origin_offset([4096., 0., 0.]);
    let new = packet();
    let mut history = OriginHistory::default();
    history.bind_presentation(&old, &history.lease()).unwrap();
    history.advance(
        [4096., 0., 0.],
        [-4096., 0., 0.],
        std::iter::once((entity, [0.; 3])),
    );
    history.bind_presentation(&mid, &history.lease()).unwrap();
    world.entity_mut(entity).insert(OriginExempt);
    history.advance([0.; 3], [4096., 0., 0.], std::iter::once((entity, [0.; 3])));
    history.bind_presentation(&new, &history.lease()).unwrap();
    let ray = |packet: &RenderFramePacket| nara_render_frame::PresentedRay3d {
        window: nara_window::WindowId::PRIMARY,
        target,
        view,
        camera: entity,
        presentation: packet.presentation_stamp(),
        frame_index: packet.frame_index(),
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    assert!(!history.is_live(0));
    assert!(matches!(
        history.for_packet(ray(&old), [0.; 3], [0.; 3]),
        Err(PickUnavailable::RetiredOrigin)
    ));
    assert!(history.for_packet(ray(&new), [0.; 3], [0.; 3]).is_ok());
}

#[cfg(feature = "2d")]
#[test]
fn runtime_receipts_bound_parallax_history_while_a_window_stays_frozen() {
    use nara_app::RealTime;
    use nara_render_frame::{
        WorldInputMapping2d, build_render_frame_packet_with_world_canvas,
        runtime_integration::publish_presented_world_frame,
    };
    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::RayPick2dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let window = nara_window::Window::new("Frozen", nara_window::WindowResolution::new(100, 100));
    world.insert_resource(nara_window::PrimaryWindowId(window.id));
    world.spawn(window.clone());
    let camera = world
        .spawn((
            nara_render_2d::Camera::default(),
            nara_scene::spatial::Transform::IDENTITY,
        ))
        .id();
    app.update_display_boundary(false).unwrap();
    let world = app.world();
    let frame = world.resource::<RealTime>().frame;
    let views = world.resource::<ExtractedViews>();
    let packet = build_render_frame_packet_with_world_canvas(
        *world.resource::<RuntimeGeneration>(),
        frame,
        Some(window.id),
        [&window],
        views,
        views.world_canvas(),
    )
    .unwrap()
    .unwrap();
    let stamp = packet.presentation_stamp();
    let view = packet.views()[0].id;
    publish_presented_world_frame(
        app.world_mut().unwrap(),
        &packet,
        Some(WorldInputMapping2d::identity()),
    );
    drop(packet);
    for enabled in (0..96).map(|index| index % 2 == 0) {
        app.world_mut()
            .unwrap()
            .get_mut::<nara_render_2d::Camera>(camera)
            .unwrap()
            .flat_mut()
            .unwrap()
            .parallax = enabled;
        app.update_display_boundary(false).unwrap();
        let history = app.world().resource::<OriginHistory>();
        assert!(history.candidates.len() <= 3);
        assert!(
            history
                .window_origin(window.id, stamp, view)
                .unwrap()
                .2
                .parallax
        );
    }
}

#[cfg(feature = "2d")]
#[test]
fn active_rtt_commit_survives_failed_extraction_without_sprite3d() {
    use nara_app::RealTime;
    use nara_render_frame::{
        ImageTargetState, RenderImage2d, RenderImagePacket, build_image_render_frame_packet,
    };
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::PickingPlugin,
    ))
    .unwrap();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(64, 64).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.spawn((
        nara_render_2d::Camera {
            target,
            ..Default::default()
        },
        Transform::IDENTITY,
    ));
    let anchor = world.spawn(FloatingOrigin3d).id();
    let capture = |app: &mut App| {
        app.update_display_boundary(false).unwrap();
        let world = app.world();
        build_image_render_frame_packet(
            (*world.resource::<RuntimeGeneration>()).into(),
            world.resource::<RealTime>().frame,
            world.resource::<ExtractedViews>(),
            image,
        )
        .unwrap()
        .unwrap()
    };
    let old = capture(&mut app);
    let (stamp, view) = (old.presentation_stamp(), old.views()[0].id);
    assert!(old.finish_submission(app.world_mut().unwrap(), true));
    drop(old);
    for _ in 0..4 {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xyz(4096., 0., 0.));
        app.step_fixed(std::time::Duration::from_millis(17))
            .unwrap();
        let failed = capture(&mut app);
        assert!(failed.finish_submission(app.world_mut().unwrap(), false));
        let history = app.world().resource::<OriginHistory>();
        assert!(history.require_epoch(0).is_ok());
        assert_eq!(
            history.capture(target, stamp, view).unwrap().lease.epoch(),
            0
        );
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Retained);
    app.advance_simulation_frame_boundary(false).unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.retained[&target].0, stamp);
    assert!(!history.displayed.contains_key(&target));
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Active);
    let abandoned = capture(&mut app);
    drop(abandoned);
    assert_eq!(
        app.world().resource::<OriginHistory>().displayed[&target].0,
        stamp
    );
    let mut replacement = capture(&mut app);
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    replacement.set_submission(
        7.try_into().unwrap(),
        nara_render_frame::frame::PresentationEpoch::new(Arc::downgrade(&signal)),
    );
    let receipt = replacement.presentation_stamp();
    let epoch = replacement
        .view_override::<PickOriginLease>(view)
        .unwrap()
        .epoch();
    assert!(epoch > 0);
    let world = app.world_mut().unwrap();
    assert!(replacement.finish_submission(world, true));
    world
        .resource_mut::<OriginHistory>()
        .bind_extracted_presentation(&replacement)
        .unwrap();
    drop(replacement);
    app.advance_simulation_frame_boundary(false).unwrap();
    let history = app.world().resource::<OriginHistory>();
    assert_eq!(history.validate(target, receipt, view, epoch), Ok(()));
    assert_eq!(
        history.validate(target, receipt.extracted(), view, epoch),
        Err(PickUnavailable::MissingPresentation)
    );
    assert_eq!(
        history.validate(target, stamp, view, 0),
        Err(PickUnavailable::MissingPresentation)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<RenderImageTargets>()
        .set_state(image.image(), ImageTargetState::Dormant);
    app.advance_simulation_frame_boundary(false).unwrap();
    assert!(
        app.world()
            .resource::<OriginHistory>()
            .capture(target, stamp, view)
            .is_none()
    );
    assert_eq!(
        app.world()
            .resource::<OriginHistory>()
            .validate(target, receipt, view, epoch),
        Err(PickUnavailable::MissingPresentation)
    );
}

#[cfg(feature = "3d")]
#[test]
fn mesh_only_rtt_keeps_the_last_successful_origin_after_a_failed_submit() {
    use nara_core::{Mat4, Ray3d, Vec2};
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_frame::{
        AdditionalViews, ExtractedView, PresentedMeshes3d, PresentedRay3d, RenderImage2d,
        RenderImagePacket, TargetMeshes, ViewDimension, ViewMapping3d, ViewportRect,
        build_image_render_frame_packet,
    };
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{SpatialPlugin, Transform},
    };
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        crate::RayPick3dPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn_empty().id();
    let anchor = world.spawn(FloatingOrigin3d).id();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        nara_core::Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let target = RenderTarget::Image(image.image());
    let view = RenderViewId::try_acquire().unwrap();
    world.resource_mut::<AdditionalViews>().extend(
        ViewDimension::ThreeD,
        [ExtractedView::from_camera(
            view,
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            target,
            ViewportRect::from_extent(image.extent()).unwrap(),
            ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
            0,
            Some(nara_core::Color::BLACK),
        )],
    );
    let capture = |app: &mut App| {
        app.update_display_boundary(false).unwrap();
        let world = app.world();
        build_image_render_frame_packet(
            (*world.resource::<RuntimeGeneration>()).into(),
            world.resource::<nara_app::RealTime>().frame,
            world.resource::<ExtractedViews>(),
            image,
        )
        .unwrap()
        .unwrap()
    };
    let mut packet = capture(&mut app);
    let signal = Arc::new(std::sync::atomic::AtomicBool::new(false));
    packet.set_submission(
        3.try_into().unwrap(),
        nara_render_frame::frame::PresentationEpoch::new(Arc::downgrade(&signal)),
    );
    let presentation = packet.presentation_stamp();
    let world = app.world_mut().unwrap();
    world.resource::<PresentedMeshes3d>().publish(
        target,
        TargetMeshes::new(presentation, [0.; 3], [(view, Vec::new())].into(), || true),
    );
    assert!(packet.finish_submission(world, true));
    drop(packet);
    for _ in 0..3 {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xyz(4096., 0., 0.));
        app.step_fixed(std::time::Duration::from_millis(17))
            .unwrap();
        let failed = capture(&mut app);
        assert!(failed.finish_submission(app.world_mut().unwrap(), false));
    }
    let ray = PresentedRay3d {
        window: nara_window::WindowId::PRIMARY,
        target,
        view,
        camera,
        presentation,
        frame_index: presentation.frame_index,
        ray: Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap(),
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        raster_position: Vec2::ZERO,
        far_distance: None,
    };
    let world = app.world_mut().unwrap();
    assert!(world.resource::<OriginHistory>().cursor() >= 3);
    assert_eq!(
        world
            .resource::<OriginHistory>()
            .capture(target, presentation, view)
            .unwrap()
            .lease
            .epoch(),
        0
    );
    let hit = world
        .run_system_once(move |query: crate::RayPickQuery3d| {
            query.try_cast_presented(
                ray,
                crate::RayPick3d::default(),
                nara_render_data::RenderLayers::DEFAULT,
            )
        })
        .unwrap();
    assert_eq!(hit, Ok(None));
}

#[cfg(all(test, feature = "2d"))]
#[test]
fn picking_schedules_have_no_ambiguities_with_spatial_and_atmosphere() {
    use nara_app::CoreStage;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};

    let mut app = App::new();
    app.add_plugins((
        nara_scene::spatial::SpatialPlugin,
        nara_input::InputPlugin,
        nara_render_frame::RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        crate::PickingPlugin,
    ))
    .unwrap();
    nara_render_data::install_atmosphere(&mut app).unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
    }
    app.update_display_boundary(false).unwrap();
}

pub(crate) fn subtract(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] + b[axis])
}
