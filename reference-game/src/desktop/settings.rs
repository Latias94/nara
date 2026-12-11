#[cfg(not(target_arch = "wasm32"))]
use nara::save::{SaveBackend, SaveStore};
#[cfg(any(test, target_arch = "wasm32"))]
use nara::save::{SaveCommitReceipt, SaveOperationId};
use nara::{
    audio::AudioBusId,
    ecs::bevy_ecs::{error::Result as SystemResult, message::Messages},
    input::InputSeatId,
    prelude::{ActionMaps, AudioMixer, GamepadRumble, Resource, World},
    render_wgpu::PostProcessSettings,
    render2d::camera::{CameraShake2d, CameraShake2dState},
    save::{LoadedSave, SaveError},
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
    web: WebSettingsSave,
    #[cfg(target_arch = "wasm32")]
    error: Option<String>,
}

#[cfg(any(target_arch = "wasm32", test))]
struct PendingSettings {
    operation_id: SaveOperationId,
    snapshot: Settings,
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Default)]
struct WebSettingsSave {
    intent: Option<Settings>,
    pending: Option<PendingSettings>,
}

#[cfg(any(target_arch = "wasm32", test))]
impl WebSettingsSave {
    fn request(&mut self, edited: Settings, saved: &Settings) {
        if self.intent.is_some() || &edited != saved {
            self.intent = Some(edited);
        }
    }

    fn submit(
        &mut self,
        write: impl FnOnce(&Settings) -> Result<SaveOperationId, SaveError>,
    ) -> Result<(), SaveError> {
        if self.pending.is_none()
            && let Some(snapshot) = &self.intent
        {
            self.pending = Some(PendingSettings {
                operation_id: write(snapshot)?,
                snapshot: snapshot.clone(),
            });
        }
        Ok(())
    }

    fn confirm(&mut self, saved: &mut Settings, receipt: SaveCommitReceipt) -> bool {
        if !acknowledge(saved, &mut self.pending, receipt) {
            return false;
        }
        if self.intent.as_ref() == Some(saved) {
            self.intent = None;
        }
        true
    }

    fn rebase(&mut self, live: &mut Settings, saved: &mut Settings, latest: Settings) {
        if let Some(intent) = &mut self.intent {
            let mut rebased = intent.clone();
            merge_settings_edits(&mut rebased, saved, &latest);
            // Preserve edits made in the UI after the last explicit save.
            merge_settings_edits(live, intent, &rebased);
            *intent = rebased;
        } else {
            merge_settings_edits(live, saved, &latest);
        }
        self.pending = None;
        *saved = latest;
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn acknowledge(
    saved: &mut Settings,
    pending: &mut Option<PendingSettings>,
    receipt: SaveCommitReceipt,
) -> bool {
    let Some(confirmed) = pending.take_if(|pending| pending.operation_id == receipt.operation_id)
    else {
        return false;
    };
    *saved = confirmed.snapshot;
    true
}

fn read_settings(
    loaded: Result<LoadedSave<SettingsSnapshot>, SaveError>,
) -> Result<Settings, SaveError> {
    match loaded {
        Ok(loaded) => {
            if loaded.recovered {
                eprintln!("Night Relay recovered settings from its backup save");
            }
            Ok(loaded.value.into_settings())
        }
        Err(SaveError::NotFound(_)) => Ok(Settings::default()),
        Err(error) => Err(error),
    }
}

pub(super) fn install(world: &mut World, store: Option<GameSaveStore>) -> SystemResult {
    let (store, saved) = match store {
        Some(store) => match read_settings(store.load_with_backup(SAVE_SLOT)) {
            Ok(saved) => (Some(store), saved),
            Err(error) => {
                eprintln!("Night Relay could not load settings: {error}");
                (None, Settings::default())
            }
        },
        None => (None, Settings::default()),
    };
    world.insert_resource(saved.clone());
    world.insert_resource(SettingsStorage {
        store,
        saved,
        applied: None,
        #[cfg(target_arch = "wasm32")]
        web: WebSettingsSave::default(),
        #[cfg(target_arch = "wasm32")]
        error: None,
    });
    apply(world)
}

#[cfg(target_arch = "wasm32")]
pub(super) fn restore_web(
    world: &mut World,
    store: GameSaveStore,
    after_timeout: bool,
) -> Result<(), SaveError> {
    let latest = read_settings(store.load_with_backup(SAVE_SLOT))?;
    let mut live = world.resource::<Settings>().clone();
    {
        let storage = &mut *world.resource_mut::<SettingsStorage>();
        if !after_timeout {
            live.clone_from(&storage.saved);
        }
        storage.web.rebase(&mut live, &mut storage.saved, latest);
    }
    world.insert_resource(live);
    apply(world).map_err(|error| SaveError::Backend {
        location: nara::save::SaveLocation::Slot(SAVE_SLOT.into()),
        message: error.to_string(),
    })?;
    let mut storage = world.resource_mut::<SettingsStorage>();
    storage.submit(&store);
    storage.store = Some(store);
    Ok(())
}

fn merge_settings_edits(edited: &mut Settings, baseline: &Settings, latest: &Settings) {
    macro_rules! merge {
        ($($field:ident),+ $(,)?) => {
            $(if edited.$field == baseline.$field { edited.$field.clone_from(&latest.$field); })+
        };
    }
    merge!(
        master, sfx, muted, borderless, bloom, shake, rumble, callsign
    );
    // Rebinding can swap buttons within a device, so keep each device's bindings together.
    if edited.bindings.keyboard == baseline.bindings.keyboard {
        edited.bindings.keyboard = latest.bindings.keyboard;
    }
    if edited.bindings.gamepad == baseline.bindings.gamepad {
        edited.bindings.gamepad = latest.bindings.gamepad;
    }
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
    let mut effects = world.get_resource_or_insert_with(PostProcessSettings::default);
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
    let Some(mut edited) = world.get_resource::<Settings>().cloned() else {
        return Ok(());
    };
    let Some(mut storage) = world.get_resource_mut::<SettingsStorage>() else {
        return Ok(());
    };
    let storage = &mut *storage;
    let Some(store) = &storage.store else {
        return Ok(());
    };
    edited.normalize(storage.applied.as_ref().unwrap_or(&storage.saved));
    if let Err(error) = save_desktop_settings(store, &mut storage.saved, &mut edited) {
        eprintln!("Night Relay could not save settings: {error}");
    }
    if world.resource::<Settings>() != &edited {
        world.insert_resource(edited);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn save_desktop_settings<B: SaveBackend>(
    store: &SaveStore<B>,
    saved: &mut Settings,
    edited: &mut Settings,
) -> Result<(), SaveError> {
    if edited == saved {
        return Ok(());
    }
    match store.save(SAVE_SLOT, &SettingsSnapshot::from(&*edited)) {
        Ok(_) => {}
        Err(SaveError::Conflict { .. }) => {
            // Loading refreshes the blocking store's CAS baseline, including for tombstones.
            let latest = read_settings(store.load_with_backup(SAVE_SLOT))?;
            merge_settings_edits(edited, saved, &latest);
            *saved = latest;
            if edited != saved {
                store.save(SAVE_SLOT, &SettingsSnapshot::from(&*edited))?;
            }
        }
        Err(error) => return Err(error),
    }
    saved.clone_from(edited);
    Ok(())
}

#[cfg(target_arch = "wasm32")]
impl SettingsStorage {
    fn confirm(&mut self, store: &GameSaveStore) -> bool {
        let receipt = self
            .web
            .pending
            .as_ref()
            .and_then(|pending| store.receipt(pending.operation_id));
        receipt.is_some_and(|receipt| self.web.confirm(&mut self.saved, receipt))
    }

    fn submit(&mut self, store: &GameSaveStore) {
        self.error = self
            .web
            .submit(|snapshot| store.save(SAVE_SLOT, &SettingsSnapshot::from(snapshot)))
            .err()
            .map(|error| error.to_string());
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) fn save(world: &mut World) -> SystemResult {
    let mut edited = world.resource::<Settings>().clone();
    let storage = &mut *world.resource_mut::<SettingsStorage>();
    let store = storage.store.clone();
    if let Some(store) = &store {
        storage.confirm(store);
    }
    edited.normalize(storage.applied.as_ref().unwrap_or(&storage.saved));
    storage.web.request(edited.clone(), &storage.saved);
    let Some(store) = store else {
        return Ok(());
    };
    match store.take_conflict::<SettingsSnapshot>() {
        Ok(Some(conflict)) => {
            let latest = conflict
                .value
                .map_or_else(Settings::default, SettingsSnapshot::into_settings);
            storage.web.rebase(&mut edited, &mut storage.saved, latest);
        }
        Ok(None) => {}
        Err(error) => {
            storage.error = Some(error.to_string());
            return Ok(());
        }
    }
    if storage.web.pending.is_some() {
        storage.error = store.retry().err().map(|error| error.to_string());
    } else {
        storage.submit(&store);
    }
    world.insert_resource(edited);
    Ok(())
}

#[cfg(target_arch = "wasm32")]
pub(super) fn poll_save(world: &mut World) -> Option<String> {
    let mut storage = world.get_resource_mut::<SettingsStorage>()?;
    let store = storage.store.clone()?;
    if storage.confirm(&store) {
        storage.submit(&store);
    }
    match storage.error.clone().or_else(|| store.error()) {
        Some(error) => Some(format!(
            "Settings unsaved ({error}). Select Back in Settings to retry."
        )),
        None if storage.web.intent.is_some() => Some("Saving settings...".into()),
        None => None,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod persistence_tests {
    use std::time::Duration;

    use nara::{
        prelude::{Component, Schema},
        save::{SaveBackend, SaveSlotKey},
        tasks::block_on,
    };

    use super::*;
    use crate::desktop::web_save_startup::InitialSave;

    fn submit_to_store(
        queue: &mut WebSettingsSave,
        store: &GameSaveStore,
    ) -> Option<SaveCommitReceipt> {
        let mut receipt = None;
        queue
            .submit(|snapshot| {
                let committed = store.save(SAVE_SLOT, &SettingsSnapshot::from(snapshot))?;
                receipt = Some(committed);
                Ok(committed.operation_id)
            })
            .unwrap();
        receipt
    }

    #[test]
    fn back_save_waits_for_late_recovery_and_keeps_unsaved_edits_live() {
        let directory = tempfile::tempdir().unwrap();
        let store = SaveStore::in_dir(directory.path());
        let stored = Settings {
            master: 0.5,
            callsign: "RELAY".into(),
            ..Settings::default()
        };
        let baseline = store
            .save(SAVE_SLOT, &SettingsSnapshot::from(&stored))
            .unwrap();

        let mut startup = InitialSave::Loading;
        let mut queue = WebSettingsSave::default();
        let mut saved = Settings::default();
        let mut live = saved.clone();
        let deadline = Duration::from_secs(5);
        assert!(startup.take(deadline).is_none());
        assert!(!startup.blocks_input());
        live.muted = true;
        queue.request(live.clone(), &saved); // Back in Settings while IndexedDB is loading.
        live.set_callsign("PILOT TWO");
        startup.complete(read_settings(store.load_with_backup(SAVE_SLOT)));
        let (result, after_timeout) = startup.take(deadline * 2).unwrap();
        assert!(after_timeout);
        queue.rebase(&mut live, &mut saved, result.unwrap());
        let receipt = submit_to_store(&mut queue, &store).unwrap();
        let expected = Settings {
            muted: true,
            ..stored
        };
        assert_eq!(receipt.revision.incarnation, baseline.revision.incarnation);
        assert_eq!(receipt.revision.revision, baseline.revision.revision + 1);
        assert_eq!(
            read_settings(store.load_with_backup(SAVE_SLOT)).unwrap(),
            expected
        );
        assert_eq!(
            live,
            Settings {
                callsign: "PILOT TWO".into(),
                ..expected.clone()
            }
        );
        assert!(queue.confirm(&mut saved, receipt));
        assert_eq!(saved, expected);
        assert!(submit_to_store(&mut queue, &store).is_none());
    }

    #[test]
    fn second_back_save_is_submitted_after_the_first_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let store = SaveStore::in_dir(directory.path());
        let mut queue = WebSettingsSave::default();
        let mut saved = Settings::default();
        let first_edit = Settings {
            master: 0.25,
            ..Settings::default()
        };
        queue.request(first_edit.clone(), &saved);
        let first = submit_to_store(&mut queue, &store).unwrap();

        // Back can save a revert to the original value while the first edit is in flight.
        queue.request(Settings::default(), &saved);
        assert!(submit_to_store(&mut queue, &store).is_none());
        assert_eq!(
            read_settings(store.load_with_backup(SAVE_SLOT)).unwrap(),
            first_edit
        );
        assert!(queue.confirm(&mut saved, first));
        let second = submit_to_store(&mut queue, &store).unwrap();
        assert_ne!(second.operation_id, first.operation_id);
        assert_eq!(second.revision.revision, first.revision.revision + 1);
        assert_eq!(
            read_settings(store.load_with_backup(SAVE_SLOT)).unwrap(),
            Settings::default()
        );
        assert!(!queue.confirm(&mut saved, first));
        assert_eq!(saved, first_edit);
        assert!(queue.confirm(&mut saved, second));
        assert_eq!(saved, Settings::default());
        assert!(submit_to_store(&mut queue, &store).is_none());
    }

    #[derive(Component, Schema)]
    #[schema(id = "night-relay.SettingsSnapshot", version = 2)]
    struct NewerSettings {
        master: f32,
    }

    #[test]
    fn editing_settings_cannot_overwrite_a_newer_schema_slot() {
        let directory = tempfile::tempdir().unwrap();
        let store = SaveStore::in_dir(directory.path());
        let key = SaveSlotKey::new(SAVE_SLOT).unwrap();
        store
            .save(SAVE_SLOT, &NewerSettings { master: 0.75 })
            .unwrap();
        let original = block_on(store.backend().load_slot(&key)).unwrap().unwrap();
        assert!(matches!(
            original.decode::<SettingsSnapshot>(),
            Err(SaveError::SchemaVersionMismatch {
                expected: 1,
                found: 2
            })
        ));

        let mut world = World::new();
        install(&mut world, Some(store)).unwrap();
        world.resource_mut::<Settings>().master = 0.25;
        save(&mut world).unwrap();

        let observer = SaveStore::in_dir(directory.path());
        let after = block_on(observer.backend().load_slot(&key))
            .unwrap()
            .unwrap();
        assert_eq!(after.revision, original.revision);
        assert_eq!(after.primary(), original.primary());
    }
}
