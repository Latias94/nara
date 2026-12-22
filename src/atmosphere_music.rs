use crate::prelude::*;
use nara_app::{FrameExecutionStart, RollbackCompatibility};
use nara_render_data::InternalViewProducer;
use nara_scene::spatial::AudioListenerPoses3d;
use std::collections::{HashMap, HashSet};

/// Explicit gameplay observer used to select music from atmosphere volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub enum PrimaryMusicObserver {
    Listener2d(Entity),
    Listener3d(Entity),
    Player(Entity),
}

/// Maps atmosphere volumes to states in the application's existing music deck.
#[derive(Resource)]
pub struct AtmosphereMusic {
    pub states: HashMap<Entity, String>,
    pub fallback: String,
    pub fade_seconds: f32,
}

impl Default for AtmosphereMusic {
    fn default() -> Self {
        Self {
            states: HashMap::new(),
            fallback: String::new(),
            fade_seconds: 0.35,
        }
    }
}

/// Opt-in bridge. Requires AudioPlugin and CameraRigPlugin in the plugin plan.
#[derive(Default)]
pub struct AtmosphereMusicPlugin;

impl Plugin for AtmosphereMusicPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const PLUGIN: PluginDeclaration = PluginDeclaration::new(
            PluginId::new("nara.atmosphere.music"),
            PluginCategory::Runtime,
        )
        .requires_plugins(&[nara_audio::AUDIO_PLUGIN_ID, CAMERA_RIG_PLUGIN_ID])
        .with_rollback_compatibility(RollbackCompatibility::PresentationOnly);
        &PLUGIN
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<AtmosphereMusicStatus>()?;
        app.add_systems(
            Last,
            select_music
                .before(nara_audio::MusicDeckSet::Start)
                .run_if(|frame: Res<FrameExecutionStart>| !frame.is_historical()),
        )?;
        Ok(())
    }
}

/// Cumulative bridge requests, including rejected names, and the latest outcome.
#[derive(Resource, Default, Debug)]
pub struct AtmosphereMusicStatus {
    pub requests: u64,
    pub error: Option<MusicError>,
}

#[derive(Default)]
enum Control {
    #[default]
    Idle,
    Active(String, f32),
    Releasing(String, f32),
}

#[derive(Default)]
struct Score {
    winner: Option<Entity>,
    control: Control,
    deck: Option<u64>,
    requested: Option<String>,
    rejected: HashSet<String>,
    invalid_fade: Option<u32>,
    candidates: Vec<VolumeCandidate>,
    weights: Vec<nara_render_data::VolumeWeight>,
}

type ObserverFilter = (Without<Disabled>, Without<InternalViewProducer>);

type ListenerRow = (
    &'static GlobalTransform,
    Has<AudioListener2d>,
    Has<AudioListener3d>,
);

fn select_music(
    config: Option<Res<AtmosphereMusic>>,
    observer: Option<Res<PrimaryMusicObserver>>,
    poses: Res<AudioListenerPoses3d>,
    listeners: Query<ListenerRow, ObserverFilter>,
    (mut roots, mut volumes): (nara_scene::SpatialRoots, VolumeCandidates),
    deck: Option<ResMut<MusicDeck>>,
    (mut score, mut status): (Local<Score>, ResMut<AtmosphereMusicStatus>),
) {
    use Control::*;
    let score = &mut *score;
    let changed = config.as_ref().is_some_and(|c| c.is_changed());
    let id = deck.as_ref().map(|d| d.instance_id());
    if score.deck != id || changed {
        score.rejected.clear();
        score.invalid_fade = None;
    }
    if score.deck != id {
        score.deck = id;
        score.requested = None;
    }
    if let Some(c) = &config
        && changed
        && c.fade_seconds.is_finite()
        && c.fade_seconds >= 0.
        && let Active(name, fade) | Releasing(name, fade) = &mut score.control
    {
        name.clone_from(&c.fallback);
        *fade = c.fade_seconds;
    }
    let sample = observer.and_then(|observer| {
        use PrimaryMusicObserver::*;
        let (Listener2d(id) | Listener3d(id) | Player(id)) = *observer;
        // Query::get checks the generation and excludes disabled entities.
        let (global, flat, spatial) = listeners.get(id).ok()?;
        let point = match *observer {
            Listener3d(_) if spatial => poses.resolve(id, global),
            Listener2d(_) if !flat => return None,
            Listener3d(_) => return None,
            _ => *global,
        }
        .translation();
        point
            .is_finite()
            .then_some((point, roots.checked_exemption(id)?))
    });
    let active = config.as_deref().zip(sample);
    let (name, fade) = if let Some((config, (point, domain))) = active {
        volumes.collect_into(&mut score.candidates);
        score
            .candidates
            .retain(|v| config.states.contains_key(&v.entity));
        evaluate_volumes(point, domain, &score.candidates, &mut score.weights);
        // Rank is already stable. An incumbent only lowers its own threshold.
        score.winner = score
            .weights
            .iter()
            .find(|v| v.weight >= 0.60 || (Some(v.entity) == score.winner && v.weight >= 0.40))
            .map(|v| v.entity);
        let name = score
            .winner
            .map_or(&config.fallback, |id| &config.states[&id]);
        (name, config.fade_seconds)
    } else {
        score.winner = None;
        if let Active(name, fade) = &mut score.control {
            score.control = Releasing(std::mem::take(name), *fade);
        }
        let Releasing(name, fade) = &score.control else {
            return;
        };
        (name, *fade)
    };
    let Some(mut deck) = deck else { return };
    if score.requested.as_ref() != Some(name) {
        if score.rejected.contains(name) || score.invalid_fade == Some(fade.to_bits()) {
            return;
        }
        status.requests += 1;
        status.error = deck
            .transition_to_state(name, BeatQuantize::NextBar, fade)
            .err();
        if let Some(error) = status.error {
            match error {
                MusicError::UnknownState => {
                    score.rejected.insert(name.clone());
                }
                MusicError::InvalidFade => score.invalid_fade = Some(fade.to_bits()),
                _ => {}
            }
            return;
        }
        score.requested = Some(name.clone());
    }
    if active.is_none() {
        score.control = Idle;
    } else if !matches!(score.control, Active(..))
        && let Some(c) = config
    {
        score.control = Active(c.fallback.clone(), fade);
    }
}
