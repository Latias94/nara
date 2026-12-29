use super::*;
use nara_app::FixedBytes;
use std::sync::Arc;

/// A fixed-only catalog. Handles are local lookup keys, content and authored
/// entity identities are the canonical rollback inputs. Strict property tracks
/// require the native Transform writer and the rollback runner's spatial capture.
/// Schema fallbacks and custom writers do not inherit that coverage. Attach a unique
/// EntityIdentity to each player, including code-first players.
pub struct StrictTimelinePlugin(Arc<Assets<TimelineAsset>>);

impl StrictTimelinePlugin {
    pub fn new(entries: impl IntoIterator<Item = (Handle<TimelineAsset>, TimelineAsset)>) -> Self {
        let mut assets = Assets::default();
        for (handle, asset) in entries {
            assets.insert(handle, asset);
        }
        Self(Arc::new(assets))
    }
}

#[derive(Resource)]
pub(super) struct Catalog(Arc<Assets<TimelineAsset>>);

pub(super) fn assets(world: &World) -> &Assets<TimelineAsset> {
    world
        .get_resource::<Catalog>()
        .map_or_else(|| world.resource::<Assets<TimelineAsset>>(), |c| &*c.0)
}

impl Plugin for StrictTimelinePlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: LazyLock<PluginDeclaration> = LazyLock::new(|| {
            PluginDeclaration::new(TIMELINE_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
        });
        &DECLARATION
    }
    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.insert_resource(Catalog(self.0.clone()))?
            .init_resource::<crate::PropertyAppliers>()?
            .init_resource::<TimelineOutputs>()?
            .init_resource::<Staged>()?;
        install_fixed(app)?;
        app.on_fixed_commit(publish);
        Ok(())
    }
}

/// The restore generation invalidates abandoned batches, never a replayed occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimelineOccurrence {
    pub source: EntityUuid,
    pub incarnation: u32,
    /// u32::MAX denotes sequence completion.
    pub track_index: u32,
    /// Activation boundaries use 2*i and 2*i+1. Initial activation uses u32::MAX.
    pub marker_index: u32,
    pub repeat_crossing_ordinal: u64,
}

#[derive(Clone, Debug)]
pub enum TimelineOutput {
    Signal(TimelineSignalEvent),
    AudioCue(TimelineAudioCueEvent),
    CameraCut(TimelineCameraCutEvent),
    Activation(TimelineActivationEvent),
    Finished(TimelineFinished),
}

/// The last successful fixed tick. Collect after stepping and publish to the
/// host only if the entire replay operation succeeds. Pair with FixedRestoreGeneration.
#[derive(Clone, Default, Resource)]
pub struct TimelineOutputs {
    pub(super) tick: u64,
    pub(super) events: Vec<(TimelineOccurrence, TimelineOutput)>,
}
fn encode_target(out: &mut FixedBytes<'_>, target: &TimelineTarget) {
    match target {
        TimelineTarget::SelfEntity => out.tag(0),
        TimelineTarget::EntityUuid(id) => {
            out.tag(1);
            out.bytes(id.as_uuid().as_bytes());
        }
        TimelineTarget::Named(name) => {
            out.tag(2);
            out.text(name);
        }
    }
}

impl TimelineOutputs {
    #[must_use]
    pub fn tick(&self) -> u64 {
        self.tick
    }
    #[must_use]
    pub fn events(&self) -> &[(TimelineOccurrence, TimelineOutput)] {
        &self.events
    }
    pub(super) fn encode(&self, out: &mut FixedBytes<'_>) {
        out.u64(self.tick);
        out.len_prefix(self.events.len());
        for (id, event) in &self.events {
            out.bytes(id.source.as_uuid().as_bytes());
            out.u64(id.incarnation.into());
            out.u64(id.track_index.into());
            out.u64(id.marker_index.into());
            out.u64(id.repeat_crossing_ordinal);
            // Keep the committed payload in the digest even when a later system
            // switches or removes the player before the checkpoint is captured.
            match event {
                TimelineOutput::Signal(e) => {
                    out.tag(0);
                    out.text(&e.track);
                    out.f32(e.marker.time_secs);
                    out.text(&e.marker.name);
                    out.option(e.marker.payload.as_deref(), |o, p| o.text(p));
                }
                TimelineOutput::AudioCue(e) => {
                    out.tag(1);
                    out.f32(e.marker.time_secs);
                    out.bytes(e.marker.clip.as_uuid().as_bytes());
                    out.text(&e.marker.bus);
                    out.f32(e.marker.volume);
                    out.f32(e.marker.pitch);
                    encode_target(out, &e.marker.target);
                    out.option(e.target, |o, t| o.entity(t));
                }
                TimelineOutput::CameraCut(e) => {
                    out.tag(2);
                    out.f32(e.marker.time_secs);
                    out.f32(e.marker.blend_secs);
                    encode_target(out, &e.marker.camera);
                    out.option(e.camera, |o, t| o.entity(t));
                }
                TimelineOutput::Activation(e) => {
                    out.tag(3);
                    out.entity(e.target);
                    out.flag(e.active);
                    out.f64(e.time_secs);
                }
                TimelineOutput::Finished(e) => {
                    out.tag(4);
                    out.f64(e.time_secs);
                }
            }
        }
    }
}

#[derive(Resource, Default)]
pub(super) struct Staged(pub(super) Vec<(TimelineOccurrence, TimelineOutput)>);

pub(super) fn reset(world: &mut World) {
    if let Some(mut staged) = world.get_resource_mut::<Staged>() {
        staged.0.clear();
    }
}
fn publish(world: &mut World) {
    let tick = world.resource::<FixedTime>().tick();
    let events = std::mem::take(&mut world.resource_mut::<Staged>().0);
    *world.resource_mut::<TimelineOutputs>() = TimelineOutputs { tick, events };
}

impl PendingStep {
    pub(super) fn emit(
        &self,
        world: &mut World,
        track_index: u32,
        marker_index: u32,
        event: TimelineOutput,
    ) {
        let clock = self.controls.clock;
        if let Some(source) = self.source {
            let Some(mut player) = world.get_mut::<TimelinePlayer>(self.entity) else {
                return;
            };
            let next = player
                .ordinals
                .entry((track_index, marker_index))
                .or_default();
            let id = TimelineOccurrence {
                source,
                incarnation: self.controls.incarnation,
                track_index,
                marker_index,
                repeat_crossing_ordinal: *next,
            };
            *next += 1;
            world.resource_mut::<Staged>().0.push((id, event));
        } else {
            match event {
                TimelineOutput::Signal(e) => crate::events::emit(world, clock, e),
                TimelineOutput::AudioCue(e) => crate::events::emit(world, clock, e),
                TimelineOutput::CameraCut(e) => crate::events::emit(world, clock, e),
                TimelineOutput::Activation(e) => crate::events::emit(world, clock, e),
                TimelineOutput::Finished(e) => crate::events::emit(world, clock, e),
            }
        }
    }
}

/// Winning timeline claim, including a claim that currently enables the target.
#[must_use]
pub fn timeline_activation_owner(world: &World, target: Entity) -> Option<Entity> {
    world
        .get_resource::<TimelineRuntime>()?
        .activations
        .owner(world, target)
}
