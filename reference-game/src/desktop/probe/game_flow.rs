use std::{
    error::Error,
    iter::successors,
    ops::Deref,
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
    render_data::{GlyphRasterLane, GlyphResidencyCache, RenderQualityTier},
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentedFrame},
    save::{SaveSlotKey, SaveStore},
    ui::{
        FretAction, Ui, UiActionEvent, UiDocument, UiId, UiValue,
        core::{EditMode, EditPhase, NodeId, UiTree, semantics::SemanticsFlags, text::TextContent},
    },
    window::{Window, WindowId, WindowImeRect, WindowImeState, WindowMode},
};

use crate::{
    Failure, Round, RoundStatus,
    audio::{ARRIVAL_BUS, MENU_BUS},
    campaign::{Campaign, PROGRESS_SLOT, SaveSnapshot, Sector},
    simulation::ArenaInstance,
};

use super::super::{
    desktop_app,
    hud::HudState,
    hud_presentation,
    menu::{MenuFlow, MenuOrigin, Screen},
    presented_hud_glyphs,
    settings::{BindDevice, BindingSlot, ControlAction, Settings},
    world::ArenaEffects,
};
use super::{CampaignRun, install_route, presented_game};

const GAMEPAD: u64 = 43;
const CALLSIGN: &str = "Relay-夜航";
const CANCELLED_PREEDIT: &str = "かな";
const CALLSIGN_FIELD: &str = "callsign";
const CALLSIGN_PATH: &str = "settings.callsign";
const HUD_CALLSIGN: &str = "pilot-callsign";
const CALLSIGN_SC_FONT: &[u8] = include_bytes!("../../../assets/fonts/NotoSansSC-Callsign.otf");
const CALLSIGN_JP_FONT: &[u8] = include_bytes!("../../../assets/fonts/NotoSansJP-Callsign.otf");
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
    Quality,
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
    ui_actions: MessageCursor<UiActionEvent>,
    callsign_commits: usize,
    caret_x: f32,

    rumble_pulses: u32,
    flight_origin: Vec2,
    paused: Option<(SceneInstanceId, Round)>,
    progress: Option<SaveSnapshot>,
    quiet_frames: u32,
    buffer_uploads: u64,
    title_world_instances: usize,
    playing_world_instances: usize,
    steady_frame: Option<(u64, u64)>,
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
        ui_actions: MessageCursor::default(),
        callsign_commits: 0,
        caret_x: 0.0,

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
    // Give the mixer a routed virtual motor even on a machine without a physical pad.
    app.world_mut()?
        .resource_mut::<nara::input::HapticsMixer>()
        .route_device(
            GAMEPAD,
            1,
            InputSeatId::PRIMARY,
            nara::input::HapticCapability::Available,
        );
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
    let key = SaveSlotKey::new(PROGRESS_SLOT)?;
    let saved = nara::tasks::block_on(store.load_async::<SaveSnapshot>(&key))?;
    if saved.value != Some(receipt.progress) {
        return Err("the progress slot did not preserve the verified sector scores".into());
    }
    let mut reopened = desktop_app(false, Some(store))?;
    verify_reopened(reopened.world_mut()?, &receipt.settings)?;
    reopened.finish()?;
    println!(
        "NIGHT_RELAY_R3 title=true settings=true bloom_disabled=true callsign={} ime_commit=true ime_cancel=true scroll=true rebind=true pause_resume=true retry=true sector_select=true automatic_advance=true settings_round_trip=true progress_round_trip=true rumble_pulses={} steady_zero_frames={} steady_buffer_writes={} title_world_instances={} playing_world_instances={} presented={}x{} quality=medium bitmap_font=true exit_sectors=2 exit_pages=2 exit_glyphs=4 steady_bitmap_upload_delta=0",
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
            let flow = world.resource::<MenuFlow>();
            let presentation = world.resource::<DesktopPresentation>();
            let menu_ui = flow
                .ui_id()
                .and_then(|id| world.non_send::<Ui>().presentation(id));
            return Err(format!(
                "game flow timed out in {:?}, screen {:?}, capture {:?}, last accepted frame {}, last present {:?}, render error {:?}, {} rumble pulses, {} steady frames, menu {:?}, HUD {:?}",
                self.step,
                flow.screen,
                flow.capture,
                self.epoch,
                presentation.latest().map(|frame| frame.frame_index),
                presentation.last_error(),
                self.rumble_pulses,
                self.quiet_frames,
                menu_ui,
                hud_presentation(world),
            ));
        }
        self.callsign_commits += self
            .ui_actions
            .read(world.resource::<Messages<UiActionEvent>>())
            .filter(|event| {
                event.name.as_deref() == Some(CALLSIGN_PATH)
                    && matches!(&event.action, FretAction::SetPath {
                        phase: EditPhase::Commit, mode: EditMode::Absolute(UiValue::Str(value)), ..
                    } if value.as_ref() == CALLSIGN)
            })
            .count();
        self.rumble_pulses += world
            .resource::<nara::input::HapticsMixer>()
            .submissions()
            .iter()
            .filter(|request| matches!(request, GamepadRumble::Pulse { .. }))
            .count() as u32;
        let Some((presented, ui, screen)) = accepted(world, self.epoch.max(self.input_after))
        else {
            return Ok(None);
        };
        self.epoch = presented.frame_index;

        match self.step {
            Step::Title if screen == Screen::Title => {
                verify_arrival_bus(world, world.resource::<Settings>())?;
                self.title_world_instances = presented.world_instances;
                if focus_menu_control(world, ui, "settings") {
                    pad(world, GamepadButton::South);
                    self.step = Step::AdjustSettings;
                }
            }
            Step::AdjustSettings if screen == Screen::Settings(MenuOrigin::Title) => {
                let master = hit(world, ui, "master", 0.36);
                let sfx = hit(world, ui, "sfx", 0.58);
                let muted = hit(world, ui, "muted", 0.5);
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
                if press(world, ui, "picker-next", 0.5) {
                    self.step = Step::Quality;
                }
            }
            Step::Quality => {
                if press(world, ui, "quality-1", 0.5) {
                    self.step = Step::DisableBloom;
                } else {
                    scroll(world, ui, -3.0);
                }
            }
            Step::DisableBloom => {
                require(
                    *world.resource::<RenderQualityTier>() == RenderQualityTier::Medium,
                    "quality picker did not update the live render tier",
                )?;
                require(
                    world.resource::<Settings>().borderless,
                    "window mode picker did not select borderless",
                )?;
                require(
                    world.resource::<Settings>().bloom
                        && camera_effect::<BloomSettings>(world).is_some(),
                    "Bloom was inactive before toggling the setting",
                )?;
                if press(world, ui, "bloom", 0.5) {
                    self.step = Step::Rebind;
                } else {
                    scroll(world, ui, -3.0);
                }
            }
            Step::Rebind => {
                require(
                    !world.resource::<Settings>().bloom
                        && camera_effect::<BloomSettings>(world).is_none(),
                    "the Bloom toggle did not disable the live effect",
                )?;
                if press(world, ui, "rebind-pause-keyboard", 0.5) {
                    require(
                        scroll_offset(world, ui) > 0.0,
                        "pause rebinding did not require scrolling",
                    )?;
                    self.step = Step::Capture;
                } else {
                    scroll(world, ui, -3.0);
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
                if press(world, ui, CALLSIGN_FIELD, 0.5) {
                    self.step = Step::Preedit;
                } else {
                    scroll(world, ui, -3.0);
                }
            }
            Step::Preedit => {
                let Some(caret) = ime_candidate(world, ui, presented.window) else {
                    return Ok(None);
                };
                self.caret_x = caret.position[0];
                select_text(world);
                send(world, InputEdgeKind::Ime(ImeEventKind::Enabled));
                preedit(world, CALLSIGN);
                self.step = Step::Commit;
            }
            Step::Commit => {
                let saved = &world.resource::<Settings>().callsign;
                require(
                    saved != CALLSIGN
                        && stored_callsign_is(world, ui, saved)
                        && self.callsign_commits == 0,
                    "IME preedit changed the saved callsign",
                )?;
                if has_callsign_glyphs(
                    world,
                    ui,
                    CALLSIGN_FIELD,
                    CALLSIGN,
                    Some(CALLSIGN),
                    CALLSIGN_SC_FONT,
                ) && ime_candidate(world, ui, presented.window)
                    .is_some_and(|candidate| candidate.position[0] > self.caret_x)
                {
                    send(
                        world,
                        InputEdgeKind::Ime(ImeEventKind::Commit(CALLSIGN.into())),
                    );
                    self.step = Step::CancelPreedit;
                }
            }
            Step::CancelPreedit => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN
                        && stored_callsign_is(world, ui, CALLSIGN)
                        && self.callsign_commits == 1,
                    "IME commit did not publish the callsign exactly once",
                )?;
                preedit(world, CANCELLED_PREEDIT);
                self.step = Step::CheckCancelled;
            }
            Step::CheckCancelled => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "the independent preedit modified committed text",
                )?;
                let draft = format!("{CALLSIGN}{CANCELLED_PREEDIT}");
                if has_callsign_glyphs(
                    world,
                    ui,
                    CALLSIGN_FIELD,
                    &draft,
                    Some(CANCELLED_PREEDIT),
                    CALLSIGN_JP_FONT,
                ) {
                    send(world, InputEdgeKind::Ime(ImeEventKind::Disabled));
                    self.step = Step::LeaveSettings;
                }
            }
            Step::LeaveSettings => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN
                        && stored_callsign_is(world, ui, CALLSIGN)
                        && self.callsign_commits == 1,
                    "IME cancellation changed the committed callsign",
                )?;
                if !has_callsign_glyphs(world, ui, CALLSIGN_FIELD, CALLSIGN, None, CALLSIGN_SC_FONT)
                {
                    return Ok(None);
                }
                if press(world, ui, "back", 0.5) {
                    self.step = Step::Start;
                }
            }
            Step::Start if screen == Screen::Title => {
                require(
                    world.resource::<Settings>().callsign == CALLSIGN,
                    "IME cancellation did not preserve the callsign",
                )?;
                require(
                    window_ime(world, presented.window) == Some(WindowImeState::default()),
                    "IME remained enabled after leaving the callsign editor",
                )?;
                if focus_menu_control(world, ui, "new-run") {
                    key(world, KeyCode::Enter);
                    self.step = Step::BeginFlight;
                }
            }
            Step::BeginFlight if screen == Screen::Playing => {
                let controls = presented_text(world, ui, "controls");
                let callsign_painted = has_callsign_glyphs(
                    world,
                    ui,
                    HUD_CALLSIGN,
                    &format!("Callsign  {CALLSIGN}"),
                    None,
                    CALLSIGN_SC_FONT,
                );
                if !controls
                    .as_deref()
                    .is_some_and(|controls| controls.contains("P  Pause"))
                    || !callsign_painted
                {
                    let round = world.resource::<Round>();
                    if round.elapsed > Duration::from_millis(500) {
                        let callsign = presented_text(world, ui, HUD_CALLSIGN);
                        return Err(format!(
                            "the presented HUD missed controls or CJK callsign (controls {controls:?}, callsign {callsign:?}, fallback glyphs {callsign_painted})",
                        ));
                    }
                    return Ok(None);
                }
                self.record_steady(presented, verify_gate(world, Sector::One)?)?;
                if self.quiet_frames < 8 {
                    return Ok(None);
                }
                self.steady_frame = None;
                self.quiet_frames = 0;
                self.buffer_uploads = 0;
                self.playing_world_instances = presented.world_instances;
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
                    && presented_text(world, ui, "controls")
                        .is_some_and(|controls| controls.contains("Left Stick"))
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
                if press(world, ui, "settings", 0.5) {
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
                if press(world, ui, "retry", 0.5) {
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
            Step::ReturnTitle if press(world, ui, "title", 0.5) => {
                self.step = Step::ChooseSector;
            }
            Step::ChooseSector if screen == Screen::Title => {
                require(
                    hit(world, ui, "continue", 0.5).is_some(),
                    "Continue stayed locked after clearing Sector 1",
                )?;
                if press(world, ui, "picker-previous", 0.5) {
                    self.step = Step::SelectSector;
                }
            }
            Step::SelectSector if press(world, ui, "launch-sector", 0.5) => {
                self.step = Step::CheckSelected;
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
                if camera_effect::<ScreenFadeSettings>(world).is_none() {
                    let uploads = verify_gate(world, Sector::Two)?;
                    self.record_steady(presented, uploads)?;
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

    fn verify_paused(&self, world: &World) -> Result<(), String> {
        let (instance, before) = self.paused.as_ref().ok_or("pause did not retain a round")?;
        require(
            *instance == world.resource::<ArenaInstance>().0 && before == world.resource::<Round>(),
            "opening and closing settings changed the paused scene, position, shields or time",
        )?;
        verify_flight_audio_pause(world, true)
    }

    fn record_steady(&mut self, frame: DesktopPresentedFrame, uploads: u64) -> Result<(), String> {
        let previous = self.steady_frame.replace((frame.frame_index, uploads));
        let adjacent = previous.is_some_and(|(index, _)| index + 1 == frame.frame_index);
        if !adjacent {
            self.quiet_frames = 0;
            self.buffer_uploads = 0;
        }
        let work = frame.work;
        if work.created_texture_calls == 0 && work.created_buffer_calls == 0 {
            if self.quiet_frames > 0 {
                require(
                    previous.is_some_and(|(_, bytes)| uploads == bytes),
                    "BitmapFont upload_bytes changed between steady frames",
                )?;
            }
            self.quiet_frames += 1;
            self.buffer_uploads += work.issued_buffer_write_calls;
        } else {
            self.quiet_frames = 0;
            self.buffer_uploads = 0;
        }
        Ok(())
    }
}

fn verify_gate(world: &World, sector: Sector) -> Result<u64, String> {
    use nara::{
        render_core::image::image_resource_key,
        render_data::{FontAtlas2d, Text2d},
        render2d::{
            lighting::LightShadow2d,
            sprite_render::batching::{QueuedSpriteItems, TextureUvRect},
        },
    };
    let effects = world.resource::<ArenaEffects>();
    let casts = |entity: Option<Entity>| {
        entity
            .and_then(|e| world.get::<LightShadow2d>(e))
            .map(|s| s.casts_shadows)
    };
    require(
        world.resource::<Campaign>().sector == sector
            && casts(effects.pilot) == Some(true)
            && casts(effects.gate) == Some(false)
            && camera_effect::<BloomSettings>(world).is_none(),
        "medium shadows or disabled Bloom did not survive scene activation",
    )?;
    let owner = SceneMember(world.resource::<ArenaInstance>().0);
    let sign = world.resource::<super::super::fonts::GateSign>().label();
    let atlas = world
        .resource::<Assets<FontAtlas2d>>()
        .get(sign.font.ok_or("missing EXIT font")?)
        .ok_or("missing EXIT atlas")?;
    let mut draws = world
        .resource::<QueuedSpriteItems>()
        .as_slice()
        .iter()
        .filter(|item| {
            world.get::<SceneMember>(item.entity) == Some(&owner)
                && world
                    .get::<Text2d>(item.entity)
                    .is_some_and(|text| text.text == "EXIT" && text.font == sign.font)
        })
        .collect::<Vec<_>>();
    draws.sort_by_key(|item| item.source_order);
    require(
        draws.len() == 4 && atlas.pages.len() == 2 && atlas.pages[0] != atlas.pages[1],
        "EXIT must queue four glyphs on two distinct pages",
    )?;
    for ((item, ch), page) in draws.iter().zip("EXIT".chars()).zip([0, 0, 1, 1]) {
        let glyph = atlas.glyph(ch).ok_or("missing EXIT glyph")?;
        let image = item
            .image
            .as_ref()
            .and_then(|texture| texture.asset())
            .ok_or("missing queued EXIT image")?;
        require(
            glyph.page == page
                && image.identity().key() == image_resource_key(atlas.pages[usize::from(page)])
                && item.instance.uv == TextureUvRect::from_texture_region(glyph.region),
            "queued EXIT glyph uses the wrong page or UVs",
        )?;
    }
    let metrics = world.resource::<GlyphResidencyCache>().metrics();
    let bitmap = metrics.lane(GlyphRasterLane::BitmapFont);
    let pages = 2 * 10 * 7 * 4;
    require(
        bitmap.resident_bytes >= pages && bitmap.upload_bytes >= pages,
        "both EXIT pages must be resident",
    )?;
    Ok(bitmap.upload_bytes)
}

fn verify_reopened(world: &mut World, expected: &Settings) -> Result<(), String> {
    let saved = world.resource::<Settings>();
    require(
        saved == expected
            && saved.callsign == CALLSIGN
            && saved.quality == RenderQualityTier::Medium
            && *world.resource::<RenderQualityTier>() == saved.quality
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
    require(
        camera_effect::<BloomSettings>(world).is_none(),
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

fn camera_effect<C: Component>(world: &World) -> Option<&C> {
    world.get::<C>(world.get_resource::<ArenaEffects>()?.camera?)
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

fn accepted(world: &World, previous: u64) -> Option<(DesktopPresentedFrame, UiId, Screen)> {
    let flow = world.resource::<MenuFlow>();
    let screen = flow.screen;
    let id = match (screen, flow.ui_id()) {
        (Screen::Playing, None) => world.resource::<HudState>().id(),
        (Screen::Playing, Some(_)) | (_, None) => return None,
        (_, Some(id)) => id,
    };
    let ui = world.non_send::<Ui>();
    let (present, _) =
        presented_game(world.resource::<DesktopPresentation>(), ui.presentation(id))?;
    if present.frame_index <= previous
        || screen != Screen::Playing && presented_hud_glyphs(&present, hud_presentation(world)) > 0
    {
        return None;
    }
    let document = ui.document(id)?;
    // Input can mutate the live Fret tree before the current frame presents.
    if document.tree().has_dirty_visuals() || !frame_matches(&document, screen) {
        return None;
    }
    Some((present, id, screen))
}

fn frame_matches(document: &UiDocument, screen: Screen) -> bool {
    let name = match screen {
        Screen::Title => "menu-title",
        Screen::Playing => "hud",
        Screen::Paused => "menu-paused",
        Screen::Settings(_) => "menu-settings",
        Screen::Result { .. } => "menu-result",
    };
    let tree = document.tree();
    let Some(root) = find_node(tree, document.root(), name) else {
        return false;
    };
    if screen != Screen::Playing {
        // At the edge of a menu the backdrop still catches pointer input.
        return hit_node(document, root, [0.02, 0.02]).is_some();
    }
    let Some(bounds) = tree.visual_bounds(root) else {
        return false;
    };
    bounds.width > 0.0
        && bounds.height > 0.0
        && tree
            .hit_test(document.root(), [bounds.x + 2.0, bounds.y + 2.0])
            .is_none()
}

fn document(world: &World, id: UiId) -> Option<impl Deref<Target = UiDocument> + '_> {
    world.non_send::<Ui>().document(id)
}

fn find_node(tree: &UiTree, parent: NodeId, name: &str) -> Option<NodeId> {
    if tree.key(parent) == Some(name) {
        return Some(parent);
    }
    tree.children(parent)
        .iter()
        .find_map(|&child| find_node(tree, child, name))
}

fn hit_node(document: &UiDocument, node: NodeId, [x, y]: [f32; 2]) -> Option<Vec2> {
    let tree = document.tree();
    let bounds = tree.visual_bounds(node)?;
    if bounds.width <= 0.0
        || bounds.height <= 0.0
        || tree
            .semantic_flags(node)
            .intersects(SemanticsFlags::DISABLED | SemanticsFlags::HIDDEN)
    {
        return None;
    }
    // Screen overlays and input edges both use logical client coordinates.
    let point = Vec2::new(bounds.x + bounds.width * x, bounds.y + bounds.height * y);
    let hit = tree.hit_test(document.root(), point.to_array());
    successors(hit, |&hit| tree.parent(hit))
        .any(|hit| hit == node)
        .then_some(point)
}

fn hit(world: &World, id: UiId, target: &str, fraction: f32) -> Option<Vec2> {
    let document = document(world, id)?;
    let node = find_node(document.tree(), document.root(), target)?;
    hit_node(&document, node, [fraction, 0.5])
}

fn focus_menu_control(world: &mut World, id: UiId, target: &str) -> bool {
    let focused = document(world, id).and_then(|document| {
        let tree = document.tree();
        let node = find_node(tree, document.root(), target)?;
        Some(tree.focused() == Some(node) && hit_node(&document, node, [0.5, 0.5]).is_some())
    });
    if focused == Some(false) {
        key(world, KeyCode::Tab);
    }
    focused == Some(true)
}

fn node_text(tree: &UiTree, node: NodeId) -> Option<&str> {
    match tree.text_content(node)? {
        TextContent::Plain(text) => Some(text),
        TextContent::Rich(_) => None,
    }
}

fn presented_text(world: &World, id: UiId, target: &str) -> Option<String> {
    let document = document(world, id)?;
    let tree = document.tree();
    let node = find_node(tree, document.root(), target)?;
    node_text(tree, node).map(str::to_owned)
}

fn stored_callsign_is(world: &World, id: UiId, expected: &str) -> bool {
    document(world, id).is_some_and(|document| {
        let data = document.data();
        data.find_path(CALLSIGN_PATH)
            .and_then(|path| data.get(path))
            .and_then(UiValue::as_str)
            == Some(expected)
    })
}

fn has_callsign_glyphs(
    world: &World,
    id: UiId,
    target: &str,
    expected: &str,
    marked: Option<&str>,
    fallback: &[u8],
) -> bool {
    document(world, id).is_some_and(|document| {
        let tree = document.tree();
        let Some(node) = find_node(tree, document.root(), target) else {
            return false;
        };
        let actual_marked = tree
            .marked_range_utf16(node)
            .and_then(|range| tree.text_for_range_utf16(node, range));
        // Glyph positions and layout bounds share coordinates before scroll transforms.
        node_text(tree, node) == Some(expected)
            && actual_marked == marked
            && tree.bounds(node).is_some_and(|bounds| {
                document.draw_list().glyphs().iter().any(|glyph| {
                    glyph.key.glyph_id != 0
                        && bounds.contains(glyph.x, glyph.y)
                        && document
                            .font(glyph.key.font_id)
                            .is_some_and(|font| font.data() == fallback)
                })
            })
    })
}

fn ime_candidate(world: &mut World, id: UiId, window: WindowId) -> Option<WindowImeRect> {
    let expected = {
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(id)?;
        let query = document.ime_query()?;
        let area = query.cursor_area();
        if document.tree().key(query.node()) != Some(CALLSIGN_FIELD)
            || area.width <= 0.0
            || area.height <= 0.0
        {
            return None;
        }
        WindowImeRect::new([area.x, area.y], [area.width, area.height])
    };
    let ime = window_ime(world, window)?;
    (ime.enabled && ime.candidate_rect == Some(expected)).then_some(expected)
}

fn window_ime(world: &mut World, window: WindowId) -> Option<WindowImeState> {
    world
        .query::<(&Window, &WindowImeState)>()
        .iter(world)
        .find_map(|(candidate, ime)| (candidate.id == window).then_some(*ime))
}

fn scroll_offset(world: &World, id: UiId) -> f32 {
    let Some(document) = document(world, id) else {
        return 0.0;
    };
    let tree = document.tree();
    find_node(tree, document.root(), "settings-scroll")
        .map_or(0.0, |node| tree.scroll_offset(node)[1])
}

fn scroll(world: &mut World, id: UiId, lines: f32) {
    if let Some(center) = hit(world, id, "settings-scroll", 0.4) {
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

fn press(world: &mut World, id: UiId, target: &str, fraction: f32) -> bool {
    let Some(point) = hit(world, id, target, fraction) else {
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
