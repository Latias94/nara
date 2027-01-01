use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime, RuntimeTimeSettings, VirtualTime,
};
use nara_asset::{ASSET_PLUGIN_ID, AssetAppExt, AssetLoader, AssetServer, RuntimeAssetSource};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, SystemSet, resource_exists};
use nara_scene::spatial::{SpatialFixedSet, SpatialSet};

use crate::{
    AudioClipLoader, AudioClockMode, AudioMixLoader, AudioMixer, AudioOcclusion, AudioOcclusion3d,
    AudioStreamPlayer,
    player::{sync_player_clocks, update_gameplay_players, update_realtime_players},
    setup_audio,
    source::{hydrate_audio_sources, restart_recovered_audio_sources},
    stream::{sync_stream_clocks, update_gameplay_streams, update_realtime_streams},
};

pub const AUDIO_PLUGIN_ID: PluginId = PluginId::new("nara.audio");
const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(AUDIO_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);

/// Gameplay audio player updates in fixed-step finalization, after [`SpatialSet::PostRebaseRefresh`].
/// Realtime audio player updates in [`CoreStage::Last`] use the latest propagated poses.
/// Order obstruction producers before this set in the relevant schedule.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub struct AudioSpatialSet;

/// Queue score changes before this set in CoreStage::Last.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub enum MusicDeckSet {
    Start,
}

/// Installs the shared mixer. Gameplay clip players run in fixed-step finalization.
/// Realtime clip players continue in late frame updates (`CoreStage::Last`) while paused.
///
/// Insert a [`crate::MusicDeck`] resource to run an interactive score on the realtime BGM bus.
/// The default runs with a deterministic mock clock. [`AudioPlugin::device`] selects the
/// default output device when available and keeps mock playback available when it cannot open.
/// In a browser, a user gesture resumes Web Audio when autoplay is blocked.
/// When `AssetPlugin` is installed, it also registers the clip and mix loaders. Install
/// `AssetPlugin` first to load these assets synchronously during app setup.
/// With the `scene-runtime` feature, install `ScenePlugin` first to load scenes containing
/// authored clip sources during app setup.
/// `SpatialPlugin` propagates poses for parented 2D and 3D audio.
/// Reverb zones use named sends configured on
/// the mixer. [`crate::AudioDopplerSettings`] controls Doppler, and [`AudioOcclusion3d`] applies
/// the obstruction supplied by gameplay to individual spatial voices.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioPlugin {
    device: bool,
}

/// Stable definitions let identical plugin groups share the same mixer.
pub fn plugin(device: bool) -> nara_app::PluginDefinition {
    use nara_app::{PluginDefinition, PluginDefinitionId};
    if device {
        PluginDefinition::infallible(
            PluginDefinitionId::new("nara.audio.default-device", 1),
            [],
            AudioPlugin::device,
        )
    } else {
        PluginDefinition::for_default::<AudioPlugin>()
    }
}

impl AudioPlugin {
    pub const fn new() -> Self {
        Self::mock()
    }

    pub const fn id() -> PluginId {
        AUDIO_PLUGIN_ID
    }

    pub const fn mock() -> Self {
        Self::with_device(false)
    }

    pub const fn device() -> Self {
        Self::with_device(true)
    }

    pub const fn with_device(device: bool) -> Self {
        Self { device }
    }
}

impl Plugin for AudioPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        let mixer = if self.device {
            AudioMixer::new().and_then(|mut mixer| {
                mixer.set_mastering_profile(crate::MasteringProfile::ProductionSafe)?;
                Ok(mixer)
            })
        } else {
            AudioMixer::mock()
        };
        let mixer = mixer.map_err(|error| PluginError::SetupFailed {
            plugin: AUDIO_PLUGIN_ID,
            message: error.to_string(),
        })?;
        app.register_close_participant(
            nara_app::RuntimeCloseParticipantId::new("nara.audio"),
            crate::mixer::AudioClose::default(),
        )?;
        setup_audio(app.world_mut()?, mixer);
        app.world_mut()?
            .init_resource::<nara_app::PlatformLifecycleBridge>();
        app.register_fixed_checkpoint_for_plugin::<crate::AudioPlayer>(AUDIO_PLUGIN_ID)
            .map_err(|error| PluginError::SetupFailed {
                plugin: AUDIO_PLUGIN_ID,
                message: error.to_string(),
            })?;
        register_loaders(app)?;
        register_schemas(app)?;
        #[cfg(feature = "scene-runtime")]
        nara_scene::register_scene_dependency_kinds::<crate::AudioClipSource>(
            app,
            |source, visit| {
                source.visit_asset_links(visit);
            },
        )?;
        app.add_systems(
            CoreStage::First,
            (
                crate::profile::govern_pcm,
                sync_gameplay_pause,
                sync_player_clocks,
                sync_stream_clocks,
            ),
        )?;
        app.add_systems(
            CoreStage::FixedUpdate,
            (
                hydrate_audio_sources
                    .in_set(SpatialFixedSet::HydrateAudioSources)
                    .run_if(resource_exists::<RuntimeAssetSource>)
                    .run_if(nara_ecs::not(resource_exists::<nara_app::FixedSimulation>)),
                advance_gameplay_clock
                    .in_set(SpatialFixedSet::GameplayClock)
                    .run_if(nara_ecs::not(resource_exists::<nara_app::FixedSimulation>)),
                (
                    update_gameplay_players,
                    update_gameplay_streams
                        .run_if(nara_ecs::not(resource_exists::<nara_app::FixedSimulation>)),
                    restart_recovered_audio_sources
                        .run_if(resource_exists::<RuntimeAssetSource>)
                        .run_if(nara_ecs::not(resource_exists::<nara_app::FixedSimulation>)),
                )
                    .chain_ignore_deferred()
                    .in_set(AudioSpatialSet)
                    .in_set(SpatialFixedSet::AudioSpatial)
                    .after(SpatialFixedSet::GameplayOcclusion),
            )
                .chain()
                .after(SpatialSet::PostRebaseRefresh)
                .in_set(FixedUpdateSet::Finalize),
        )?;
        app.add_systems(
            CoreStage::Last,
            (
                crate::backend::update_output,
                crate::music::start_music_deck.in_set(MusicDeckSet::Start),
                advance_realtime_clock,
                update_realtime_players.in_set(AudioSpatialSet),
                update_realtime_streams,
                crate::clip::sync_audio_clip_memory_ledger,
            )
                .chain(),
        )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_loaders(app)?;
        register_schemas(app)?;
        Ok(())
    }
}

macro_rules! audio_components {
    ($visit:ident) => {
        $visit!(
            crate::AudioClipSource,
            AudioStreamPlayer,
            AudioOcclusion,
            AudioOcclusion3d,
            crate::AudioOcclusionProbe3d
        )
    };
}

/// Returns the built-in audio authoring catalog for clips, streams, and occlusion.
pub fn builtin_audio_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;
    macro_rules! schemas {
        ($($component:ty),*) => { Ok(vec![$(<$component>::type_schema()?),*]) };
    }
    audio_components!(schemas)
}

fn register_schemas(app: &mut App) -> Result<(), PluginError> {
    #[cfg(not(feature = "scene-runtime"))]
    use nara_reflect::RegisterSchema as _;
    let setup_error = |message: String| PluginError::SetupFailed {
        plugin: AUDIO_PLUGIN_ID,
        message,
    };
    macro_rules! register {
        ($($component:ty),*) => {{ $(
            #[cfg(feature = "scene-runtime")]
            nara_scene::register_builtin_scene_component::<$component>(app).map_err(|error| setup_error(error.to_string()))?;
            #[cfg(not(feature = "scene-runtime"))]
            if nara_reflect::component_registry(app.world()).is_some() {
                app.ensure_schema::<$component>().map_err(|error| setup_error(error.to_string()))?;
            }
        )* }};
    }
    audio_components!(register);
    Ok(())
}

fn register_loaders(app: &mut App) -> Result<(), PluginError> {
    if app.has_plugin(ASSET_PLUGIN_ID) {
        ensure_loader(app, AudioClipLoader)?;
        ensure_loader(app, AudioMixLoader)?;
    }
    Ok(())
}

fn ensure_loader<L: AssetLoader>(app: &mut App, loader: L) -> Result<(), PluginError> {
    if !app
        .world()
        .get_resource::<AssetServer>()
        .is_some_and(|server| server.loader_registry().contains::<L::Asset>())
    {
        app.register_asset_loader(loader)?;
    }
    Ok(())
}

fn sync_gameplay_pause(
    effective: Option<Res<nara_app::EffectivePauseState>>,
    settings: Res<RuntimeTimeSettings>,
    real_time: Res<RealTime>,
    virtual_time: Res<VirtualTime>,
    mixer: Res<AudioMixer>,
    mut history: ResMut<crate::spatial::origin::DopplerHistory>,
    mut players: nara_ecs::Query<(&crate::AudioPlayer, &mut crate::AudioPlayback)>,
) {
    let paused = settings.paused()
        || settings.time_scale() == 0.0
        || (!real_time.delta.is_zero() && virtual_time.delta.is_zero());
    mixer.set_media_policy(effective.as_deref().copied().unwrap_or_default().media);
    mixer.pause_gameplay(paused);
    if paused {
        history.gameplay.clear();
        history.host_gameplay.clear();
    }
    for (player, mut playback) in &mut players {
        let gated = paused && player.clock_mode == AudioClockMode::Gameplay;
        if playback.clock_paused != gated {
            playback.clock_paused = gated;
        }
    }
}

fn advance_gameplay_clock(time: Res<FixedTime>, mut mixer: ResMut<AudioMixer>) {
    mixer.pause_gameplay(false);
    mixer.advance_clock(time.delta(), AudioClockMode::Gameplay);
    // Exact headless steps omit First and Last. Each step supplies its own output
    // interval instead of a display boundary, including inside an exact batch.
    if time.is_exact_frame() {
        mixer.advance_clock(time.delta(), AudioClockMode::Realtime);
    }
}

pub(crate) fn advance_realtime_clock(time: Res<RealTime>, mut mixer: ResMut<AudioMixer>) {
    mixer.advance_clock(time.delta, AudioClockMode::Realtime);
}

#[test]
fn audio_player_checkpoint_covers_audio_plugin() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    assert_eq!(
        app.rollback_compatibility_report()
            .covered_checkpointable_plugins()
            .collect::<Vec<_>>(),
        [AUDIO_PLUGIN_ID]
    );
    assert!(app.rollback_admission().admitted);
}
