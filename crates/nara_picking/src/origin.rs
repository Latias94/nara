use nara_app::RealTime;
use nara_app::{App, PluginError};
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
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{ChildOf, GlobalTransform, OriginExempt, OriginRebaseHandlerSet},
};
use std::sync::Arc;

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

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<OriginHistory>() {
        app.init_resource::<OriginHistory>()?
            .add_systems(
                nara_app::CoreStage::Extract,
                mark_pending
                    .after(CameraCanvasSet::Merge)
                    .after(CameraCanvasSet::Freeze),
            )?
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
    pending: Option<PickOriginLease>,
    images: std::collections::HashMap<RenderTarget, PickOriginLease>,
    last_frame: u64,
    presentations: std::collections::HashMap<
        (RenderTarget, nara_render_frame::RenderPresentationStamp),
        PickOriginLease,
    >,
}
struct Checkpoint {
    epoch: Arc<u64>,
    frame: u64,
    first_frame: u64,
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
    time: Res<RealTime>,
    mut history: ResMut<OriginHistory>,
    (pointer, windows, live): (
        nara_render_frame::WorldPointer,
        Query<&nara_window::Window>,
        &Entities,
    ),
    #[cfg(feature = "3d")] sprites: Option<
        Res<nara_render_data_3d::PresentedSpriteQuads<nara_render_frame::RenderPresentationStamp>>,
    >,
) {
    let visible = windows.iter().filter_map(|w| {
        Some((
            RenderTarget::Window(w.id),
            pointer.presentation_stamp(w.id)?,
        ))
    });
    #[cfg(feature = "3d")]
    let visible = visible.chain(sprites.iter().flat_map(|s| s.presentations()));
    let visible: Vec<_> = visible.collect();
    history.presentations.retain(|key, _| visible.contains(key));
    for key in visible {
        if history.presentations.contains_key(&key) {
            continue;
        }
        let index = key.1.frame_index;
        let pin = history
            .samples
            .iter()
            .find(|s| s.first_frame <= index && index < s.frame)
            .map_or_else(|| history.lease(), |s| PickOriginLease(s.epoch.clone()));
        history.presentations.insert(key, pin);
    }
    history.advance(
        time.frame,
        event.accumulated_offset,
        (-event.delta).as_dvec3().to_array(),
        entities.iter().filter_map(|entity| {
            let actual = poses.translate_position(entity, Vec3::ZERO, Vec3::splat(f32::NAN));
            (!actual.is_nan()).then_some((entity, actual.as_dvec3().to_array()))
        }),
    );
    // A departure may be a despawn rather than a temporary loss of the pose.
    for sample in &mut history.samples {
        sample
            .changes
            .retain(|entity, _| live.contains_spawned(*entity));
    }
}

// Freeze a lease in the packet's existing immutable override table. Its last clone
// releases the pin, even when an extraction is abandoned or presented out of order.
fn mark_pending(
    mut history: ResMut<OriginHistory>,
    views: Option<ResMut<ExtractedViews>>,
    images: Option<Res<RenderImageTargets>>,
    merged: Option<Res<MergedCameraViews>>,
    snapshot: Option<ResMut<OverrideSnapshot>>,
) {
    let lease = history.lease();
    history.pending = Some(lease.clone());
    history.images.retain(|target, _| {
        images
            .as_ref()
            .is_some_and(|t| t.is_retained_target(*target))
    });
    let Some(mut views) = views else {
        return;
    };
    for view in views.as_slice() {
        if matches!(view.target, RenderTarget::Image(_)) {
            history
                .images
                .entry(view.target)
                .or_insert_with(|| lease.clone());
        }
    }
    let (Some(merged), Some(mut snapshot)) = (merged, snapshot) else {
        return;
    };
    if !merged.is_changed() || merged.cameras.is_empty() || views.captured_time().is_none() {
        return;
    }
    let generation = merged.generation;
    if snapshot.generation() != generation {
        *snapshot = OverrideSnapshot::new(generation);
    }
    let mut pins = ViewOverrides::default();
    pins.begin(generation);
    for &(view, _) in &merged.cameras {
        pins.insert(view, lease.clone());
    }
    snapshot.capture(&pins);
    views.set_overrides(snapshot.clone());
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
    #[cfg(feature = "2d")]
    pub(crate) fn window_origin(
        &self,
        window: nara_window::WindowId,
        stamp: nara_render_frame::RenderPresentationStamp,
    ) -> Option<(u64, [f64; 3])> {
        let pin = self
            .presentations
            .get(&(RenderTarget::Window(window), stamp))?;
        let sample = self.samples.iter().find(|s| *s.epoch == pin.epoch())?;
        Some((pin.epoch(), sample.before))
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
        frame: u64,
        after: [f64; 3],
        nominal: [f64; 3],
        entities: impl Iterator<Item = (Entity, [f64; 3])>,
    ) {
        let epoch = self.cursor();
        self.samples.push(Checkpoint {
            epoch: self.epoch.clone(),
            frame,
            first_frame: self.last_frame,
            before: add(after, nominal),
            prefix: self.prefix,
            changes: Default::default(),
        });
        self.last_frame = frame;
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
        let frame = ray.presentation.frame_index;
        let pinned = self
            .presentations
            .get(&(ray.target, ray.presentation))
            .map(PickOriginLease::epoch);
        let epoch = if let Some(epoch) = pinned.filter(|epoch| {
            self.samples
                .iter()
                .any(|s| *s.epoch == *epoch && s.before == presented)
        }) {
            epoch
        } else if let Some(s) = self
            .samples
            .iter()
            .find(|s| s.first_frame <= frame && s.frame > frame && s.before == presented)
        {
            *s.epoch
        } else if frame < self.last_frame
            && ray
                .presentation
                .source_generation
                .runtime_generation()
                .is_some()
        {
            return Err(PickUnavailable::RetiredOrigin);
        } else if presented == current || self.cursor() == 0 {
            self.cursor()
        } else {
            *self
                .samples
                .iter()
                .rfind(|s| s.before == presented)
                .ok_or(PickUnavailable::RetiredOrigin)?
                .epoch
        };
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
            i,
            [i as f64; 3],
            [-1.; 3],
            std::iter::once((Entity::PLACEHOLDER, [-1.; 3])),
        );
    }
    assert_eq!(h.samples.len(), 2);
    assert!(h.samples.iter().all(|s| s.changes.is_empty()));
    assert!(h.since(lease.epoch(), [-10000.; 3]).is_ok());
    drop(lease);
    h.advance(10001, [10001.; 3], [-1.; 3], std::iter::empty());
    assert!(matches!(
        h.since(0, [0.; 3]),
        Err(PickUnavailable::RetiredOrigin)
    ));
}

pub(crate) fn subtract(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] + b[axis])
}
