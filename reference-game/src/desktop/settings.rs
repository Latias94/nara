use nara::{
    audio::AudioBusId,
    ecs::bevy_ecs::{error::Result as SystemResult, message::Messages},
    input::InputSeatId,
    prelude::{ActionMaps, AudioMixer, GamepadRumble, Resource, World},
    render_wgpu::PostProcess2d,
    render2d::camera::{CameraShake2d, CameraShake2dState},
    save::SaveError,
    window::{PrimaryWindowId, Window, WindowId, WindowMode},
};

use crate::{
    audio::{ARRIVAL_BUS, MENU_BUS},
    campaign::GameSaveStore,
};

mod controls;
mod snapshot;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

use controls::Bindings;
pub use controls::{BindDevice, BindingSlot, ControlAction};
use snapshot::SettingsSnapshot;

const SAVE_SLOT: &str = "settings";
pub(super) const CALLSIGN_MAX_CHARS: usize = 24;

#[derive(Clone, Debug, PartialEq, Resource)]
pub(super) struct Settings {
    pub(super) master: f32,
    pub(super) sfx: f32,
    pub(super) muted: bool,
    pub(super) borderless: bool,
    pub(super) bloom: bool,
    pub(super) shake: bool,
    pub(super) rumble: bool,
    pub(super) callsign: String,
    bindings: Bindings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            master: 1.0,
            sfx: 1.0,
            muted: false,
            borderless: false,
            bloom: true,
            shake: true,
            rumble: true,
            callsign: "PILOT".into(),
            bindings: Bindings::DEFAULT,
        }
    }
}

impl Settings {
    pub(super) fn set_callsign(&mut self, value: &str) {
        self.callsign = bounded_callsign(value);
    }

    fn normalize(&mut self, previous: &Self) {
        self.master = unit_gain(self.master, previous.master);
        self.sfx = unit_gain(self.sfx, previous.sfx);
        self.callsign = bounded_callsign(&self.callsign);
    }
}

fn bounded_callsign(value: &str) -> String {
    value
        .chars()
        .filter(|&ch| !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}'))
        .take(CALLSIGN_MAX_CHARS)
        .collect()
}

fn unit_gain(value: f32, previous: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        previous
    }
}

#[derive(Resource)]
struct SettingsStorage {
    store: Option<GameSaveStore>,
    saved: Settings,
    applied: Option<Settings>,
    #[cfg(target_arch = "wasm32")]
    pending: Option<PendingSettings>,
    #[cfg(target_arch = "wasm32")]
    error: Option<String>,
    #[cfg(target_arch = "wasm32")]
    merge_base: Option<Settings>,
}

#[cfg(any(target_arch = "wasm32", test))]
struct PendingSettings {
    operation_id: nara::save::SaveOperationId,
    snapshot: Settings,
}

#[cfg(any(target_arch = "wasm32", test))]
fn acknowledge(
    saved: &mut Settings,
    pending: &mut Option<PendingSettings>,
    receipt: nara::save::SaveCommitReceipt,
) {
    if pending
        .as_ref()
        .is_some_and(|pending| pending.operation_id == receipt.operation_id)
        && let Some(confirmed) = pending.take()
    {
        *saved = confirmed.snapshot;
    }
}

pub(super) fn install(world: &mut World, store: Option<GameSaveStore>) -> SystemResult {
    install_with_edits(world, store, |settings| settings.clone())
}

#[cfg(target_arch = "wasm32")]
pub(super) fn restore_web(
    world: &mut World,
    store: GameSaveStore,
    after_timeout: bool,
) -> SystemResult {
    let edited = after_timeout.then(|| world.resource::<Settings>().clone());
    install_with_edits(world, Some(store), |saved| {
        if let Some(mut edited) = edited {
            merge_web_edits(&mut edited, &Settings::default(), saved);
            edited
        } else {
            saved.clone()
        }
    })
}

fn install_with_edits(
    world: &mut World,
    store: Option<GameSaveStore>,
    edit: impl FnOnce(&Settings) -> Settings,
) -> SystemResult {
    let mut settings = Settings::default();
    if let Some(store) = &store {
        match store.load_with_backup::<SettingsSnapshot>(SAVE_SLOT) {
            Ok(loaded) => {
                if loaded.recovered {
                    eprintln!("Night Relay recovered settings from its backup save");
                }
                settings = loaded.value.into_settings();
            }
            Err(SaveError::NotFound(_)) => {}
            Err(error) => eprintln!("Night Relay could not load settings: {error}"),
        }
    }
    let edited = edit(&settings);
    world.insert_resource(SettingsStorage {
        store,
        saved: settings,
        applied: None,
        #[cfg(target_arch = "wasm32")]
        pending: None,
        #[cfg(target_arch = "wasm32")]
        error: None,
        #[cfg(target_arch = "wasm32")]
        merge_base: None,
    });
    world.insert_resource(edited);
    apply(world)
}

#[cfg(target_arch = "wasm32")]
fn merge_web_edits(edited: &mut Settings, baseline: &Settings, latest: &Settings) {
    macro_rules! merge {
        ($($field:ident),+ $(,)?) => {
            $(if edited.$field == baseline.$field { edited.$field.clone_from(&latest.$field); })+
        };
    }
    merge!(
        master, sfx, muted, borderless, bloom, shake, rumble, callsign, bindings
    );
}

pub(super) fn apply(world: &mut World) -> SystemResult {
    let storage = world.resource::<SettingsStorage>();
    let previous = storage.applied.as_ref();
    let current = world.resource::<Settings>();
    let has_primary_map = world
        .get_resource::<ActionMaps>()
        .is_some_and(|maps| maps.get(InputSeatId::PRIMARY).is_some());
    if previous == Some(current) && has_primary_map {
        return Ok(());
    }

    let mut settings = current.clone();
    settings.normalize(previous.unwrap_or(&storage.saved));
    let bindings_changed = previous.is_none_or(|prior| prior.bindings != settings.bindings);
    let stop_rumble = !settings.rumble && previous.is_none_or(|prior| prior.rumble);
    if bindings_changed || !has_primary_map {
        let map = settings.action_map()?;
        if let Some(mut maps) = world.get_resource_mut::<ActionMaps>() {
            if let Some(primary) = maps.get_mut(InputSeatId::PRIMARY) {
                primary.replace_bindings(map.bindings_handle());
            } else {
                maps.insert(InputSeatId::PRIMARY, map)?;
            }
        } else {
            world.insert_resource(ActionMaps::new(map));
        }
    }

    if let Some(mut mixer) = world.get_resource_mut::<AudioMixer>() {
        for (bus, volume) in [
            (AudioBusId::MASTER, settings.master),
            (AudioBusId::SFX, settings.sfx),
            (AudioBusId::new(ARRIVAL_BUS), settings.sfx),
            (AudioBusId::new(MENU_BUS), settings.sfx),
        ] {
            if mixer
                .bus_settings(&bus)
                .is_some_and(|old| old.volume != volume)
            {
                mixer.set_bus_volume(&bus, volume)?;
            }
        }
        if mixer
            .bus_settings(&AudioBusId::MASTER)
            .is_some_and(|old| old.muted != settings.muted)
        {
            mixer.set_bus_muted(&AudioBusId::MASTER, settings.muted)?;
        }
    }

    let primary = world
        .get_resource::<PrimaryWindowId>()
        .map_or(WindowId::PRIMARY, |primary| primary.0);
    let mode = if settings.borderless {
        WindowMode::BorderlessFullscreen
    } else {
        WindowMode::Windowed
    };
    for mut window in world.query::<&mut Window>().iter_mut(world) {
        if window.id == primary && window.mode != mode {
            window.mode = mode;
        }
    }

    let bloom = if settings.bloom {
        super::world::post_process().bloom
    } else {
        None
    };
    let mut effects = world.get_resource_or_insert_with(PostProcess2d::default);
    if effects.bloom != bloom {
        effects.bloom = bloom;
    }

    if !settings.shake {
        for (settings, mut state) in world
            .query::<(&CameraShake2d, &mut CameraShake2dState)>()
            .iter_mut(world)
        {
            state.clear(settings);
        }
    }
    if stop_rumble && let Some(mut messages) = world.get_resource_mut::<Messages<GamepadRumble>>() {
        messages.write(GamepadRumble::Stop { gamepad: None });
    }

    if world.resource::<Settings>() != &settings {
        world.insert_resource(settings.clone());
    }
    world.resource_mut::<SettingsStorage>().applied = Some(settings);
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn save(world: &mut World) -> SystemResult {
    let Some(storage) = world.get_resource::<SettingsStorage>() else {
        return Ok(());
    };
    let Some(store) = &storage.store else {
        return Ok(());
    };
    let mut settings = world.resource::<Settings>().clone();
    settings.normalize(storage.applied.as_ref().unwrap_or(&storage.saved));
    if settings != storage.saved {
        if let Err(error) = store.save(SAVE_SLOT, &SettingsSnapshot::from(&settings)) {
            eprintln!("Night Relay could not save settings: {error}");
            return Ok(());
        }
        world.resource_mut::<SettingsStorage>().saved = settings;
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub(super) fn save(world: &mut World) -> SystemResult {
    poll_save(world);
    let mut edited = world.resource::<Settings>().clone();
    let mut storage = world.resource_mut::<SettingsStorage>();
    let Some(store) = storage.store.clone() else {
        return Ok(());
    };
    let conflict = match store.take_conflict::<SettingsSnapshot>() {
        Ok(conflict) => conflict,
        Err(error) => {
            storage.error = Some(error.to_string());
            return Ok(());
        }
    };
    let rebased = conflict.is_some();
    if let Some(latest) = conflict {
        let latest = latest
            .value
            .map_or_else(Settings::default, SettingsSnapshot::into_settings);
        let baseline = storage.merge_base.as_ref().unwrap_or(&storage.saved);
        merge_web_edits(&mut edited, baseline, &latest);
        storage.merge_base = Some(latest);
        storage.pending = None;
    }
    edited.normalize(storage.applied.as_ref().unwrap_or(&storage.saved));
    let result = if storage.pending.is_some() {
        store.retry()
    } else if rebased || storage.merge_base.is_some() || edited != storage.saved {
        store
            .save(SAVE_SLOT, &SettingsSnapshot::from(&edited))
            .map(|operation_id| {
                storage.pending = Some(PendingSettings {
                    operation_id,
                    snapshot: edited.clone(),
                });
            })
    } else {
        Ok(())
    };
    storage.error = result.err().map(|error| error.to_string());
    world.insert_resource(edited);
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub(super) fn poll_save(world: &mut World) -> Option<String> {
    let mut storage = world.get_resource_mut::<SettingsStorage>()?;
    let store = storage.store.clone()?;
    if let Some(receipt) = storage
        .pending
        .as_ref()
        .and_then(|pending| store.receipt(pending.operation_id))
    {
        let storage = &mut *storage;
        acknowledge(&mut storage.saved, &mut storage.pending, receipt);
        storage.merge_base = None;
    }
    match storage.error.clone().or_else(|| store.error()) {
        Some(error) => Some(format!(
            "Settings unsaved ({error}). Select Back in Settings to retry."
        )),
        None if storage.pending.is_some() => Some("Saving settings...".into()),
        None => None,
    }
}
