use crate::{SpineAsset, SpineError, SpineRenderScratch};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RealTime, SimClock, VirtualTime,
};
use nara_ecs::{
    Component, DetectChangesMut, Entity, Local, Message, MessageWriter, Query, Res,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
    schedule::{IntoScheduleConfigs, SystemSet},
};
use nara_render_data::{DynamicGeometry2d, DynamicMesh2d};
use spine2d::{
    AnimationEventRecord, AnimationState, AnimationStateData, AnimationStateEvent, Physics,
    Skeleton, TrackEntryHandle,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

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
#[derive(Component)]
#[require(DynamicMesh2d)]
#[component(on_discard = restore_mesh)]
pub struct SpinePlayer {
    /// Requested clock. Changes after the frame-start latch take effect on the
    /// next host frame, even when this frame has no fixed steps.
    pub clock: SimClock,
    frame_clock: Option<(u64, SimClock)>,
    publication: Option<MeshPublication>,
    asset: SpineAsset,
    skeleton: Skeleton,
    state: AnimationState,
    commands: VecDeque<SpineCommand>,
    events: Arc<Mutex<Vec<AnimationEventRecord>>>,
}
impl SpinePlayer {
    pub fn new(asset: SpineAsset, clock: SimClock) -> Self {
        let mut skeleton = Skeleton::new(asset.data().clone());
        skeleton.update_world_transform(Physics::Pose);
        let mut state = AnimationState::new(AnimationStateData::new(asset.data().clone()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        // Commands drain synchronously. Snapshot while the handle is still live,
        // including Dispose, and use the same listener for update and apply.
        state.set_listener(
            move |state: &mut AnimationState,
                  entry: TrackEntryHandle,
                  event: &AnimationStateEvent| {
                if let Some(track) = entry.entry(state) {
                    sink.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(AnimationEventRecord {
                            track_index: track.track_index(),
                            animation: track.animation_arc().clone(),
                            entry,
                            event: event.clone(),
                        });
                }
            },
        );
        Self {
            clock,
            frame_clock: None,
            publication: None,
            asset,
            skeleton,
            state,
            commands: VecDeque::new(),
            events,
        }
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
        &mut self.skeleton
    }
    pub fn state(&self) -> &AnimationState {
        &self.state
    }
    pub fn mix_data_mut(&mut self) -> spine2d::AnimationStateDataMut<'_> {
        self.state.data_mut()
    }
    pub fn queue(&mut self, command: SpineCommand) {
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
        let result = self.advance(delta);
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .for_each(emit);
        result
    }
    fn advance(&mut self, delta: f32) -> Result<(), SpineError> {
        while let Some(command) = self.commands.pop_front() {
            command.apply(&mut self.state)?;
        }
        self.state.update(delta);
        self.state.try_apply(&mut self.skeleton)?;
        self.skeleton.update(delta);
        self.skeleton.update_world_transform(Physics::Update);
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
        app.add_message::<SpineEvent>()?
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
        let result = player
            .step(delta, |record| {
                events.write(SpineEvent { entity, record });
            })
            .and_then(|()| player.publish(&mut scratch, mesh.as_deref_mut()));
        if let Err(error) = result {
            failures.write(SpineFailure { entity, error });
        }
    }
}
