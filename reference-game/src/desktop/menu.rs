#[cfg(any(not(target_arch = "wasm32"), test))]
use nara::ui::UiId;
use nara::{
    audio::{AudioBusId, reconcile_audio_voices},
    ecs::bevy_ecs::system::SystemState,
    ecs::{
        Local, Mut,
        bevy_ecs::{
            error::Result as SystemResult,
            message::{MessageCursor, Messages},
            system::RunSystemOnce,
        },
    },
    input::{
        ActionContext, BindingRevision, CaptureDevices, CapturePolicy, InputContextLayer,
        InputContextToken, InputSeatId, InputWindowId, ModalPolicy, PromptFamily,
    },
    prelude::*,
    ui::{FocusKey, MenuFocusCoordinator, MenuFocusScope, MenuScopeId},
    ui::{
        FretAction, UiActionEvent, UiValue,
        core::{EditMode, EditPhase, TransactionId},
    },
    window::WindowId,
};

use crate::{
    Failure, Round, RoundStatus,
    audio::{ARRIVAL_BUS, MENU_BUS, MenuSounds},
    campaign::{Campaign, PendingSector, Sector},
    simulation::{ArenaInstance, FlightClock},
};

use super::settings::{self, BindingSlot, Settings};

mod view;

use view::{Page, SECTOR_PATH, View, VolumeSetting, volume_gain};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuOrigin {
    Title,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Screen {
    Title,
    Playing,
    Paused,
    Settings(MenuOrigin),
    Result { cleared: bool },
}

impl Screen {
    fn page(self) -> Option<Page> {
        match self {
            Self::Title => Some(Page::Title),
            Self::Playing => None,
            Self::Paused => Some(Page::Paused),
            Self::Settings(_) => Some(Page::Settings),
            Self::Result { cleared } => Some(Page::Result { cleared }),
        }
    }

    fn pauses_flight_audio(self) -> bool {
        matches!(self, Self::Paused | Self::Settings(MenuOrigin::Paused))
    }
}

#[derive(Resource)]
pub(super) struct MenuFlow {
    pub(super) screen: Screen,
    view: Option<View>,
    pub(super) pending: Option<PendingSector>,
    pub(super) capture: Option<BindingSlot>,
    note: String,
    volume_previews: [Option<(TransactionId, f32)>; 2],
    save_warnings: super::storage::SaveWarnings,
    projected_settings: Option<Settings>,
    sync_view: bool,
    clock: FlightClock,
    resume_layer: Option<InputContextToken>,
    prompt_source: Option<(PromptFamily, BindingRevision)>,
}

const PAGE_SCOPE: MenuScopeId = MenuScopeId(1);
const CAPTURE_SCOPE: MenuScopeId = MenuScopeId(2);

fn focus_scope(view: &View, id: MenuScopeId, key: &str) -> MenuFocusScope {
    MenuFocusScope {
        id,
        window: WindowId::PRIMARY,
        seat: InputSeatId::PRIMARY,
        surface: view.id(),
        context: ActionContext::navigation(),
        priority: if id == CAPTURE_SCOPE { 300 } else { 100 },
        modal: true,
        initial_focus: FocusKey {
            scope: format!("{:?}", view.id()),
            item: key.into(),
        },
        return_focus: None,
    }
}

impl MenuFlow {
    fn new() -> Self {
        Self {
            screen: Screen::Title,
            view: None,
            pending: None,
            capture: None,
            note: String::new(),
            volume_previews: [None; 2],
            save_warnings: Default::default(),
            projected_settings: None,
            sync_view: false,
            clock: FlightClock::default(),
            resume_layer: None,
            prompt_source: None,
        }
    }

    fn show(&mut self, world: &mut World, screen: Screen, note: String) -> SystemResult {
        let campaign = world.resource::<Campaign>();
        let unlocked = campaign.latest_unlocked() == Sector::Two;
        let selected = usize::from(unlocked);
        let settings = world.resource::<Settings>().clone();
        let next = screen
            .page()
            .map(|page| View::mount(world, page, &settings, unlocked, selected, &note))
            .transpose()?;
        for volume in VolumeSetting::ALL {
            if self.volume_previews[volume as usize].take().is_some() {
                set_mixer_gain(world, volume, volume.committed_gain(&settings))?;
            }
        }
        if let Some(token) = self.resume_layer.take() {
            world.resource_mut::<ActionMaps>().pop_context(token);
        }
        {
            let mut state = SystemState::<MenuFocusCoordinator>::new(world);
            let mut coordinator = state.get_mut(world)?;
            // Page documents are remounted. Return by authored key across document generations.
            coordinator.close(CAPTURE_SCOPE);
            coordinator.close(PAGE_SCOPE);
            if let Some(view) = &next {
                let key = match screen {
                    Screen::Paused | Screen::Title
                        if matches!(self.screen, Screen::Settings(_)) =>
                    {
                        "settings"
                    }
                    Screen::Title if unlocked => "continue",
                    Screen::Title => "new-run",
                    Screen::Paused => "resume",
                    Screen::Settings(_) => "back",
                    Screen::Result { cleared: true } => "title",
                    Screen::Result { cleared: false } => "retry",
                    Screen::Playing => unreachable!(),
                };
                coordinator.open(focus_scope(view, PAGE_SCOPE, key))?;
            }
        }
        // Navigation is consumed by Fret. Resume is an independent menu action above its barrier.
        if screen == Screen::Paused
            && world
                .resource::<ActionMaps>()
                .primary()
                .is_some_and(|map| map.pause_policy(&settings::menu_context()).is_some())
        {
            self.resume_layer = Some(
                world.resource_mut::<ActionMaps>().push_context(
                    InputContextLayer::new(
                        settings::menu_context(),
                        200,
                        ModalPolicy::ConsumeMatched,
                    )
                    .for_seat(InputSeatId::PRIMARY),
                )?,
            );
        }
        if let Some(previous) = self.view.take() {
            previous.unmount(world);
        }
        if self.capture.take().is_some() {
            world.resource_mut::<InputCapture>().cancel();
        }
        if screen == Screen::Title && matches!(self.screen, Screen::Paused | Screen::Result { .. })
        {
            let instance = world.resource::<ArenaInstance>().0;
            let mut stopped = false;
            for (member, mut playback) in world
                .query::<(&SceneMember, &mut AudioPlayback)>()
                .iter_mut(world)
            {
                if member.0 == instance {
                    // Drop the voice now, since the fixed step is suspended on the title screen.
                    *playback = AudioPlayback::default();
                    playback.stop();
                    stopped = true;
                }
            }
            if stopped && world.contains_resource::<AudioMixer>() {
                let _ = world.run_system_once(reconcile_audio_voices);
            }
        }
        let pause_audio = screen.pauses_flight_audio();
        if self.screen.pauses_flight_audio() != pause_audio {
            let mut mixer = world.resource_mut::<AudioMixer>();
            for bus in [
                AudioBusId::SFX,
                AudioBusId::BGM,
                AudioBusId::VOICE,
                AudioBusId::new(ARRIVAL_BUS),
            ] {
                mixer.set_bus_paused(&bus, pause_audio)?;
            }
        }
        self.screen = screen;
        self.view = next;
        self.note = note;
        self.sync_view = self.view.is_some();
        self.clock.set_playing(world, screen == Screen::Playing)?;
        Ok(())
    }

    fn set_note(&mut self, note: impl Into<String>) {
        self.note = note.into();
        self.sync_view = true;
    }

    #[cfg(any(not(target_arch = "wasm32"), test))]
    pub(super) fn ui_id(&self) -> Option<UiId> {
        self.view.as_ref().map(View::id)
    }

    fn request_sector(&mut self, world: &mut World, sector: Sector) -> SystemResult {
        if self.pending.is_none() {
            let pending = world.resource_scope(|world, mut campaign: Mut<Campaign>| {
                campaign.request_sector(&mut world.resource_mut::<SceneManager>(), sector)
            })?;
            if let Some(pending) = pending {
                self.pending = Some(pending);
                self.set_note(format!("Entering Sector {}…", sector.number()));
            }
        }
        Ok(())
    }

    fn settle_scene(&mut self, world: &mut World) -> SystemResult {
        let campaign = world.resource::<Campaign>();
        if campaign.pending.is_some() {
            return Ok(());
        }
        if let Some(pending) = self.pending.take() {
            if world.resource::<ArenaInstance>().0 == pending.instance
                && campaign.sector == pending.sector
            {
                self.show(world, Screen::Playing, String::new())?;
            } else {
                let note = campaign
                    .switch_failure
                    .clone()
                    .unwrap_or_else(|| "Could not enter the selected sector.".into());
                self.set_note(note);
            }
            return self.refresh_view(world);
        }
        if self.screen != Screen::Playing {
            return Ok(());
        }
        let round = world.resource::<Round>();
        let (cleared, note) = match round.status() {
            RoundStatus::Running => return Ok(()),
            RoundStatus::Escaped => {
                let note = campaign.switch_failure.clone().unwrap_or_else(|| {
                    format!(
                        "Both relay sectors cleared. Flight time {:0.2}s.",
                        round.elapsed.as_secs_f32()
                    )
                });
                (true, note)
            }
            RoundStatus::Failed(Failure::ShieldDepleted) => {
                (false, "The courier lost its shields.".into())
            }
            RoundStatus::Failed(Failure::TimeExpired) => {
                (false, "The extraction window expired.".into())
            }
        };
        self.show(world, Screen::Result { cleared }, note)
    }

    fn read_capture(&mut self, world: &mut World) -> SystemResult {
        let Some(slot) = self.capture else {
            return Ok(());
        };
        let Some(result) = world.resource_mut::<InputCapture>().take_result() else {
            return Ok(());
        };
        SystemState::<MenuFocusCoordinator>::new(world)
            .get_mut(world)?
            .close(CAPTURE_SCOPE);
        self.capture = None;
        match result {
            InputCaptureResult::Captured(input) => {
                let result = world.resource_mut::<Settings>().rebind(slot, input);
                match result {
                    Ok(()) => {
                        settings::record_edits(world);
                        self.set_note("Binding updated.");
                    }
                    Err(error) => self.set_note(error.to_string()),
                }
            }
            InputCaptureResult::Cancelled => self.set_note("Rebinding cancelled."),
        }
        Ok(())
    }

    fn action(&mut self, world: &mut World, event: UiActionEvent) -> SystemResult {
        let Some(view) = self.view.as_ref().filter(|view| view.id() == event.ui) else {
            return Ok(());
        };
        let Some(action) = event.name.as_deref() else {
            return Ok(());
        };
        match &event.action {
            FretAction::SetPath {
                mode: EditMode::Absolute(value),
                phase,
                tx,
                ..
            } => {
                if *phase == EditPhase::Commit
                    && action == SECTOR_PATH
                    && self.screen == Screen::Title
                {
                    let unlocked = world.resource::<Campaign>().latest_unlocked() == Sector::Two;
                    let selected = i64::from(unlocked && *value == UiValue::I64(1));
                    view.accept_write(world, &event.action, action, UiValue::I64(selected));
                } else if let Some(control) = view.setting(action) {
                    if *phase == EditPhase::Commit
                        && let Some(canonical) =
                            control.apply(&mut world.resource_mut::<Settings>(), value)
                    {
                        settings::record_edits(world);
                        view.accept_write(world, &event.action, action, canonical);
                        self.sync_view = true;
                    }
                    if let Some(volume) = control.volume() {
                        let preview = &mut self.volume_previews[volume as usize];
                        match phase {
                            EditPhase::Live => {
                                if let Some(gain) = volume_gain(value) {
                                    *preview = Some((*tx, gain));
                                    view.set_volume_preview(world, volume, Some(gain));
                                }
                            }
                            EditPhase::Cancel | EditPhase::Commit
                                if preview.is_some_and(|(active, _)| active == *tx) =>
                            {
                                *preview = None;
                                let gain = volume.committed_gain(world.resource::<Settings>());
                                set_mixer_gain(world, volume, gain)?;
                                view.set_volume_preview(world, volume, None);
                            }
                            _ => {}
                        }
                    }
                }
                return Ok(());
            }
            FretAction::Trigger { .. } => {}
            _ => return Ok(()),
        }
        if action == "menu-focus" {
            play_menu_sound(world, false);
            return Ok(());
        }
        if action == "callsign-submit" {
            settings::save(world)?;
            return Ok(());
        }
        play_menu_sound(world, true);
        if action == "retry-save" {
            return super::storage::retry(world);
        }
        if action == "quit" {
            world.resource_mut::<AppExitRequests>().request_exit();
            return Ok(());
        }
        if self.pending.is_some() {
            return Ok(());
        }
        match (self.screen, action) {
            (Screen::Title, "continue") => {
                let sector = world.resource::<Campaign>().latest_unlocked();
                self.request_sector(world, sector)?;
            }
            (Screen::Title, "new-run") => self.request_sector(world, Sector::One)?,
            (Screen::Title, "launch-sector") => {
                let sector = if view.selected_sector(world) == 0 {
                    Sector::One
                } else if world.resource::<Campaign>().latest_unlocked() == Sector::Two {
                    Sector::Two
                } else {
                    self.set_note("Clear Sector 1 to unlock Sector 2.");
                    return Ok(());
                };
                self.request_sector(world, sector)?;
            }
            (Screen::Title, "settings") => {
                self.show(world, Screen::Settings(MenuOrigin::Title), String::new())?
            }
            (Screen::Paused, "settings") => {
                self.show(world, Screen::Settings(MenuOrigin::Paused), String::new())?
            }
            (Screen::Paused, "resume") => self.show(world, Screen::Playing, String::new())?,
            (Screen::Paused | Screen::Result { cleared: false }, "retry") => {
                let sector = world.resource::<Campaign>().sector;
                self.request_sector(world, sector)?;
            }
            (Screen::Paused | Screen::Result { .. }, "title") => {
                self.show(world, Screen::Title, String::new())?
            }
            (Screen::Settings(origin), "back") => {
                settings::save(world)?;
                let screen = match origin {
                    MenuOrigin::Title => Screen::Title,
                    MenuOrigin::Paused => Screen::Paused,
                };
                self.show(world, screen, String::new())?;
            }
            (Screen::Settings(_), "reset-defaults") => {
                world.resource_mut::<Settings>().reset_bindings();
                settings::record_edits(world);
                self.set_note("Default bindings restored.");
            }
            (Screen::Settings(_), binding) if self.capture.is_none() => {
                if let Some(slot) = view.binding(binding) {
                    let mut policy = CapturePolicy::for_seat(
                        world.resource::<ActionMaps>(),
                        InputSeatId::PRIMARY,
                    );
                    policy.allowed_devices = match slot.device {
                        settings::BindDevice::Keyboard => CaptureDevices::KeyboardMouse,
                        settings::BindDevice::Gamepad => CaptureDevices::Gamepad,
                    };
                    SystemState::<MenuFocusCoordinator>::new(world)
                        .get_mut(world)?
                        .open(focus_scope(view, CAPTURE_SCOPE, binding))?;
                    world.resource_mut::<InputCapture>().begin_with_policy(
                        InputWindowId::PRIMARY,
                        InputSeatId::PRIMARY,
                        true,
                        policy,
                    );
                    self.capture = Some(slot);
                    self.set_note("Press a new control.");
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn refresh_view(&mut self, world: &mut World) -> SystemResult {
        if let Some(warnings) = world.get_resource::<super::storage::SaveWarnings>()
            && *warnings != self.save_warnings
        {
            self.save_warnings.clone_from(warnings);
            self.sync_view = true;
        }
        if matches!(self.screen, Screen::Settings(_))
            && let Some(prompts) = settings::Prompts::from_world(world)
        {
            let source = (
                prompts.family,
                world
                    .resource::<ActionMaps>()
                    .evaluator()
                    .revision(InputSeatId::PRIMARY),
            );
            if self.prompt_source != Some(source) {
                self.sync_view = true;
                self.prompt_source = Some(source);
            }
            if self.capture.is_some() {
                self.note = format!(
                    "Press a new control. {} cancels.",
                    prompts.navigation("ui.cancel")
                );
            }
        }
        if matches!(self.screen, Screen::Settings(_))
            && self.projected_settings.as_ref() != Some(world.resource::<Settings>())
        {
            self.sync_view = true;
        }
        if std::mem::take(&mut self.sync_view)
            && let Some(view) = &self.view
        {
            let settings = world.resource::<Settings>().clone();
            let note = self.note.as_str();
            view.sync(world, &settings, note, self.capture)?;
            self.projected_settings = Some(settings);
        }
        Ok(())
    }

    fn refresh_volume_previews(&self, world: &mut World) -> SystemResult {
        if self.volume_previews.iter().any(Option::is_some) {
            for (volume, preview) in VolumeSetting::ALL.into_iter().zip(self.volume_previews) {
                if let Some((_, gain)) = preview {
                    set_mixer_gain(world, volume, gain)?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn install(world: &mut World) -> SystemResult {
    let sounds = MenuSounds::register(world)?;
    world.insert_resource(sounds);
    let mut flow = MenuFlow::new();
    flow.show(world, Screen::Title, String::new())?;
    world.insert_resource(flow);
    Ok(())
}

pub(super) fn sync_title_progress(world: &mut World) {
    let unlocked = world.resource::<Campaign>().latest_unlocked() == Sector::Two;
    if world.contains_resource::<MenuFlow>() {
        world.resource_scope(|world, flow: Mut<MenuFlow>| {
            if flow.screen == Screen::Title
                && let Some(view) = &flow.view
            {
                view.sync_title_unlock(world, unlocked);
            }
        });
    }
}

#[derive(Default)]
pub(super) struct MenuReaders {
    actions: MessageCursor<UiActionEvent>,
}

pub(super) fn route(world: &mut World, mut readers: Local<MenuReaders>) -> SystemResult {
    if !world.contains_resource::<MenuFlow>() {
        return settings::apply(world);
    }
    let actions = readers
        .actions
        .read(world.resource::<Messages<UiActionEvent>>())
        .cloned()
        .collect::<Vec<_>>();
    world.resource_scope(|world, mut flow: Mut<MenuFlow>| {
        let capturing = flow.capture.is_some();
        flow.read_capture(world)?;
        let initial = flow.screen;
        for event in actions {
            if !capturing && flow.capture.is_none() {
                flow.action(world, event)?;
            }
        }
        settings::apply(world)?;
        if initial == flow.screen && world.resource::<Campaign>().pending.is_none() {
            match flow.screen {
                Screen::Playing if world.resource::<ActionState>().just_pressed("pause") => {
                    flow.show(world, Screen::Paused, String::new())?
                }
                Screen::Paused
                    if world
                        .resource::<ActionState>()
                        .just_pressed_in(&settings::menu_context(), "ui.pause_toggle") =>
                {
                    flow.show(world, Screen::Playing, String::new())?
                }
                _ => {}
            }
        }
        flow.refresh_view(world)?;
        flow.refresh_volume_previews(world)
    })
}

pub(super) fn settle_scene(world: &mut World) -> SystemResult {
    if world.contains_resource::<MenuFlow>() {
        world.resource_scope(|world, mut flow: Mut<MenuFlow>| flow.settle_scene(world))?;
    }
    Ok(())
}

pub(super) fn save_on_exit(world: &mut World) -> SystemResult {
    if world.resource::<AppExitRequests>().requested().is_some() {
        settings::save(world)?;
    }
    Ok(())
}

fn set_mixer_gain(world: &mut World, volume: VolumeSetting, gain: f32) -> SystemResult {
    let Some(mut mixer) = world.get_resource_mut::<AudioMixer>() else {
        return Ok(());
    };
    let buses = match volume {
        VolumeSetting::Master => [Some(AudioBusId::MASTER), None, None],
        VolumeSetting::Sfx => [
            Some(AudioBusId::SFX),
            Some(AudioBusId::new(ARRIVAL_BUS)),
            Some(AudioBusId::new(MENU_BUS)),
        ],
    };
    for bus in buses.into_iter().flatten() {
        if mixer
            .bus_settings(&bus)
            .is_some_and(|old| old.volume != gain)
        {
            mixer.set_bus_volume(&bus, gain)?;
        }
    }
    Ok(())
}

fn play_menu_sound(world: &mut World, confirm: bool) {
    let sounds = world.resource::<MenuSounds>();
    let handle = if confirm {
        sounds.confirm
    } else {
        sounds.focus
    };
    if let Some(clip) = world.resource::<Assets<AudioClip>>().get(handle).cloned() {
        let _ = world
            .resource_mut::<AudioMixer>()
            .play_one_shot(&clip, &AudioBusId::new(MENU_BUS));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara::app::{
        FrameIntent, FrameIntentSet, RuntimeInstance, RuntimeState, RuntimeTimeSettings,
    };
    use nara::asset::AssetPlugin;
    use nara::audio::{AudioBusMeter, AudioPlugin, PlaybackState};
    use nara::ecs::schedule::IntoScheduleConfigs;
    use nara::render_wgpu::ScreenFadeSettings;

    use super::*;
    use crate::{PilotInput, simulation::GameplayActive};

    #[test]
    fn returning_to_title_stops_flight_audio_while_menu_audio_plays() {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            AudioPlugin::mock(),
            nara::input::InputPlugin,
            nara::ui::UiPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        let instance = SceneManager::default().load_scene(Sector::One.asset().unwrap());
        world.insert_resource(ArenaInstance(instance));
        world.insert_resource(Campaign::default());
        world.insert_resource(Settings::default());
        world.insert_resource(PilotInput::default());
        let clip = crate::audio::Sounds::register(world).unwrap().escaped;
        let arrival = AudioBusId::new(ARRIVAL_BUS);
        let menu = AudioBusId::new(MENU_BUS);
        let mut mixer = world.resource_mut::<AudioMixer>();
        mixer.add_bus(arrival.clone()).unwrap();
        mixer.add_bus(menu.clone()).unwrap();
        let flight = [AudioBusId::SFX, arrival.clone()].map(|bus| {
            let mut player = AudioPlayer::one_shot(clip);
            player.bus = bus;
            world.spawn((SceneMember(instance), player)).id()
        });

        let step = FixedTime::DEFAULT_TIMESTEP;
        app.step_fixed(step).unwrap();
        let world = app.world_mut().unwrap();
        let mut flow = MenuFlow::new();
        flow.show(world, Screen::Paused, String::new()).unwrap();
        for entity in flight {
            let playback = world.get::<AudioPlayback>(entity).unwrap();
            assert_eq!(playback.state(), PlaybackState::Paused);
            assert!(playback.position().is_some());
        }
        let cue = world
            .resource::<Assets<AudioClip>>()
            .get(clip)
            .unwrap()
            .clone();
        world
            .resource_mut::<AudioMixer>()
            .play_one_shot(&cue, &menu)
            .unwrap();

        flow.show(world, Screen::Title, String::new()).unwrap();
        for entity in flight {
            assert!(
                world
                    .get::<AudioPlayback>(entity)
                    .unwrap()
                    .position()
                    .is_none()
            );
        }
        let mut mixer = world.resource_mut::<AudioMixer>();
        mixer.advance_mock(step);
        let meters = mixer.meter_snapshot();
        assert_eq!(meters[&AudioBusId::SFX], AudioBusMeter::default());
        assert_eq!(meters[&arrival], AudioBusMeter::default());
        assert!(meters[&menu].peak_left > 0.01);
    }

    #[test]
    fn menu_clock_stops_fixed_ticks_without_pausing_the_host_or_input() {
        let mut app = App::new();
        app.insert_resource(PilotInput::default()).unwrap();
        let fade = ScreenFadeSettings {
            enabled: true,
            color: Color::BLACK,
            alpha: 1.0,
        };
        let camera = app
            .world_mut()
            .unwrap()
            .spawn((super::super::world::ArenaCamera, fade))
            .id();
        app.add_systems(Update, super::super::world::update_fade)
            .unwrap();
        let mut clock = FlightClock::default();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<RuntimeTimeSettings>()
            .set_time_scale(1.5)
            .unwrap();
        clock.set_playing(world, false).unwrap();
        clock.set_playing(world, false).unwrap();
        app.add_systems(
            FrameIntent,
            (move |world: &mut World| {
                if world.resource::<RealTime>().frame == 2 {
                    clock.set_playing(world, true).unwrap();
                }
            })
            .in_set(FrameIntentSet::Collect),
        )
        .unwrap();
        let mut runtime = RuntimeInstance::start(app).unwrap();
        assert_eq!(runtime.state(), RuntimeState::Running);
        let elapsed = Duration::from_millis(34);
        runtime.drive(elapsed).unwrap();
        assert!(!runtime.world().resource::<GameplayActive>().0);
        assert_eq!(runtime.world().resource::<FixedTime>().tick(), 0);
        assert_eq!(
            runtime.world().get::<ScreenFadeSettings>(camera),
            Some(&fade)
        );
        runtime.drive(elapsed).unwrap();
        assert!(runtime.world().resource::<GameplayActive>().0);
        assert!(
            runtime
                .world()
                .get::<ScreenFadeSettings>(camera)
                .unwrap()
                .alpha
                < 1.0
        );
        assert_eq!(
            runtime
                .world()
                .resource::<RuntimeTimeSettings>()
                .time_scale(),
            1.5
        );
        assert_eq!(runtime.world().resource::<FixedTime>().tick(), 0);
        runtime.drive(elapsed).unwrap();
        assert!(runtime.world().resource::<FixedTime>().tick() > 0);
    }
}
