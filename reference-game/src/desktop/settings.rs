use std::sync::Arc;

use nara::{
    audio::AudioBusId,
    ecs::bevy_ecs::{error::Result as SystemResult, message::Messages},
    input::{
        ActionMap, ActionState, ConfirmConvention, DeviceCalibrations, HapticPreferences,
        HapticsMixer, InputSeatId,
    },
    prelude::{ActionMaps, AudioMixer, GamepadRumble, Resource, World},
    render_data::RenderQualityTier,
    save::prelude::*,
    window::{PrimaryWindowId, Window, WindowId, WindowMode},
};
#[cfg(feature = "desktop")]
use nara::{
    camera_rig::{CameraShake, CameraShakeState},
    ecs::bevy_ecs::query::With,
    prelude::{Entity, RealTime},
    render_wgpu::BloomSettings,
};

use crate::audio::ARRIVAL_BUS;

mod controls;
#[cfg(all(test, feature = "source", not(target_arch = "wasm32")))]
mod delivery;
mod snapshot;
#[cfg(all(test, feature = "desktop", not(target_arch = "wasm32")))]
mod tests;

use controls::Bindings;
pub use controls::{BindDevice, BindingSlot, ControlAction};
pub(super) use controls::{PromptDevices, Prompts, menu_context};
pub(super) use snapshot::SettingsSnapshot;

pub(super) const SAVE_SLOT: &str = "settings";
pub(super) const CALLSIGN_MAX_CHARS: usize = 24;

#[derive(Clone, Debug, PartialEq, Resource)]
pub(super) struct Settings {
    pub(super) master: f32,
    pub(super) sfx: f32,
    pub(super) muted: bool,
    pub(super) borderless: bool,
    pub(super) quality: RenderQualityTier,
    pub(super) bloom: bool,
    pub(super) shake: bool,
    pub(super) rumble: bool,
    pub(super) rumble_intensity: f32,
    pub(super) reduce_motion: bool,
    pub(super) confirm_convention: ConfirmConvention,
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
            quality: RenderQualityTier::default(),
            bloom: true,
            shake: true,
            rumble: true,
            rumble_intensity: 1.0,
            reduce_motion: false,
            confirm_convention: ConfirmConvention::SouthConfirm,
            callsign: "PILOT".into(),
            bindings: Bindings::default(),
        }
    }
}

impl Settings {
    pub(super) fn set_callsign(&mut self, value: &str) {
        self.callsign = bounded_callsign(value);
    }

    fn normalize(&mut self, previous: &Self) {
        self.rumble_intensity = unit_gain(self.rumble_intensity, previous.rumble_intensity);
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

#[derive(Default, Resource)]
struct SettingsStorage {
    saved: Settings,
    decoded_snapshot: Option<Arc<SettingsSnapshot>>,
    applied: Option<Settings>,
    // The last explicit edit submitted to the slot. Later UI edits stay live when it settles.
    submitted: Option<Settings>,
}

pub(super) fn save_config() -> Result<SaveManagerConfig<SettingsSnapshot>, SaveError> {
    Ok(crate::campaign::save_config(SAVE_SLOT)?
        .with_migration::<snapshot::SettingsSnapshotV1>(|old| Ok(old.migrate()))
        .with_merge(SettingsSnapshot::merge))
}

pub(super) fn install(
    world: &mut World,
    #[cfg(not(target_arch = "wasm32"))] store: Option<SaveStore<FileSaveBackend>>,
) -> SystemResult {
    world.init_resource::<Settings>();
    world.init_resource::<SettingsStorage>();
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(store) = store {
        let slot = ManagedSaveSlot::with_store_blocking(save_config()?, store);
        if let SaveSlotStatus::Error(error) = slot.status() {
            eprintln!("Night Relay could not load settings: {error}");
        }
        world.insert_resource(slot);
        settle_save(world);
    }
    apply(world)
}

fn merge_settings_edits(
    edited: &mut Settings,
    baseline: &Settings,
    previous: Option<&Settings>,
    latest: &Settings,
) {
    macro_rules! merge {
        ($($field:ident $(.$member:ident)?),+ $(,)?) => {
            $(if edited.$field$(.$member)? == baseline.$field$(.$member)?
                && previous.is_none_or(|prior| edited.$field$(.$member)? == prior.$field$(.$member)?)
            {
                edited.$field$(.$member)?.clone_from(&latest.$field$(.$member)?);
            })+
        };
    }
    // A rebind can swap buttons. Keep each device's bindings together.
    merge!(
        master,
        sfx,
        muted,
        borderless,
        quality,
        bloom,
        shake,
        rumble,
        rumble_intensity,
        reduce_motion,
        confirm_convention,
        callsign,
        bindings.keyboard,
        bindings.gamepad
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
    let bindings_changed = previous.is_none_or(|prior| {
        prior.bindings != settings.bindings
            || prior.confirm_convention != settings.confirm_convention
    });
    let stop_rumble = !settings.rumble && previous.is_none_or(|prior| prior.rumble);
    if bindings_changed || !has_primary_map {
        let mut model = settings.model()?;
        world.init_resource::<ActionMaps>();
        world.init_resource::<ActionState>();
        world.init_resource::<DeviceCalibrations>();
        world.resource_scope(
            |world, mut maps: nara::ecs::Mut<ActionMaps>| -> SystemResult {
                if maps.primary().is_none() {
                    maps.set_primary(ActionMap::default())?;
                }
                maps.set_confirm_convention(InputSeatId::PRIMARY, settings.confirm_convention)?;
                // Replacing the live bindings advances BindingRevision and invalidates this frame's contributions.
                world.resource_scope(
                    |world, mut profiles: nara::ecs::Mut<DeviceCalibrations>| {
                        model.apply_live(
                            &mut maps,
                            &mut profiles,
                            &mut world.resource_mut::<ActionState>(),
                        )
                    },
                )?;
                Ok(())
            },
        )?;
    }

    if let Some(mut mixer) = world.get_resource_mut::<AudioMixer>() {
        for (bus, volume) in [
            (AudioBusId::MASTER, settings.master),
            (AudioBusId::SFX, settings.sfx),
            (AudioBusId::new(ARRIVAL_BUS), settings.sfx),
            #[cfg(feature = "desktop")]
            (AudioBusId::new(crate::audio::MENU_BUS), settings.sfx),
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

    if world.get_resource::<RenderQualityTier>() != Some(&settings.quality) {
        world.insert_resource(settings.quality);
    }
    #[cfg(feature = "desktop")]
    apply_camera_settings(world, &settings);
    if let Some(mut haptics) = world.get_resource_mut::<HapticsMixer>() {
        haptics.set_preferences(
            InputSeatId::PRIMARY,
            HapticPreferences {
                enabled: settings.rumble,
                intensity: settings.rumble_intensity,
            },
        );
    } else if stop_rumble
        && let Some(mut messages) = world.get_resource_mut::<Messages<GamepadRumble>>()
    {
        messages.write(GamepadRumble::Stop { gamepad: None });
    }

    if world.resource::<Settings>() != &settings {
        world.insert_resource(settings.clone());
    }
    world.resource_mut::<SettingsStorage>().applied = Some(settings);
    Ok(())
}

#[cfg(feature = "desktop")]
fn apply_camera_settings(world: &mut World, settings: &Settings) {
    let cameras = world
        .query_filtered::<(Entity, Option<&BloomSettings>), With<super::world::ArenaCamera>>()
        .iter(world)
        .filter_map(|(camera, bloom)| (bloom.is_some() != settings.bloom).then_some(camera))
        .collect::<Vec<_>>();
    for camera in cameras {
        let mut camera = world.entity_mut(camera);
        if settings.bloom {
            camera.insert(super::world::arena_bloom());
        } else {
            camera.remove::<BloomSettings>();
        }
    }

    if !settings.shake || settings.reduce_motion {
        for (settings, mut state) in world
            .query::<(&CameraShake, &mut CameraShakeState)>()
            .iter_mut(world)
        {
            state.clear(settings);
        }
    }
}

pub(super) fn save(world: &mut World) -> SystemResult {
    submit(world, false)
}

#[cfg(feature = "desktop")]
pub(super) fn retry_save(world: &mut World) -> SystemResult {
    submit(world, true)
}

fn submit(world: &mut World, retry: bool) -> SystemResult {
    let slot = world.get_resource::<ManagedSaveSlot<SettingsSnapshot>>();
    #[cfg(not(target_arch = "wasm32"))]
    if slot.is_none() {
        return Ok(());
    }
    let storage = world.resource::<SettingsStorage>();
    let mut edited = world.resource::<Settings>().clone();
    edited.normalize(storage.applied.as_ref().unwrap_or(&storage.saved));
    if !retry
        && storage.submitted.as_ref().unwrap_or(&storage.saved) == &edited
        && slot.is_none_or(|slot| {
            !matches!(
                slot.status(),
                SaveSlotStatus::Error(_) | SaveSlotStatus::ReadOnly(_)
            )
        })
    {
        return Ok(());
    }
    let snapshot =
        SettingsSnapshot::checkpoint(&edited, &storage.saved, storage.submitted.as_ref());
    world.resource_mut::<SettingsStorage>().submitted = Some(edited.clone());
    world.insert_resource(edited);
    if let Some(mut slot) = world.get_resource_mut::<ManagedSaveSlot<SettingsSnapshot>>() {
        if let Err(error) = slot.checkpoint(snapshot) {
            eprintln!("Night Relay could not save settings: {error}");
        }
        settle_save(world);
    }
    Ok(())
}

#[cfg(feature = "desktop")]
pub(super) fn poll_save(world: &mut World) -> SystemResult {
    let delta = world.resource::<RealTime>().delta;
    if let Some(mut slot) = world.get_resource_mut::<ManagedSaveSlot<SettingsSnapshot>>() {
        slot.poll(delta);
        if settle_save(world) {
            apply(world)?;
        }
    }
    Ok(())
}

fn settle_save(world: &mut World) -> bool {
    let slot = world.resource::<ManagedSaveSlot<SettingsSnapshot>>();
    if matches!(
        slot.status(),
        SaveSlotStatus::Loading | SaveSlotStatus::Saving
    ) {
        return false;
    }
    // A successful Web access probe can publish a baseline before the edit is committed.
    let ready = matches!(slot.status(), SaveSlotStatus::Ready)
        && !slot.has_pending_write()
        && !matches!(slot.request_state(), SaveRequestState::Rejected(_));
    let Some(snapshot) = slot.shared_snapshot() else {
        return false;
    };
    let storage = world.resource::<SettingsStorage>();
    let unchanged = storage
        .decoded_snapshot
        .as_ref()
        .is_some_and(|previous| Arc::ptr_eq(previous, &snapshot));
    if unchanged && (!ready || storage.submitted.is_none()) {
        return false;
    }
    let latest = if unchanged {
        storage.saved.clone()
    } else {
        (*snapshot).clone().into_settings()
    };
    let mut live = world.resource::<Settings>().clone();
    let mut storage = world.resource_mut::<SettingsStorage>();
    if ready {
        let submitted = storage.submitted.take();
        merge_settings_edits(
            &mut live,
            submitted.as_ref().unwrap_or(&storage.saved),
            None,
            &latest,
        );
    } else {
        merge_settings_edits(
            &mut live,
            &storage.saved,
            storage.submitted.as_ref(),
            &latest,
        );
    }
    storage.saved = latest;
    storage.decoded_snapshot = Some(snapshot);
    if world.resource::<Settings>() == &live {
        return false;
    }
    world.insert_resource(live);
    true
}

#[cfg(target_arch = "wasm32")]
pub(super) fn storage_status(world: &World) -> Option<&SaveSlotStatus> {
    world
        .get_resource::<ManagedSaveSlot<SettingsSnapshot>>()
        .map(ManagedSaveSlot::status)
}
