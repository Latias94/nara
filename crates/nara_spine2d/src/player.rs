use crate::{SpineAsset, SpineError, SpineRenderScratch};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RealTime, SimClock, VirtualTime,
};
use nara_asset::{
    AssetLoadSet, AssetServer, AssetSlotRevision, AssetStates, Assets, Handle, image::ImageAsset,
};
use nara_ecs::{
    Component, DetectChangesMut, Entity, Local, Message, MessageWriter, Query, Res, ResMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_render_data::{DynamicGeometry2d, DynamicMesh2d};
use spine2d::{AnimationEventRecord, AnimationState, AnimationStateData, Physics, Skeleton};
use std::{collections::VecDeque, sync::Arc};

#[derive(Debug)]
pub enum SpineCommand {
    Set {
        track: usize,
        animation: String,
        looped: bool,
    },
    Add {
        track: usize,
        animation: String,
        looped: bool,
        delay: f32,
    },
    Clear(usize),
    ClearAll,
    SetEmpty {
        track: usize,
        mix: f32,
    },
    AddEmpty {
        track: usize,
        mix: f32,
        delay: f32,
    },
    SetAllEmpty {
        mix: f32,
    },
}
impl SpineCommand {
    fn apply(self, state: &mut AnimationState) -> Result<(), SpineError> {
        match self {
            Self::Add { delay, .. } | Self::AddEmpty { delay, .. } if !delay.is_finite() => {
                return Err(SpineError::InvalidDelay(delay));
            }
            Self::Set {
                track,
                animation,
                looped,
            } => {
                state.set_animation(track, animation.as_str(), looped)?;
            }
            Self::Add {
                track,
                animation,
                looped,
                delay,
            } => {
                state.add_animation(track, animation.as_str(), looped, delay)?;
            }
            Self::Clear(track) => state.clear_track(track),
            Self::ClearAll => state.clear_tracks(),
            Self::SetEmpty { track, mix } => {
                state.set_empty_animation(track, mix)?;
            }
            Self::AddEmpty { track, mix, delay } => {
                state.add_empty_animation(track, mix, delay)?;
            }
            Self::SetAllEmpty { mix } => state.set_empty_animations(mix)?,
        }
        Ok(())
    }
}

/// Dispatch order is preserved within each player, including across fixed ticks.
#[derive(Message, Debug)]
pub struct SpineEvent {
    pub entity: Entity,
    pub record: AnimationEventRecord,
}
#[derive(Message, Debug)]
pub struct SpineFailure {
    pub entity: Entity,
    pub error: SpineError,
}

// Snapshot identity distinguishes our last successful publication from a host
// replacement, even when two meshes happen to have the same revision number.
struct MeshPublication {
    previous: DynamicMesh2d,
    published: Arc<DynamicGeometry2d>,
}
impl MeshPublication {
    fn owns(&self, mesh: &DynamicMesh2d) -> bool {
        std::ptr::eq(self.published.as_ref(), &**mesh)
    }
}

fn restore_mesh(mut world: DeferredWorld<'_>, context: HookContext) {
    if let Some(publication) = world
        .get_mut::<SpinePlayer>(context.entity)
        .and_then(|mut player| player.publication.take())
        && let Some(mut mesh) = world.get_mut::<DynamicMesh2d>(context.entity)
        && publication.owns(&mesh)
    {
        *mesh = publication.previous;
    }
}

/// Publishes into the required mesh while attached. Removing or replacing the
/// player restores the previous snapshot (empty for an auto-added mesh) unless
/// the host has since written its own geometry. A missing mesh suspends only
/// publication and reports [`SpineError::MissingMesh`] until reinserted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpinePublishMode {
    #[default]
    EveryStep,
    /// Publish only the final fixed pose in PostUpdate. Simulation and events still run each tick.
    Coalesced,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum ZeroDeltaWork {
    None,
    Definite,
    ConditionalInnerMix,
}

#[derive(Component)]
#[require(DynamicMesh2d)]
#[component(on_discard = restore_mesh)]
pub struct SpinePlayer {
    /// Requested clock. Changes after the frame-start latch take effect on the
    /// next host frame, even when this frame has no fixed steps.
    pub clock: SimClock,
    frame_clock: Option<(u64, SimClock)>,
    publication: Option<MeshPublication>,
    source: Option<(Handle<SpineAsset>, Option<AssetSlotRevision>)>,
    bindings_dirty: bool,
    pose_dirty: bool,
    held_mix_quiescent: bool,
    pose_revision: u64,
    published_mesh_revision: u64,
    publish_attempted: bool,
    publish_mode: SpinePublishMode,
    asset: SpineAsset,
    skeleton: Skeleton,
    state: AnimationState,
    mix_data_edited: bool,
    commands: VecDeque<SpineCommand>,
    events: Vec<AnimationEventRecord>,
}
impl SpinePlayer {
    pub fn new(asset: SpineAsset, clock: SimClock) -> Self {
        let mut skeleton = Skeleton::new(asset.data().clone());
        skeleton.update_world_transform(Physics::Pose);
        let state = AnimationState::new(AnimationStateData::new(asset.data().clone()));
        Self {
            clock,
            frame_clock: None,
            publication: None,
            source: None,
            bindings_dirty: false,
            pose_dirty: true,
            held_mix_quiescent: false,
            pose_revision: 0,
            published_mesh_revision: 0,
            publish_attempted: false,
            publish_mode: SpinePublishMode::EveryStep,
            asset,
            skeleton,
            state,
            mix_data_edited: false,
            commands: VecDeque::new(),
            events: Vec::new(),
        }
    }
    pub fn with_publish_mode(mut self, mode: SpinePublishMode) -> Self {
        self.publish_mode = mode;
        self
    }
    pub fn pose_revision(&self) -> u64 {
        self.pose_revision
    }
    /// Last pose revision successfully converted to geometry.
    pub fn published_mesh_revision(&self) -> u64 {
        self.published_mesh_revision
    }
    /// Follow a resident slot, retaining the current pose while the slot is unavailable.
    /// Reloads preserve skeleton placement and tint, named tracks and skin, mix durations
    /// and queued commands. Active mix chains and internal queued entries are discarded.
    pub fn with_source_handle(mut self, handle: Handle<SpineAsset>) -> Self {
        self.source = Some((handle, None));
        self
    }

    fn reloaded_mix_data(&self, asset: &SpineAsset) -> Result<AnimationStateData, SpineError> {
        let mut data = AnimationStateData::new(asset.data().clone());
        let old = self.state.data();
        let default = old.default_mix();
        data.set_default_mix(default)?;
        if !self.mix_data_edited {
            return Ok(data);
        }
        // spine2d only exposes lookups with fallback. A different fallback on a copy
        // distinguishes explicit overrides equal to the old default from missing pairs.
        let mut probe = old.clone();
        probe.set_default_mix(if default == 0. { 1. } else { 0. })?;
        let names: Vec<_> = asset
            .data()
            .animations()
            .iter()
            .map(|a| a.name())
            .filter(|name| self.asset.data().find_animation(name).is_some())
            .collect();
        for &from in &names {
            for &to in &names {
                let duration = old.mix_by_name(from, to);
                if duration != default || probe.mix_by_name(from, to) == duration {
                    data.set_mix(from, to, duration)?;
                }
            }
        }
        Ok(data)
    }

    fn replace_export(&mut self, asset: SpineAsset) -> Result<(), SpineError> {
        let mut skeleton = Skeleton::new(asset.data().clone());
        skeleton.set_position(self.skeleton.x(), self.skeleton.y());
        skeleton.set_y_down(self.skeleton.is_y_down());
        skeleton.set_scale(self.skeleton.scale_x(), self.skeleton.raw_scale_y());
        skeleton.set_color(self.skeleton.color());
        if let Some(skin) = self.skeleton.skin()
            && asset.data().find_skin(skin.name()).is_some()
        {
            skeleton.set_skin(skin.name())?;
        }
        let mut state = AnimationState::new(self.reloaded_mix_data(&asset)?);
        state.set_time_scale(self.time_scale());
        for track in self.state.tracks().flatten() {
            let Some(entry) = track.entry(&self.state) else {
                continue;
            };
            let name = entry.animation().name();
            if entry.is_empty_animation() || asset.data().find_animation(name).is_none() {
                continue;
            }
            let restored = state.set_animation(entry.track_index(), name, entry.looped())?;
            restored.set_track_time(&mut state, entry.track_time());
            restored.set_time_scale(&mut state, entry.time_scale());
        }
        // Sample silently so the next tick does not replay events before the restored time.
        state.try_apply(&mut skeleton)?;
        skeleton.update_world_transform(Physics::Pose);
        self.skeleton = skeleton;
        self.state = state;
        self.asset = asset;
        self.pose_dirty = true;
        self.held_mix_quiescent = false;
        Ok(())
    }

    pub fn asset(&self) -> &SpineAsset {
        &self.asset
    }
    fn clock_for_frame(&mut self, frame: u64) -> SimClock {
        if let Some((latched, clock)) = self.frame_clock
            && latched == frame
        {
            return clock;
        }
        self.frame_clock = Some((frame, self.clock));
        self.clock
    }

    fn owns_mesh(&self, mesh: &DynamicMesh2d) -> bool {
        self.publication.as_ref().is_some_and(|p| p.owns(mesh))
    }

    fn classify_zero_delta_work(&self) -> ZeroDeltaWork {
        if self.state.pending_event_count() > 0 {
            return ZeroDeltaWork::Definite;
        }
        let mut conditional_inner_mix = false;
        for track in self.state.tracks().flatten() {
            let Some(entry) = track.entry(&self.state) else {
                return ZeroDeltaWork::Definite;
            };
            if entry.delay() > 0.0 {
                continue;
            }
            if !entry.was_applied() || track.is_next_ready(&self.state) {
                return ZeroDeltaWork::Definite;
            }
            let mut to = track;
            let mut has_mixing_from = false;
            let mut all_mixes_complete = true;
            let mut any_mix_complete = false;
            while let Some(from) = to.mixing_from(&self.state) {
                has_mixing_from = true;
                let Some(to_entry) = to.entry(&self.state) else {
                    return ZeroDeltaWork::Definite;
                };
                let mix_complete = to_entry.mix_time() >= to_entry.mix_duration();
                if mix_complete && to_entry.mix_duration() == 0.0 {
                    return ZeroDeltaWork::Definite;
                }
                all_mixes_complete &= mix_complete;
                any_mix_complete |= mix_complete;
                to = from;
            }
            if has_mixing_from {
                if all_mixes_complete {
                    return ZeroDeltaWork::Definite;
                }
                if any_mix_complete {
                    conditional_inner_mix = true;
                }
            } else if track.next(&self.state).is_none() && entry.track_time() >= entry.track_end() {
                // spine2d clears any track (looped or non-looped) once applied
                // mixed_out at or past track_end; normal animations default to
                // track_end == f32::MAX while empty animations use mix_duration.
                return ZeroDeltaWork::Definite;
            }
        }
        if conditional_inner_mix && !self.held_mix_quiescent {
            ZeroDeltaWork::ConditionalInnerMix
        } else {
            ZeroDeltaWork::None
        }
    }

    fn mixing_link_count(&self) -> usize {
        let mut count = 0;
        for track in self.state.tracks().flatten() {
            let mut to = track;
            while let Some(from) = to.mixing_from(&self.state) {
                count += 1;
                to = from;
            }
        }
        count
    }

    fn has_pending_zero_delta_transition(&self) -> bool {
        self.classify_zero_delta_work() != ZeroDeltaWork::None
    }

    fn needs_step(&self, delta: f32) -> bool {
        !delta.is_finite()
            || delta < 0.0
            || delta * self.time_scale() != 0.0
            || self.pose_dirty
            || !self.commands.is_empty()
            || self.pose_revision == 0
            || self.has_pending_zero_delta_transition()
    }

    fn needs_publish(&self, mesh: Option<&DynamicMesh2d>) -> bool {
        self.pose_revision > 0
            && (self.bindings_dirty
                || self.published_mesh_revision != self.pose_revision
                || !mesh.is_some_and(|mesh| self.owns_mesh(mesh)))
    }

    fn publish(
        &mut self,
        scratch: &mut SpineRenderScratch,
        mesh: Option<&mut DynamicMesh2d>,
    ) -> Result<(), SpineError> {
        let Some(mesh) = mesh else {
            self.publication = None;
            return Err(SpineError::MissingMesh);
        };
        if self.publication.as_ref().is_some_and(|p| !p.owns(mesh)) {
            self.publication = None;
        }
        let previous = self.publication.is_none().then(|| mesh.clone());
        scratch.sync(self, mesh)?;
        self.bindings_dirty = false;
        self.published_mesh_revision = self.pose_revision;
        let published = mesh.snapshot();
        if let Some(previous) = previous {
            self.publication = Some(MeshPublication {
                previous,
                published,
            });
        } else if let Some(publication) = &mut self.publication {
            publication.published = published;
        }
        Ok(())
    }
    pub fn skeleton(&self) -> &Skeleton {
        &self.skeleton
    }
    pub fn skeleton_mut(&mut self) -> &mut Skeleton {
        self.pose_dirty = true;
        &mut self.skeleton
    }
    pub fn state(&self) -> &AnimationState {
        &self.state
    }
    #[cfg(all(test, feature = "json"))]
    pub(crate) fn state_mut(&mut self) -> &mut AnimationState {
        &mut self.state
    }
    pub fn time_scale(&self) -> f32 {
        self.state.time_scale()
    }
    pub fn set_time_scale(&mut self, scale: f32) -> Result<(), SpineError> {
        if !scale.is_finite() || scale < 0. {
            return Err(SpineError::InvalidTimeScale(scale));
        }
        self.state.set_time_scale(scale);
        Ok(())
    }
    /// Sets the fallback mix duration between animation pairs without marking
    /// per-pair mix overrides as edited (preserving $O(1)$ hot-reload).
    pub fn set_default_mix(&mut self, duration: f32) -> Result<(), SpineError> {
        self.state.data_mut().set_default_mix(duration)?;
        self.pose_dirty = true;
        Ok(())
    }
    pub fn mix_data_mut(&mut self) -> spine2d::AnimationStateDataMut<'_> {
        self.mix_data_edited = true;
        self.pose_dirty = true;
        self.state.data_mut()
    }
    pub fn queue(&mut self, command: SpineCommand) {
        self.pose_dirty = true;
        self.commands.push_back(command);
    }
    pub fn set_animation(&mut self, track: usize, animation: impl Into<String>, looped: bool) {
        self.queue(SpineCommand::Set {
            track,
            animation: animation.into(),
            looped,
        });
    }
    pub fn add_animation(
        &mut self,
        track: usize,
        animation: impl Into<String>,
        looped: bool,
        delay: f32,
    ) {
        self.queue(SpineCommand::Add {
            track,
            animation: animation.into(),
            looped,
            delay,
        });
    }
    pub fn clear_track(&mut self, track: usize) {
        self.queue(SpineCommand::Clear(track));
    }
    pub fn set_empty_animation(&mut self, track: usize, mix: f32) {
        self.queue(SpineCommand::SetEmpty { track, mix });
    }

    /// Consume through the first failure, preserving the unattempted tail for
    /// the next tick. Even a failed step delivers all prior notifications.
    pub fn step(
        &mut self,
        delta: f32,
        emit: impl FnMut(AnimationEventRecord),
    ) -> Result<(), SpineError> {
        if !delta.is_finite() || delta < 0. {
            return Err(SpineError::InvalidDelta(delta));
        }
        let scaled_delta = delta * self.state.time_scale();
        if !scaled_delta.is_finite() || scaled_delta < 0. {
            return Err(SpineError::InvalidDelta(scaled_delta));
        }
        let result = self.advance(delta, scaled_delta);
        self.events.drain(..).for_each(emit);
        result
    }
    fn advance(&mut self, delta: f32, scaled_delta: f32) -> Result<(), SpineError> {
        let had_mutations = self.pose_dirty || !self.commands.is_empty();
        let probe_links = if scaled_delta == 0.0
            && !had_mutations
            && self.classify_zero_delta_work() == ZeroDeltaWork::ConditionalInnerMix
        {
            Some(self.mixing_link_count())
        } else {
            None
        };
        if scaled_delta != 0.0 || had_mutations {
            self.held_mix_quiescent = false;
        }
        self.state.capture_events(&mut self.events, |state| {
            while let Some(command) = self.commands.pop_front() {
                command.apply(state)?;
            }
            Ok::<(), SpineError>(())
        })?;
        self.state.update_with_events(delta, &mut self.events);
        self.state
            .try_apply_with_events(&mut self.skeleton, &mut self.events)?;
        self.skeleton.update(scaled_delta);
        self.skeleton.update_world_transform(Physics::Update);
        self.pose_revision += 1;
        self.pose_dirty = false;
        if let Some(before_links) = probe_links
            && self.mixing_link_count() == before_links
        {
            self.held_mix_quiescent = true;
        }
        Ok(())
    }
}

/// Order socket consumers after this set in FixedUpdate or Update.
#[derive(SystemSet, Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub struct SpineUpdateSet;

pub struct Spine2dPlugin;
impl Plugin for Spine2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECL: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.spine2d"), PluginCategory::Runtime);
        &DECL
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<Assets<SpineAsset>>()?;
        #[cfg(feature = "binary")]
        if let Some(server) = app.world().get_resource::<AssetServer>()
            && !server.loader_registry().contains::<SpineAsset>()
        {
            use nara_asset::AssetAppExt;
            app.register_asset_loader(crate::SpineAssetLoader)?;
        }
        app.add_systems(
            CoreStage::TaskUpdate,
            sync_sources.after(AssetLoadSet::Publish),
        )?;
        app.init_resource::<MeshPublishFrame>()?
            .add_systems(CoreStage::PostUpdate, publish_dirty_meshes::<true>)?
            .add_systems(
                nara_app::FrameCleanup,
                publish_dirty_meshes::<false>.in_set(nara_app::FrameCleanupSet::Prepare),
            )?
            .add_message::<SpineEvent>()?
            .add_message::<SpineFailure>()?
            .add_systems(CoreStage::First, latch_clocks)?
            .add_systems(
                CoreStage::FixedUpdate,
                advance_players::<true>.in_set(SpineUpdateSet),
            )?
            .add_systems(
                CoreStage::Update,
                advance_players::<false>.in_set(SpineUpdateSet),
            )?;
        Ok(())
    }
}
#[derive(Default, nara_ecs::Resource)]
struct MeshPublishFrame(bool);

fn publish_dirty_meshes<const BEFORE_EXTRACT: bool>(
    mut players: Query<(Entity, &mut SpinePlayer, Option<&mut DynamicMesh2d>)>,
    mut scratch: Local<SpineRenderScratch>,
    mut failures: MessageWriter<SpineFailure>,
    mut completed: nara_ecs::ResMut<MeshPublishFrame>,
) {
    if std::mem::replace(&mut completed.0, BEFORE_EXTRACT) && !BEFORE_EXTRACT {
        return;
    }
    for (entity, mut player, mut mesh) in &mut players {
        let attempted = std::mem::take(&mut player.publish_attempted);
        // Source changes and host mesh replacements can arrive on a frame without
        // a fixed step, in either mode. Skip re-publishing if `EveryStep` already
        // attempted publication in this frame.
        if !attempted
            && player.needs_publish(mesh.as_deref())
            && let Err(error) = player.publish(&mut scratch, mesh.as_deref_mut())
        {
            failures.write(SpineFailure { entity, error });
        }
    }
}

#[derive(Default)]
struct PageCache {
    entries: std::collections::HashMap<usize, BoundPages>,
    step: u64,
}
struct BoundPages {
    asset: SpineAsset,
    generation: u64,
    step: u64,
    revisions: Vec<(Handle<ImageAsset>, Option<AssetSlotRevision>)>,
}
impl PageCache {
    fn resolve(
        &mut self,
        asset: &SpineAsset,
        server: &mut AssetServer,
        images: Option<&Assets<ImageAsset>>,
        states: Option<&AssetStates>,
    ) -> Result<SpineAsset, SpineError> {
        let key = asset.page_source();
        let generation = server.runtime_source_generation();
        let revision = |h| images.map(|images| images.slot_revision(h));
        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.step == self.step {
                return Ok(entry.asset.clone());
            }
            let mut current = entry.generation == generation;
            for (product, &(handle, previous)) in asset.page_products().zip(&entry.revisions) {
                if !current || revision(handle) != previous {
                    current = false;
                    break;
                }
                // Recheck demand once per export. A deferred page may become loadable
                // without a slot revision or a new source generation.
                current = server.get_or_load_product(product, images, states)? == handle;
            }
            if current {
                entry.step = self.step;
                return Ok(entry.asset.clone());
            }
        }
        let mut revisions = Vec::new();
        let bound = asset.bind_images(|product| {
            let handle = server.get_or_load_product(product, images, states)?;
            revisions.push((handle, revision(handle)));
            Ok(handle)
        })?;
        self.entries.insert(
            key,
            BoundPages {
                asset: bound.clone(),
                generation,
                step: self.step,
                revisions,
            },
        );
        Ok(bound)
    }
}
fn sync_sources(
    mut cache: Local<PageCache>,
    assets: Res<Assets<SpineAsset>>,
    mut server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
    mut players: Query<(Entity, &mut SpinePlayer)>,
    mut failures: MessageWriter<SpineFailure>,
) {
    cache.step += 1;
    for (entity, mut player) in &mut players {
        let changed = player.source.and_then(|(handle, previous)| {
            let revision = assets.slot_revision(handle);
            if previous == Some(revision) {
                return None;
            }
            Some((handle, revision, assets.get(handle)?))
        });
        if changed.is_none() && server.is_none() {
            continue;
        }
        let asset = changed.map_or(&player.asset, |(_, _, asset)| asset);
        let same = player.asset.same_export(asset);
        let candidate = match server.as_deref_mut() {
            Some(server) => cache.resolve(asset, server, images.as_deref(), states.as_deref()),
            None => Ok(asset.clone()),
        };
        let result = candidate.and_then(|asset| {
            if same {
                if !player.asset.same_pages(&asset)
                    || player.asset.page_source() != asset.page_source()
                {
                    player.asset.rebind_pages(asset);
                    player.bindings_dirty = true;
                    player.publish_attempted = false;
                }
                Ok(())
            } else {
                player.replace_export(asset).map(|()| {
                    player.pose_revision += 1;
                    player.publish_attempted = false;
                })
            }
        });
        if let Err(error) = result {
            failures.write(SpineFailure { entity, error });
            continue;
        }

        if let Some((handle, revision, _)) = changed {
            player.source = Some((handle, Some(revision)));
        }
    }
    let step = cache.step;
    cache.entries.retain(|_, e| e.step == step);
}

fn latch_clocks(real: Res<RealTime>, mut players: Query<&mut SpinePlayer>) {
    for mut player in &mut players {
        player.bypass_change_detection().clock_for_frame(real.frame);
    }
}
fn advance_players<const FIXED: bool>(
    fixed: Res<FixedTime>,
    real: Res<RealTime>,
    scaled: Res<VirtualTime>,
    mut players: Query<(Entity, &mut SpinePlayer, Option<&mut DynamicMesh2d>)>,
    mut scratch: Local<SpineRenderScratch>,
    mut events: MessageWriter<SpineEvent>,
    mut failures: MessageWriter<SpineFailure>,
) {
    for (entity, mut player, mut mesh) in &mut players {
        // Also latch players spawned after First and exact fixed-only frames.
        let clock = player.bypass_change_detection().clock_for_frame(real.frame);
        if (clock == SimClock::Fixed) != FIXED {
            continue;
        }
        let delta = match clock {
            SimClock::Fixed => fixed.delta_seconds(),
            SimClock::Real => real.delta_seconds(),
            SimClock::Virtual => scaled.delta_seconds(),
        };
        let mut result = Ok(());
        if player.needs_step(delta) {
            result = player.step(delta, |record| {
                events.write(SpineEvent { entity, record });
            });
        }
        if result.is_ok()
            && !(FIXED && player.publish_mode == SpinePublishMode::Coalesced)
            && player.needs_publish(mesh.as_deref())
        {
            player.publish_attempted = true;
            result = player.publish(&mut scratch, mesh.as_deref_mut());
        }
        if let Err(error) = result {
            failures.write(SpineFailure { entity, error });
        }
    }
}
