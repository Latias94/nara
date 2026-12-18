use nara_asset::{
    AssetProductRef, AssetServer, AssetStates, Assets, Handle, LoadState, NpakEntryKind,
};
use nara_core::AssetId;
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, EntityWorldMut, Query, Ref, Res, ResMut,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::Schema;

use crate::{
    AudioBusId, AudioClip, AudioError, AudioPlayback, AudioPlayer, SpatialAudio2d,
    mixer::validate_volume,
};

/// Authored clip and playback settings. [`AudioPlugin`](crate::AudioPlugin) resolves the clip
/// ID and installs the player on this entity. Use [`AudioPlayback`] to trigger a manual start.
/// Check cooked assets with [`AudioClip::validate_cooked`] before assigning them here. This
/// component plays static clips. Use [`crate::AudioStream`] for long Vorbis or Opus audio.
#[derive(Component, Schema, Clone, Debug, PartialEq)]
#[require(AudioPlayback)]
#[component(on_remove = remove_audio_source)]
#[schema(
    crate = "nara_reflect",
    id = "nara.AudioClipSource",
    version = 1,
    alias = "Audio Clip Source"
)]
pub struct AudioClipSource {
    #[schema(alias = "Clip", capabilities(scene, inspect, edit, asset_ref))]
    pub clip: AssetId,
    #[schema(alias = "Bus", default = AudioBusId::SFX.as_str().to_owned())]
    pub bus: String,
    #[schema(alias = "Volume", default = 1.0, range = 0.0..=2.0)]
    pub volume: f32,
    #[schema(alias = "Looping", default)]
    pub looping: bool,
    #[schema(alias = "Autoplay", default = true)]
    pub autoplay: bool,
    /// Enables 2D attenuation with an initial range of 1 to 10 scene units.
    #[schema(alias = "Spatial", default)]
    pub spatial: bool,
}

impl AudioClipSource {
    #[must_use]
    pub fn new(clip: AssetId) -> Self {
        Self {
            clip,
            bus: AudioBusId::SFX.as_str().to_owned(),
            volume: 1.0,
            looping: false,
            autoplay: true,
            spatial: false,
        }
    }

    #[must_use]
    pub fn with_bus(mut self, bus: impl Into<AudioBusId>) -> Self {
        self.bus = bus.into().as_str().to_owned();
        self
    }

    #[must_use]
    pub fn with_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }

    #[must_use]
    pub fn with_looping(mut self, looping: bool) -> Self {
        self.looping = looping;
        self
    }

    #[must_use]
    pub fn with_autoplay(mut self, autoplay: bool) -> Self {
        self.autoplay = autoplay;
        self
    }

    #[must_use]
    pub fn with_spatial(mut self, spatial: bool) -> Self {
        self.spatial = spatial;
        self
    }

    /// Visits the immediate static clip product and its required asset kind.
    pub fn visit_asset_links(
        &self,
        visit: &mut dyn FnMut(&'static str, AssetProductRef, NpakEntryKind),
    ) {
        visit(
            "clip",
            AssetProductRef::primary(self.clip),
            NpakEntryKind::Audio,
        );
    }
}

#[derive(Component)]
pub(super) struct AudioClipRequest {
    id: AssetId,
    handle: Option<Handle<AudioClip>>,
    source_generation: u64,
}

// Ownership outlives individual requests, including clip switches and mount retries.
#[derive(Component, Default)]
struct HydratedAudio {
    owns_player: bool,
    owns_spatial: bool,
    last_applied: Option<AudioPlayer>,
}

impl HydratedAudio {
    fn take(entity: &mut EntityWorldMut) -> Self {
        let mut state = entity.take::<Self>().unwrap_or_default();
        // A runtime replacement or customization adopts the generated component.
        state.owns_player &= entity.get::<AudioPlayer>() == state.last_applied.as_ref();
        state.owns_spatial &= entity.get::<SpatialAudio2d>() == Some(&SpatialAudio2d::DEFAULT);
        state
    }

    fn clear(entity: &mut EntityWorldMut) {
        let state = Self::take(entity);
        if state.owns_player {
            entity.remove::<AudioPlayer>();
        }
        if state.owns_spatial {
            entity.remove::<SpatialAudio2d>();
        }
    }

    fn apply(entity: &mut EntityWorldMut, player: AudioPlayer, spatial: bool) {
        let mut state = Self::take(entity);
        state.owns_player |= !entity.contains::<AudioPlayer>();
        state.last_applied = state.owns_player.then(|| player.clone());
        entity.insert(player);
        if !spatial && state.owns_spatial {
            entity.remove::<SpatialAudio2d>();
            state.owns_spatial = false;
        } else if spatial
            && !entity.contains::<SpatialAudio2d>()
            && !entity.contains::<crate::SpatialAudio3d>()
        {
            entity.insert(SpatialAudio2d::DEFAULT);
            state.owns_spatial = true;
        }
        entity.insert(state);
    }
}

type ClipSourceQuery = (
    Entity,
    Ref<'static, AudioClipSource>,
    &'static AudioPlayback,
    Option<&'static AudioPlayer>,
    Option<&'static mut AudioClipRequest>,
);

pub(super) fn hydrate_audio_sources(
    mut commands: Commands,
    mut server: ResMut<AssetServer>,
    clips: Res<Assets<AudioClip>>,
    states: Res<AssetStates>,
    mut sources: Query<ClipSourceQuery>,
) {
    let source_generation = server.runtime_source_generation();
    for (entity, source, playback, player, request) in &mut sources {
        let mut cached = request.filter(|request| request.id == source.clip);
        let previous = cached.as_ref().and_then(|request| request.handle);
        let remounted = cached
            .as_ref()
            .is_some_and(|request| request.source_generation != source_generation);
        let missing = previous.is_none_or(|clip| clips.get(clip).is_none());
        if remounted
            && !missing
            && let Some(cached) = &mut cached
        {
            cached.source_generation = source_generation;
        }
        let retired = missing
            && (source.is_changed() || player.is_none() || playback.needs_clip())
            && previous.is_some_and(|clip| {
                states.state(clip.id()).is_some_and(|state| {
                    matches!(state.load_state(), LoadState::Removed | LoadState::Loaded)
                })
            });
        let deferred = missing
            && previous.is_some_and(|clip| {
                states
                    .state(clip.id())
                    .is_some_and(|state| server.can_resume_deferred_load(state.load_state()))
            });
        let clip = if cached.is_none() || missing && (remounted || retired || deferred) {
            let request = if deferred && !remounted {
                // Share the queue's resident retry and retain the same transport handle.
                server.get_or_load_product(
                    AssetProductRef::primary(source.clip),
                    Some(&clips),
                    Some(&states),
                )
            } else {
                server.load_id(source.clip)
            };
            let mut entity = commands.entity(entity);
            entity.try_insert(AudioClipRequest {
                id: source.clip,
                handle: request.as_ref().ok().copied(),
                source_generation,
            });
            match request {
                Ok(clip) => clip,
                Err(error) => {
                    let same_clip = cached.is_some();
                    entity.queue_silenced(move |mut entity: EntityWorldMut| {
                        // Preserve transport state across the removal hook for the same clip.
                        let mut playback = entity
                            .get_mut::<AudioPlayback>()
                            .map(|mut playback| std::mem::take(&mut *playback))
                            .unwrap_or_default();
                        HydratedAudio::clear(&mut entity);
                        let error = AudioError::ClipLoadFailed(error.to_string());
                        if same_clip {
                            playback.fail_same_clip_request(error);
                        } else {
                            playback.fail_clip_switch(error);
                        }
                        entity.insert(playback);
                    });
                    continue;
                }
            }
        } else if let Some(clip) = previous {
            clip
        } else {
            continue;
        };

        if player.is_some() && !source.is_changed() && previous == Some(clip) {
            continue;
        }
        let mut entity = commands.entity(entity);
        let mut player = player.cloned().unwrap_or_else(|| AudioPlayer::new(clip));
        player.clip = clip;
        player.bus = AudioBusId::new(source.bus.clone());
        player.volume = source.volume;
        player.looping = source.looping;
        player.autoplay = source.autoplay;
        let spatial = source.spatial;
        entity.queue_silenced(move |mut entity: EntityWorldMut| {
            if entity.contains::<AudioClipSource>() {
                HydratedAudio::apply(&mut entity, player, spatial);
            }
        });
    }
}

pub(super) fn restart_recovered_audio_sources(
    clips: Res<Assets<AudioClip>>,
    mut sources: Query<(
        Ref<AudioClipSource>,
        &AudioClipRequest,
        &AudioPlayer,
        &mut AudioPlayback,
    )>,
) {
    for (source, request, player, mut playback) in &mut sources {
        if !source.autoplay || request.id != source.clip || request.handle != Some(player.clip) {
            continue;
        }
        let settings_changed = source.is_changed();
        let retry = match playback.error() {
            Some(AudioError::ClipLoadFailed(_)) => clips.get(player.clip).is_some(),
            Some(
                AudioError::UnknownBus(bus)
                | AudioError::SoundCapacity(bus)
                | AudioError::SoundInitialization(bus),
            ) => settings_changed && player.bus != *bus,
            Some(AudioError::MasterIsOutputOnly) => {
                settings_changed && player.bus != AudioBusId::MASTER
            }
            Some(AudioError::InvalidVolume) => {
                settings_changed && validate_volume(player.volume).is_ok()
            }
            _ => false,
        };
        if retry {
            playback.retry_after_failure();
        }
    }
}

fn remove_audio_source(mut world: DeferredWorld<'_>, context: HookContext) {
    world
        .commands()
        .entity(context.entity)
        .queue_silenced(|mut entity: EntityWorldMut| {
            if !entity.contains::<AudioClipSource>() {
                entity.remove::<AudioClipRequest>();
                HydratedAudio::clear(&mut entity);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::allocate_anonymous_handle;
    use nara_ecs::World;

    #[test]
    fn source_removal_only_cleans_up_generated_audio() {
        let mut world = World::new();
        let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let player = AudioPlayer::new(allocate_anonymous_handle().unwrap());
        let source = AudioClipSource::new(id).with_spatial(true);
        let owned = world.spawn(source.clone()).id();
        let runtime = world
            .spawn((source.clone(), player.clone(), SpatialAudio2d::DEFAULT))
            .id();
        let adopted = world.spawn(source).id();
        for entity in [owned, runtime, adopted] {
            HydratedAudio::apply(&mut world.entity_mut(entity), player.clone(), true);
            assert!(world.get::<AudioPlayer>(entity).is_some());
            assert!(world.get::<SpatialAudio2d>(entity).is_some());
        }
        world.get_mut::<AudioPlayer>(adopted).unwrap().pitch = 1.5;
        world
            .get_mut::<SpatialAudio2d>(adopted)
            .unwrap()
            .max_distance = 22.0;
        for entity in [owned, runtime, adopted] {
            world.entity_mut(entity).remove::<AudioClipSource>();
        }
        world.flush();
        for entity in [owned, runtime, adopted] {
            assert_eq!(world.get::<AudioPlayer>(entity).is_some(), entity != owned);
            assert_eq!(
                world.get::<SpatialAudio2d>(entity).is_some(),
                entity != owned
            );
            assert!(world.get::<HydratedAudio>(entity).is_none());
        }
    }
}
