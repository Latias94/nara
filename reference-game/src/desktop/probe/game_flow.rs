use std::{
    error::Error,
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use nara::{
    app::RuntimeTimeSettings,
    audio::AudioBusId,
    ecs::{
        Mut,
        bevy_ecs::message::{MessageCursor, MessageWriter, Messages},
        schedule::IntoScheduleConfigs,
    },
    input::{
        ButtonTransitionPhase::{Pressed, Released},
        InputBinding, InputEdge, InputEdgeKind, InputPointerId, InputSeatId, InputSet,
        InputWindowEvent, InputWindowId, MouseWheelUnit, TouchPhase,
    },
    prelude::*,
    render_wgpu::{
        PostProcess2d,
        desktop::{DesktopPresentation, DesktopPresentedFrame},
    },
    save::SaveStore,
    ui::{
        UiRuntimeKey, UiScrollView, UiSurfaceId, UiTextInput, UiWidgetEvent,
        kernel::{UiFrame, UiKey, UiLocalKey, UiPaintPrimitive, UiPoint, UiRootKey, UiRootStatus},
        latest_presented_ui_frame,
        presentation::ui_font_faces,
    },
    window::{Window, WindowImeState, WindowMode},
};

use crate::{
    Failure, Round, RoundStatus,
    audio::{ARRIVAL_BUS, MENU_BUS},
    campaign::{Campaign, PROGRESS_SLOT, SaveSnapshot, Sector},
    simulation::ArenaInstance,
};

use super::super::{
    desktop_app,
    hud::{CALLSIGN_KEY, DOMAIN},
    menu::{MenuFlow, MenuOrigin, Screen},
    settings::{BindDevice, BindingSlot, ControlAction, Settings},
};
use super::{CampaignRun, install_route, presented_game};

const GAMEPAD: u64 = 43;
const CALLSIGN: &str = "Relay-夜航";
const PAUSE: BindingSlot = BindingSlot {
    action: ControlAction::Pause,
    device: BindDevice::Keyboard,
};

#[derive(Resource)]
pub(super) struct ScriptedRoute(pub(super) bool);

#[derive(Default, Resource)]
struct ProbeInput(Vec<InputEdgeKind>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Step {
    #[default]
    Title,
    AdjustSettings,
    WindowMode,
    DisableBloom,
    Rebind,
    Capture,
    Callsign,
    Preedit,
    Commit,
    CancelPreedit,
    CheckCancelled,
    LeaveSettings,
    Start,
    BeginFlight,
    Fly,
    Paused,
    PausedSettings,
    Resume,
    TimeOut,
    Retry,
    CheckRetry,
    Complete,
    ReturnTitle,
    ChooseSector,
    SelectSector,
    CheckSelected,
    CheckAutomaticAdvance,
}

#[derive(Clone)]
struct Receipt {
    settings: Settings,
    progress: SaveSnapshot,
    width: u32,
    height: u32,
    quiet_frames: u32,
    buffer_uploads: u64,
    rumble_pulses: u32,
    title_world_instances: usize,
    playing_world_instances: usize,
}

#[derive(Resource)]
struct Verification {
    result: Arc<OnceLock<Result<Receipt, String>>>,
    deadline: Instant,
    step: Step,
    epoch: u64,
    input_after: u64,
    focus: Option<Entity>,
    ui_events: MessageCursor<UiWidgetEvent>,
    rumble: MessageCursor<GamepadRumble>,
    rumble_pulses: u32,
    flight_origin: Vec2,
    paused: Option<(SceneInstanceId, Round)>,
    progress: Option<SaveSnapshot>,
    quiet_frames: u32,
    buffer_uploads: u64,
    title_world_instances: usize,
    playing_world_instances: usize,
    steady_frame: Option<u64>,
    trace: bool,
}

pub(in crate::desktop) fn verify_r3(app: &mut App, save_dir: &Path) -> Result<(), Box<dyn Error>> {
    let result = Arc::new(OnceLock::new());
    app.insert_resource(Verification {
        result: Arc::clone(&result),
        deadline: Instant::now() + Duration::from_secs(115),
        step: Step::default(),
        epoch: 0,
        input_after: 0,
        focus: None,
        ui_events: MessageCursor::default(),
        rumble: MessageCursor::default(),
        rumble_pulses: 0,
        flight_origin: Vec2::ZERO,
        paused: None,
        progress: None,
        quiet_frames: 0,
        buffer_uploads: 0,
        title_world_instances: 0,
        playing_world_instances: 0,
        steady_frame: None,
        trace: std::env::var_os("NARA_VERIFY_R3_TRACE").is_some(),
    })?
    .insert_resource(ScriptedRoute(false))?
    .init_resource::<ProbeInput>()?
    .add_systems(First, project_probe_input.before(InputSet::ProjectInput))?
    .add_systems(Last, tick)?;
    install_route(app, false, CampaignRun::BothSectors)?;
    let exit = app.run()?;
    let receipt = result
        .get()
        .ok_or("the window closed before the game flow finished")?
        .as_ref()
        .map_err(String::as_str)?;
    if exit != AppExit::Success {
        return Err("the game flow did not request successful exit".into());
    }
    let store = SaveStore::in_dir(save_dir);
    if store.load::<SaveSnapshot>(PROGRESS_SLOT)? != receipt.progress {
        return Err("the progress slot did not preserve the verified sector scores".into());
    }
    let mut reopened = desktop_app(false, Some(store))?;
    verify_reopened(reopened.world_mut()?, &receipt.settings)?;
    reopened.finish()?;
    println!(
        "NIGHT_RELAY_R3 title=true settings=true bloom_disabled=true callsign={} ime_commit=true ime_cancel=true scroll=true rebind=true pause_resume=true retry=true sector_select=true automatic_advance=true settings_round_trip=true progress_round_trip=true rumble_pulses={} steady_zero_frames={} steady_buffer_writes={} title_world_instances={} playing_world_instances={} presented={}x{}",
        receipt.settings.callsign,
        receipt.rumble_pulses,
        receipt.quiet_frames,
        receipt.buffer_uploads,
        receipt.title_world_instances,
        receipt.playing_world_instances,
        receipt.width,
        receipt.height,
    );
    Ok(())
}

fn tick(world: &mut World) {
    world.resource_scope(|world, mut probe: Mut<Verification>| {
        let previous = probe.step;
        let result = probe.observe(world);
        if probe.trace && previous != probe.step {
            eprintln!("NIGHT_RELAY_R3_STEP {:?} frame={}", probe.step, probe.epoch);
        }
        if !world.resource::<ProbeInput>().0.is_empty() {
            // Input written in Last first reaches projection in the next frame.
            probe.input_after = world.resource::<RealTime>().frame;
        }
        let Some(result) = result.transpose() else {
            return;
        };
        let success = result.is_ok();
        let _ = probe.result.set(result);
        let mut exit = world.resource_mut::<AppExitRequests>();
        if success {
            exit.request_success();
        } else {
            exit.request_exit();
        }
    });
}

fn project_probe_input(mut queued: ResMut<ProbeInput>, mut ingress: MessageWriter<InputEdge>) {
    if queued.0.is_empty() {
        return;
    }
    // The scripted input follows any native focus edges already queued by the window host.
    let focus = InputEdgeKind::Window(InputWindowEvent::Focused(true));
    ingress.write_batch(
        std::iter::once(focus)
            .chain(queued.0.drain(..))
            .map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
    );
}

impl Verification {
    fn observe(&mut self, world: &mut World) -> Result<Option<Receipt>, String> {
        if Instant::now() >= self.deadline {
            let diagnostics = world.get_resource::<nara::ui::UiAdapterDiagnostics>();
            let presentation = world.resource::<DesktopPresentation>();
            return Err(format!(
                "game flow timed out in {:?}, screen {:?}, capture {:?}, last accepted frame {}, last present {:?}, render error {:?}, {} rumble pulses, {} steady frames, UI {:?}",
                self.step,
                world.resource::<MenuFlow>().screen,
                world.resource::<MenuFlow>().capture,
                self.epoch,
                presentation.latest().map(|frame| frame.frame_index),
                presentation.last_error(),
                self.rumble_pulses,
                self.quiet_frames,
                diagnostics.map(nara::ui::UiAdapterDiagnostics::as_slice)
            ));
        }
        for event in self
            .ui_events
            .read(world.resource::<Messages<UiWidgetEvent>>())
        {
            if let UiWidgetEvent::Focused { target, .. } = event {
                self.focus = Some(*target);
            }
        }
        self.rumble_pulses += self
            .rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .filter(|request| matches!(request, GamepadRumble::Pulse { .. }))
            .count() as u32;
        let Some((presented, frame)) = accepted(world, self.epoch.max(self.input_after)) else {
            return Ok(None);
        };
        self.epoch = presented.frame_index;
        let screen = world.resource::<MenuFlow>().screen;
        if !frame_matches(screen, &frame) {
            return Ok(None);
        }

        match self.step {
            Step::Title if screen == Screen::Title => {
                verify_arrival_bus(world, world.resource::<Settings>())?;
                self.title_world_instances = presented.world_sprite_instances;
                if self.focus_menu_control(world, &frame, "settings") {
                    pad(world, GamepadButton::South);
                    self.step = Step::AdjustSettings;
                }
            }
            Step::AdjustSettings if screen == Screen::Settings(MenuOrigin::Title) => {
                let master = hit(&frame, "master", 0.36);
                let sfx = hit(&frame, "sfx", 0.58);
                let muted = hit(&frame, "muted", 0.5);
                if let (Some(master), Some(sfx), Some(muted)) = (master, sfx, muted) {
                    click(world, master);
                    click(world, sfx);
                    click(world, muted);
                    self.step = Step::WindowMode;
                }
            }
            Step::WindowMode => {
                let settings = world.resource::<Settings>();
                require(
                    (0.28..0.45).contains(&settings.master)
                        && (0.48..0.70).contains(&settings.sfx)
                        && settings.muted,
                    "settings controls did not apply both volume sliders and mute",
                )?;
                verify_mixer(world, settings)?;
                verify_arrival_bus(world, settings)?;
                if press(world, &frame, "window-mode", 0.94) {
                    self.step = Step::DisableBloom;
                }
            }
            Step::DisableBloom => {
                require(
                    world.resource::<Settings>().borderless,
                    "window mode picker did not select borderless",
                )?;
                require(
                    world.resource::<Settings>().bloom
                        && world.resource::<PostProcess2d>().bloom.is_some(),
                    "Bloom was inactive before toggling the setting",
                )?;
                if press(world, &frame, "bloom", 0.5) {
                    self.step = Step::Rebind;
                } else {
                    scroll(world, &frame, -3.0);
                }
            }
            Step::Rebind => {
                require(
                    !world.resource::<Settings>().bloom
                        && world.resource::<PostProcess2d>().bloom.is_none(),
                    "the Bloom toggle did not disable the live effect",
                )?;
                if press(world, &frame, "rebind-pause-keyboard", 0.5) {
                    require(
                        scroll_offset(world) > 0.0,
                        "pause rebinding did not require scrolling",
                    )?;
                    self.step = Step::Capture;
                } else {
                    scroll(world, &frame, -3.0);
                }
            }
            Step::Capture => {
                let capture = world.resource::<MenuFlow>().capture;
                require(
                    capture == Some(PAUSE),
                    &format!(
                        "the presented pause control did not start keyboard capture (active: {capture:?})"
                    ),
                )?;
                key(world, KeyCode::KeyP);
                self.step = Step::Callsign;
            }
            Step::Callsign => {
                require(
                    world.resource::<Settings>().binding(PAUSE) == InputBinding::Key(KeyCode::KeyP),
                    "the captured keyboard pause binding was not committed",
                )?;
                if press(world, &frame, "callsign", 0.5) {
                    self.step = Step::Preedit;
                } else {
                    scroll(world, &frame, -3.0);
                }
            }
            Step::Preedit => {
                let ime = world.query::<&WindowImeState>().single(world).ok().copied();
                if !ime.is_some_and(|ime| ime.enabled && ime.candidate_rect.is_some()) {
                    return Ok(None);
                }
                select_text(world);
                send(world, InputEdgeKind::Ime(ImeEventKind::Enabled));
                preedit(world, CALLSIGN);
                self.step = Step::Commit;
            }
            Step::Commit => {
                require(
                    world.resource::<Settings>().callsign != CALLSIGN
                        && callsign_value(world).as_deref() != Some(CALLSIGN),
                    "IME preedit changed the saved callsign",
                )?;
                if has_callsign_glyphs(world, &frame, "callsign", CALLSIGN.len()) {
                    send(
                        world,
                        InputEdgeKind::Ime(ImeEventKind::Commit(CALLSIGN.into())),
                    );
                    self.step = Step::CancelPreedit;
                }
            }
            Step::CancelPreedit => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "IME commit did not publish the callsign exactly once",
                )?;
                preedit(world, "かな");
                self.step = Step::CheckCancelled;
            }
            Step::CheckCancelled => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "the independent preedit modified committed text",
                )?;
                if has_callsign_glyphs(world, &frame, "callsign", CALLSIGN.len() + "かな".len()) {
                    send(world, InputEdgeKind::Ime(ImeEventKind::Disabled));
                    self.step = Step::LeaveSettings;
                }
            }
            Step::LeaveSettings => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "IME cancellation changed the committed callsign",
                )?;
                if !has_callsign_glyphs(world, &frame, "callsign", CALLSIGN.len()) {
                    return Ok(None);
                }
                if self.focus_menu_control(world, &frame, "back") {
                    key(world, KeyCode::Enter);
                    self.step = Step::Start;
                }
            }
            Step::Start if screen == Screen::Title => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "IME cancellation did not preserve the callsign",
                )?;
                if self.focus_menu_control(world, &frame, "new-run") {
                    key(world, KeyCode::Enter);
                    self.step = Step::BeginFlight;
                }
            }
            Step::BeginFlight if screen == Screen::Playing => {
                let controls = hud_controls(&frame);
                let callsign_painted = has_callsign_glyphs(
                    world,
                    &frame,
                    CALLSIGN_KEY,
                    "Callsign  ".len() + CALLSIGN.len(),
                );
                if !controls.is_some_and(|controls| controls.contains("P  Pause"))
                    || !callsign_painted
                {
                    let round = world.resource::<Round>();
                    if round.elapsed > Duration::from_millis(500) {
                        let callsign = text_layout(&frame, CALLSIGN_KEY);
                        return Err(format!(
                            "the presented HUD missed controls or CJK callsign (controls {controls:?}, callsign layout {:?})",
                            callsign.map(|layout| (
                                layout.lines().last().map(|line| line.text_range()),
                                layout.glyphs().len(),
                                layout.diagnostics()
                            ))
                        ));
                    }
                    return Ok(None);
                }
                self.playing_world_instances = presented.world_sprite_instances;
                self.flight_origin = world.resource::<Round>().position();
                stick(world, 0.85);
                self.step = Step::Fly;
            }
            Step::Fly => {
                let moved = world
                    .resource::<Round>()
                    .position()
                    .distance(self.flight_origin)
                    > 0.5;
                if moved
                    && hud_controls(&frame).is_some_and(|controls| controls.contains("Left Stick"))
                {
                    require(
                        world.resource::<ActiveInputDevice>().primary()
                            == InputDeviceKind::Gamepad(GAMEPAD),
                        "the gamepad stick did not become the active device",
                    )?;
                    stick(world, 0.0);
                    key(world, KeyCode::KeyP);
                    self.step = Step::Paused;
                }
            }
            Step::Paused if screen == Screen::Paused => {
                self.paused = Some((
                    world.resource::<ArenaInstance>().0,
                    world.resource::<Round>().clone(),
                ));
                if press(world, &frame, "settings", 0.5) {
                    self.step = Step::PausedSettings;
                }
            }
            Step::PausedSettings if screen == Screen::Settings(MenuOrigin::Paused) => {
                self.verify_paused(world)?;
                key(world, KeyCode::Escape);
                self.step = Step::Resume;
            }
            Step::Resume if screen == Screen::Paused => {
                self.verify_paused(world)?;
                let window = world
                    .query::<&Window>()
                    .single(world)
                    .map_err(|error| error.to_string())?;
                require(
                    window.mode == WindowMode::BorderlessFullscreen,
                    "the selected window mode was lost",
                )?;
                key(world, KeyCode::KeyP);
                self.step = Step::TimeOut;
            }
            Step::TimeOut if screen == Screen::Playing => {
                let (instance, before) =
                    self.paused.as_ref().ok_or("no paused round was recorded")?;
                require(
                    *instance == world.resource::<ArenaInstance>().0
                        && world.resource::<Round>().elapsed >= before.elapsed,
                    "the rebound pause key did not resume the original round",
                )?;
                verify_flight_audio_pause(world, false)?;
                set_time_scale(world, 8.0)?;
                self.step = Step::Retry;
            }
            Step::Retry if screen == (Screen::Result { cleared: false }) => {
                require(
                    world.resource::<Round>().status() == RoundStatus::Failed(Failure::TimeExpired),
                    "the live round did not exhaust its timer",
                )?;
                verify_flight_audio_pause(world, false)?;
                if press(world, &frame, "retry", 0.5) {
                    self.step = Step::CheckRetry;
                }
            }
            Step::CheckRetry if screen == Screen::Playing => {
                let (instance, _) = self.paused.as_ref().ok_or("no prior round was recorded")?;
                require(
                    *instance != world.resource::<ArenaInstance>().0
                        && world.resource::<Campaign>().sector == Sector::One
                        && world.resource::<Round>().status() == RoundStatus::Running,
                    "retry did not activate a clean round in the current sector",
                )?;
                set_time_scale(world, 1.0)?;
                world.resource_mut::<ScriptedRoute>().0 = true;
                self.step = Step::Complete;
            }
            Step::Complete if screen == (Screen::Result { cleared: true }) => {
                let progress = world.resource::<Campaign>().progress;
                require(
                    progress.sector_one_best_ms.is_some()
                        && progress.sector_two_best_ms.is_some()
                        && self.rumble_pulses > 0,
                    "the replay did not complete both sectors and produce rumble",
                )?;
                self.progress = Some(progress);
                self.step = Step::ReturnTitle;
            }
            Step::ReturnTitle => {
                if press(world, &frame, "title", 0.5) {
                    self.step = Step::ChooseSector;
                }
            }
            Step::ChooseSector if screen == Screen::Title => {
                require(
                    hit(&frame, "continue", 0.5).is_some(),
                    "Continue stayed locked after clearing Sector 1",
                )?;
                if press(world, &frame, "sector-picker", 0.08) {
                    self.step = Step::SelectSector;
                }
            }
            Step::SelectSector => {
                if press(world, &frame, "launch-sector", 0.5) {
                    self.step = Step::CheckSelected;
                }
            }
            Step::CheckSelected if screen == Screen::Playing => {
                let campaign = world.resource::<Campaign>();
                require(
                    campaign.sector == Sector::One && Some(campaign.progress) == self.progress,
                    "sector selection discarded progress or launched the wrong sector",
                )?;
                self.step = Step::CheckAutomaticAdvance;
            }
            Step::CheckAutomaticAdvance
                if screen == Screen::Playing
                    && world.resource::<Campaign>().sector == Sector::Two =>
            {
                let progress = world.resource::<Campaign>().progress;
                let previous = self.progress.ok_or("prior scores are missing")?;
                require(
                    progress.sector_one_best_ms <= previous.sector_one_best_ms
                        && progress.sector_one_best_ms.is_some()
                        && progress.sector_two_best_ms == previous.sector_two_best_ms,
                    "replaying Sector 1 changed the wrong score",
                )?;
                if world.resource::<PostProcess2d>().screen_fade.is_none() {
                    self.record_steady(presented);
                }
                if self.quiet_frames >= 8 {
                    return Ok(Some(Receipt {
                        settings: world.resource::<Settings>().clone(),
                        progress,
                        width: presented.extent.width,
                        height: presented.extent.height,
                        quiet_frames: self.quiet_frames,
                        buffer_uploads: self.buffer_uploads,
                        rumble_pulses: self.rumble_pulses,
                        title_world_instances: self.title_world_instances,
                        playing_world_instances: self.playing_world_instances,
                    }));
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn focus_menu_control(&self, world: &mut World, frame: &UiFrame, target: &str) -> bool {
        let Some(entity) = menu_entity(world, target) else {
            return false;
        };
        let focused = self.focus == Some(entity) && hit(frame, target, 0.5).is_some();
        if !focused {
            key(world, KeyCode::Tab);
        }
        focused
    }

    fn verify_paused(&self, world: &World) -> Result<(), String> {
        let (instance, before) = self.paused.as_ref().ok_or("pause did not retain a round")?;
        require(
            *instance == world.resource::<ArenaInstance>().0 && before == world.resource::<Round>(),
            "opening and closing settings changed the paused scene, position, shields or time",
        )?;
        verify_flight_audio_pause(world, true)
    }

    fn record_steady(&mut self, frame: DesktopPresentedFrame) {
        let adjacent = self
            .steady_frame
            .replace(frame.frame_index)
            .is_some_and(|previous| previous + 1 == frame.frame_index);
        if !adjacent {
            self.quiet_frames = 0;
            self.buffer_uploads = 0;
        }
        let work = frame.work;
        if work.created_texture_calls == 0 && work.created_buffer_calls == 0 {
            self.quiet_frames += 1;
            self.buffer_uploads += work.issued_buffer_write_calls;
        } else {
            self.quiet_frames = 0;
            self.buffer_uploads = 0;
        }
    }
}

fn verify_reopened(world: &mut World, expected: &Settings) -> Result<(), String> {
    let saved = world.resource::<Settings>();
    require(
        saved == expected
            && saved.callsign == CALLSIGN
            && saved.borderless
            && saved.muted
            && !saved.bloom
            && saved.binding(PAUSE) == InputBinding::Key(KeyCode::KeyP),
        "a fresh app did not load the non-default settings",
    )?;
    let window = world
        .query::<&Window>()
        .single(world)
        .map_err(|error| error.to_string())?;
    require(
        window.mode == WindowMode::BorderlessFullscreen,
        "persisted window mode was not applied",
    )?;
    verify_mixer(world, expected)?;
    let effects = world.resource::<PostProcess2d>();
    require(
        effects.bloom.is_none(),
        "persisted bloom state was not applied",
    )?;
    let map = world
        .resource::<ActionMaps>()
        .get(InputSeatId::PRIMARY)
        .ok_or("no fresh action map")?;
    require(
        map.bindings().iter().any(|entry| {
            entry.action.as_str() == "pause" && entry.input == InputBinding::Key(KeyCode::KeyP)
        }),
        "persisted pause mapping was not applied",
    )
}

fn verify_mixer(world: &World, settings: &Settings) -> Result<(), String> {
    let mixer = world.resource::<AudioMixer>();
    let master = mixer
        .bus_settings(&AudioBusId::MASTER)
        .ok_or("master bus unavailable")?;
    let sfx = mixer
        .bus_settings(&AudioBusId::SFX)
        .ok_or("effects bus unavailable")?;
    let menu = mixer
        .bus_settings(&AudioBusId::new(MENU_BUS))
        .ok_or("menu bus unavailable")?;
    require(
        master.volume == settings.master
            && master.muted == settings.muted
            && sfx.volume == settings.sfx
            && menu.volume == settings.sfx,
        "the live mixer did not adopt the audio settings",
    )
}

fn verify_flight_audio_pause(world: &World, paused: bool) -> Result<(), String> {
    let mixer = world.resource::<AudioMixer>();
    require(
        mixer.bus_paused(&AudioBusId::SFX) == Some(paused)
            && mixer.bus_paused(&AudioBusId::new(ARRIVAL_BUS)) == Some(paused)
            && mixer.bus_paused(&AudioBusId::new(MENU_BUS)) == Some(false),
        "flight audio pause and menu audio did not match the current screen",
    )
}

fn verify_arrival_bus(world: &World, settings: &Settings) -> Result<(), String> {
    require(
        world
            .resource::<AudioMixer>()
            .bus_settings(&AudioBusId::new(ARRIVAL_BUS))
            .is_some_and(|arrival| arrival.volume == settings.sfx),
        "the arrival bus did not adopt the effects volume",
    )
}

fn accepted(world: &World, previous: u64) -> Option<(DesktopPresentedFrame, Arc<UiFrame>)> {
    let (present, _) = presented_game(
        world.resource::<DesktopPresentation>(),
        world.get_resource(),
    )?;
    if present.frame_index <= previous {
        return None;
    }
    let (receipt, frame) = latest_presented_ui_frame(world, UiSurfaceId::new(1)?)?;
    (receipt.presentation_epoch() == present.frame_index).then_some((present, frame))
}

fn frame_matches(screen: Screen, frame: &UiFrame) -> bool {
    let key = match screen {
        Screen::Title => "menu-title",
        Screen::Playing => return !frame.blocks_unhandled_input(),
        Screen::Paused => "menu-paused",
        Screen::Settings(_) => "menu-settings",
        Screen::Result { .. } => "menu-result",
    };
    let Ok(root) = UiRootKey::runtime(DOMAIN, key) else {
        return false;
    };
    frame.blocks_unhandled_input()
        && frame
            .root_outcomes()
            .iter()
            .any(|outcome| outcome.key() == &root && outcome.status() == UiRootStatus::Published)
}

fn symbol(local: &str) -> Option<UiLocalKey> {
    UiLocalKey::runtime(DOMAIN, local).ok()
}

fn matches_symbol(key: &UiKey, symbol: &UiLocalKey) -> bool {
    key.local_key() == Some(symbol)
}

fn hud_controls(frame: &UiFrame) -> Option<&str> {
    let key = symbol("controls")?;
    frame
        .semantics()
        .iter()
        .find(|node| matches_symbol(node.key(), &key))
        .map(|node| node.name())
}

fn hit(frame: &UiFrame, target: &str, fraction: f32) -> Option<Vec2> {
    let symbol = symbol(target)?;
    let hit = frame
        .hit_regions()
        .iter()
        .find(|hit| matches_symbol(hit.key(), &symbol) && hit.enabled())?;
    let rect = hit.rect();
    let point = UiPoint::new(
        rect.origin().x() + rect.size().width() * fraction,
        rect.origin().y() + rect.size().height() * 0.5,
    );
    if frame.hit_test(point)?.key() != hit.key() {
        return None;
    }
    platform_point(frame, point)
}

fn platform_point(frame: &UiFrame, point: UiPoint) -> Option<Vec2> {
    let transform = frame.environment().content_transform();
    let physical = transform.authored_to_physical(point)?;
    Some(Vec2::new(physical.x(), physical.y()) / transform.platform_scale_factor())
}

fn menu_entity(world: &mut World, target: &str) -> Option<Entity> {
    world
        .query::<(Entity, &UiRuntimeKey)>()
        .iter(world)
        .find_map(|(entity, key)| {
            (key.domain() == DOMAIN && key.local() == target).then_some(entity)
        })
}

fn callsign_value(world: &mut World) -> Option<String> {
    Some(
        world
            .query::<&UiTextInput>()
            .single(world)
            .ok()?
            .value
            .clone(),
    )
}

fn text_layout<'a>(frame: &'a UiFrame, target: &str) -> Option<&'a nara::ui::text::TextLayout> {
    let symbol = symbol(target)?;
    frame.paint().iter().find_map(|primitive| {
        let UiPaintPrimitive::Text {
            key: Some(key),
            layout,
            ..
        } = primitive
        else {
            return None;
        };
        matches_symbol(key, &symbol).then_some(layout.as_ref())
    })
}

fn has_callsign_glyphs(world: &World, frame: &UiFrame, target: &str, bytes: usize) -> bool {
    let Some(fonts) = ui_font_faces(world).and_then(|fonts| fonts.get(1..)) else {
        return false;
    };
    text_layout(frame, target).is_some_and(|layout| {
        layout
            .lines()
            .last()
            .is_some_and(|line| line.text_range().end == bytes)
            && layout.glyphs().iter().any(|glyph| {
                glyph.key().glyph_id() != 0
                    && fonts.iter().any(|font| glyph.key().face_id() == font.id())
            })
    })
}

fn scroll_offset(world: &mut World) -> f32 {
    menu_entity(world, "settings-scroll")
        .and_then(|entity| world.get::<UiScrollView>(entity))
        .map_or(0.0, |scroll| scroll.offset.y)
}

fn scroll(world: &mut World, frame: &UiFrame, lines: f32) {
    let Some(symbol) = symbol("settings-scroll") else {
        return;
    };
    let viewport = frame
        .layouts()
        .iter()
        .find(|fact| fact.key().is_some_and(|key| matches_symbol(key, &symbol)))
        .and_then(|fact| Some(fact.scroll()?.viewport()));
    if let Some(viewport) = viewport
        && let Some(center) = platform_point(
            frame,
            UiPoint::new(
                viewport.origin().x() + viewport.size().width() * 0.4,
                viewport.origin().y() + viewport.size().height() * 0.5,
            ),
        )
    {
        send(
            world,
            InputEdgeKind::Wheel {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(0.0, lines),
                unit: MouseWheelUnit::Lines,
                phase: TouchPhase::Moved,
                position: Some(center),
            },
        );
    }
}

fn press(world: &mut World, frame: &UiFrame, target: &str, fraction: f32) -> bool {
    let Some(point) = hit(frame, target, fraction) else {
        return false;
    };
    click(world, point);
    true
}

fn send(world: &mut World, kind: InputEdgeKind) {
    world.resource_mut::<ProbeInput>().0.push(kind);
}

fn click(world: &mut World, point: Vec2) {
    for phase in [Pressed, Released] {
        send(
            world,
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button: MouseButton::Left,
                phase,
                position: Some(point),
            },
        );
    }
}

fn key(world: &mut World, key: KeyCode) {
    for phase in [Pressed, Released] {
        send(world, InputEdgeKind::Key { key, phase });
    }
}

fn select_text(world: &mut World) {
    send(
        world,
        InputEdgeKind::Key {
            key: KeyCode::ControlLeft,
            phase: Pressed,
        },
    );
    key(world, KeyCode::KeyA);
    send(
        world,
        InputEdgeKind::Key {
            key: KeyCode::ControlLeft,
            phase: Released,
        },
    );
}

fn pad(world: &mut World, button: GamepadButton) {
    for phase in [Pressed, Released] {
        send(
            world,
            InputEdgeKind::Gamepad {
                gamepad: GAMEPAD,
                kind: GamepadInputKind::Button { button, phase },
            },
        );
    }
}

fn stick(world: &mut World, value: f32) {
    send(
        world,
        InputEdgeKind::Gamepad {
            gamepad: GAMEPAD,
            kind: GamepadInputKind::Axis {
                axis: GamepadAxis::LeftStickX,
                value: nara::input::AxisValue::new(value).expect("probe axis is normalized"),
            },
        },
    );
}

fn preedit(world: &mut World, text: &str) {
    send(
        world,
        InputEdgeKind::Ime(ImeEventKind::Preedit {
            text: text.to_owned(),
            cursor: Some((text.len(), text.len())),
        }),
    );
}

fn set_time_scale(world: &mut World, scale: f32) -> Result<(), String> {
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(scale)
        .map_err(|error| error.to_string())
}

fn require(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}
