use std::{
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use nara::{
    app::FrameExecutionStart,
    ecs::{
        With,
        bevy_ecs::message::{MessageCursor, MessageWriter, Messages},
        schedule::IntoScheduleConfigs,
    },
    input::{
        ButtonTransitionPhase::{self, Pressed, Released},
        GamepadButton, GamepadInputKind, GamepadRumble, HapticCapability, HapticsMixer,
        ImeEventKind, InputEdge, InputEdgeKind, InputFrame, InputPointerId, InputSeatId, InputSet,
        InputWindowEvent, InputWindowId,
    },
    prelude::*,
    render_wgpu::desktop::DesktopPresentation,
    ui::{Ui, UiCueEvent, UiInputSeat, core::ChangeSource},
    window::{CursorIcon, PrimaryWindow, WindowCursorHint, WindowImeState},
};

use super::{CUE, ExampleResult, Menu, MenuDocument};

#[cfg(feature = "debug-hud")]
use nara::{render_wgpu::RenderDiagnostics, ui::SCREEN_UI_PASS};

const SEAT: InputSeatId = InputSeatId::new(91);
const GAMEPAD: u64 = 91;
const POINTER: InputPointerId = InputPointerId::PRIMARY;
const CALLSIGN: &str = "航路";

#[derive(Debug, Clone, Copy)]
enum Step {
    Open,
    Pulse,
    Focus,
    Preedit,
    Commit,
    SelectQuest,
    Navigate,
    Steady,
    #[cfg(feature = "debug-hud")]
    DebugOpen,
    #[cfg(feature = "debug-hud")]
    DebugClosed,
}

#[derive(Resource)]
struct Verification {
    done: Sender<Result<(), String>>,
    deadline: Instant,
    step: Step,
    window: Option<InputWindowId>,
    last_present: u64,
    input_frame: u64,
    pending: Vec<InputEdgeKind>,
    cues: MessageCursor<UiCueEvent>,
    sound_played: bool,
    gamepad_rumbled: bool,
    baseline_right: f32,
    outside_click_passed: bool,
    steady_frames: u8,
}

pub(super) fn install(app: &mut App) -> ExampleResult<Receiver<Result<(), String>>> {
    // The synthetic pad has no OS backend to register its haptic route.
    app.world_mut()?
        .resource_mut::<HapticsMixer>()
        .route_device(GAMEPAD, 1, SEAT, HapticCapability::Available);
    let (done, completion) = mpsc::channel();
    app.insert_resource(UiInputSeat(SEAT))?
        .insert_resource(Verification {
            done,
            deadline: Instant::now() + Duration::from_secs(20),
            step: Step::Open,
            window: None,
            last_present: 0,
            input_frame: 0,
            pending: Vec::new(),
            cues: MessageCursor::default(),
            sound_played: false,
            gamepad_rumbled: false,
            baseline_right: 0.0,
            outside_click_passed: false,
            steady_frames: 0,
        })?
        .add_systems(First, inject.before(InputSet::ProjectInput))?
        .add_systems(Last, observe)?;
    Ok(completion)
}

fn inject(
    mut probe: ResMut<Verification>,
    execution: Res<FrameExecutionStart>,
    mut edges: MessageWriter<InputEdge>,
) {
    let Some(window) = probe.window.filter(|_| !probe.pending.is_empty()) else {
        return;
    };
    // The verification seat has no native window events of its own.
    let focus = InputEdgeKind::Window(InputWindowEvent::Focused(true));
    edges.write(InputEdge::new(window, SEAT, focus));
    edges.write_batch(
        probe
            .pending
            .drain(..)
            .map(|kind| InputEdge::new(window, SEAT, kind)),
    );
    probe.input_frame = execution.frame();
}

fn observe(world: &mut World) {
    world.resource_scope(|world, mut probe: nara::ecs::Mut<Verification>| {
        let result = probe.advance(world);
        match result {
            Ok(false) => {}
            Ok(true) => {
                let _ = probe.done.send(Ok(()));
                world.resource_mut::<AppExitRequests>().request_success();
            }
            Err(error) => {
                let _ = probe.done.send(Err(error));
                world.resource_mut::<AppExitRequests>().request_exit();
            }
        }
    });
}

impl Verification {
    fn advance(&mut self, world: &mut World) -> Result<bool, String> {
        let id = world.resource::<MenuDocument>().0;
        self.sound_played |= self
            .cues
            .read(world.resource::<Messages<UiCueEvent>>())
            .any(|cue| {
                cue.ui == id
                    && cue.cue.cue().0.as_str() == CUE
                    && cue.audio_started
                    && cue.cue.source_kind() == ChangeSource::Gamepad
            });
        // FrameCleanup flushes requests to the backend after Last.
        self.gamepad_rumbled |=
            world
                .resource::<HapticsMixer>()
                .submissions()
                .iter()
                .any(|rumble| {
                    matches!(rumble,
                        GamepadRumble::Pulse { gamepad: Some(GAMEPAD), weak, duration, .. }
                        if *weak == 0.25 && *duration == Duration::from_millis(60)
                    )
                });
        let input = world.resource::<InputFrame>();
        self.outside_click_passed |= input.edges().iter().enumerate().any(|(index, edge)| {
            edge.seat == SEAT
                && !input.is_consumed(index)
                && matches!(edge.kind, InputEdgeKind::PointerButton {
                    phase: Pressed, position: Some(point), ..
                } if point == Vec2::ZERO)
        });
        let presentation = world.resource::<DesktopPresentation>();
        if Instant::now() >= self.deadline {
            return Err(format!(
                "menu verification timed out in {:?}: {:?}",
                self.step,
                presentation.last_error()
            ));
        }
        let Some(frame) = presentation.latest().filter(|frame| {
            frame.frame_index > self.last_present && frame.frame_index >= self.input_frame
        }) else {
            return Ok(false);
        };
        let Some(ui) = world
            .non_send::<Ui>()
            .presentation(id)
            .filter(|ui| ui.window == frame.window && ui.frame_index == frame.frame_index)
        else {
            return Ok(false);
        };
        self.last_present = frame.frame_index;
        self.window = Some(InputWindowId::new(frame.window.get()));
        if frame.world_instances != 0 || ui.work.draw_calls == 0 {
            return Err("expected Fret drawing in a window with no world camera".into());
        }

        let (ime, hint) = world
            .query_filtered::<(&WindowImeState, &WindowCursorHint), With<PrimaryWindow>>()
            .single(world)
            .map(|(ime, hint)| (*ime, *hint))
            .map_err(|error| error.to_string())?;
        self.step = match self.step {
            Step::Open => {
                self.pending.push(InputEdgeKind::Gamepad {
                    gamepad: GAMEPAD,
                    kind: GamepadInputKind::Connected,
                });
                self.pending.extend(button_pair(|phase| InputEdgeKind::Key {
                    key: KeyCode::Tab,
                    phase,
                }));
                self.pending
                    .extend(button_pair(|phase| InputEdgeKind::Gamepad {
                        gamepad: GAMEPAD,
                        kind: GamepadInputKind::Button {
                            button: GamepadButton::South,
                            phase,
                        },
                    }));
                Step::Pulse
            }
            Step::Pulse => {
                if world.resource::<Menu>().pulses != 1 || !self.sound_played {
                    return Err("South must trigger one pulse with an audio cue".into());
                }
                let position = field_center(world, "callsign")?;
                self.click(position);
                Step::Focus
            }
            Step::Focus => {
                if !self.gamepad_rumbled {
                    return Err("missing targeted light haptic pulse".into());
                }
                self.baseline_right = candidate_right(ime)?;
                if hint != WindowCursorHint::Override(CursorIcon::Text) {
                    return Err(format!(
                        "expected a text cursor over the callsign, got {hint:?}"
                    ));
                }
                let text = "中继";
                self.pending.push(InputEdgeKind::Ime(ImeEventKind::Preedit {
                    text: text.into(),
                    cursor: Some((text.len(), text.len())),
                }));
                Step::Preedit
            }
            Step::Preedit => {
                let doc = world.non_send::<Ui>().document(id).ok_or("missing UI")?;
                let tree = doc.tree();
                let marked = tree
                    .find_by_key(doc.root(), "callsign")
                    .and_then(|n| tree.marked_range_utf16(n));
                if marked != Some(nara::ui::core::Utf16Range::new(0, 2))
                    || candidate_right(ime)? <= self.baseline_right
                    || !world.resource::<Menu>().callsign.is_empty()
                {
                    return Err(format!(
                        "Expected marked CJK preedit and caret motion before commit: {marked:?}, {ime:?}, old right={}",
                        self.baseline_right
                    ));
                }
                self.pending
                    .push(InputEdgeKind::Ime(ImeEventKind::Commit(CALLSIGN.into())));
                Step::Commit
            }
            Step::Commit => {
                if world.resource::<Menu>().callsign != CALLSIGN {
                    return Err("the CJK commit did not reach the bound menu resource".into());
                }
                let mut point = field_center(world, "quests")?;
                point.y += 32.;
                self.click(point);
                Step::SelectQuest
            }
            Step::SelectQuest => {
                if world.resource::<super::panel::Panel>().selected != 3 {
                    return Err("click did not activate the fourth visible quest".into());
                }
                self.pending.extend(button_pair(|phase| InputEdgeKind::Key {
                    key: KeyCode::ArrowDown,
                    phase,
                }));
                Step::Navigate
            }
            Step::Navigate => {
                if world.resource::<super::panel::Panel>().selected != 4 {
                    return Err("ArrowDown did not select the next quest".into());
                }
                self.click(Vec2::ZERO);
                Step::Steady
            }
            Step::Steady => {
                if ime != WindowImeState::default() || !self.outside_click_passed {
                    return Err("a click outside the menu must clear IME and reach gameplay".into());
                }
                if frame.work.created_buffer_calls == 0
                    && frame.work.created_texture_calls == 0
                    && ui.work.new_buffers == 0
                    && ui.work.new_textures == 0
                    && ui.work.instance_upload_bytes == 0
                    && ui.work.atlas_upload_bytes == 0
                {
                    self.steady_frames += 1;
                } else {
                    self.steady_frames = 0;
                }
                if self.steady_frames < 8 {
                    return Ok(false);
                }
                #[cfg(not(feature = "debug-hud"))]
                return Ok(true);
                #[cfg(feature = "debug-hud")]
                {
                    self.toggle_debug_overlays();
                    Step::DebugOpen
                }
            }
            #[cfg(feature = "debug-hud")]
            Step::DebugOpen => {
                let diagnostics = world.resource::<RenderDiagnostics>();
                if !diagnostics.latest_frame().is_some_and(|metrics| {
                    metrics.frame_index == frame.frame_index
                        && metrics.draw_calls > ui.work.draw_calls as usize
                        && metrics.world_instances == 0
                        && metrics.passes.contains(&SCREEN_UI_PASS)
                }) {
                    return Err("F3 did not publish metrics for the presented render graph".into());
                }
                self.toggle_debug_overlays();
                Step::DebugClosed
            }
            #[cfg(feature = "debug-hud")]
            Step::DebugClosed => {
                if world.resource::<RenderDiagnostics>().is_enabled() {
                    return Err("F3 did not close the metrics HUD".into());
                }
                return Ok(true);
            }
        };
        Ok(false)
    }

    fn click(&mut self, point: Vec2) {
        self.pending.push(InputEdgeKind::PointerMoved {
            pointer: POINTER,
            position: point,
        });
        self.pending
            .extend(button_pair(|phase| InputEdgeKind::PointerButton {
                pointer: POINTER,
                button: MouseButton::Left,
                phase,
                position: Some(point),
            }));
    }

    #[cfg(feature = "debug-hud")]
    fn toggle_debug_overlays(&mut self) {
        for key in [KeyCode::F3, KeyCode::F12] {
            self.pending
                .extend(button_pair(|phase| InputEdgeKind::Key { key, phase }));
        }
    }
}

fn button_pair(edge: impl FnMut(ButtonTransitionPhase) -> InputEdgeKind) -> [InputEdgeKind; 2] {
    [Pressed, Released].map(edge)
}

fn field_center(world: &World, key: &str) -> Result<Vec2, String> {
    let id = world.resource::<MenuDocument>().0;
    let ui = world.non_send::<Ui>();
    let document = ui.document(id).ok_or("missing menu document")?;
    let tree = document.tree();
    let rect = tree
        .find_by_key(document.root(), key)
        .and_then(|node| tree.visual_bounds(node))
        .ok_or_else(|| format!("missing bounds for {key}"))?;
    Ok(Vec2::new(
        rect.x + rect.width * 0.5,
        rect.y + rect.height * 0.5,
    ))
}

fn candidate_right(ime: WindowImeState) -> Result<f32, String> {
    ime.candidate_rect
        .filter(|rect| {
            ime.enabled
                && rect.position.into_iter().all(f32::is_finite)
                && rect.size[0].is_finite()
                && rect.size[0] >= 0.0
                && rect.size[1].is_finite()
                && rect.size[1] > 0.0
        })
        .map(|rect| rect.position[0] + rect.size[0])
        .ok_or_else(|| format!("expected a finite presented IME candidate area, got {ime:?}"))
}

pub(super) fn capture(dir: &std::path::Path) -> ExampleResult<()> {
    use super::{configure, panel::Panel, showcase_verify};
    use nara::{render_core::RenderFrameTarget, render_wgpu::OffscreenRunner};

    std::fs::create_dir_all(dir)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let (gpu, config) = showcase_verify::request_offscreen()?;
    let extent = Extent2d::new(640, 400).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let primary = builder.primary_image();
    let target = RenderTarget::Image(primary.image());
    configure(builder.app_mut(), target)?;
    builder.app_mut().insert_resource(Menu {
        pulses: 3,
        ..Default::default()
    })?;
    builder
        .app_mut()
        .add_systems(First, capture_input.before(InputSet::ProjectInput))?;
    builder
        .app_mut()
        .add_systems(Update, capture_callsign.before(super::apply_actions))?;
    let mut runner = builder.start()?;
    let step = FixedTime::DEFAULT_TIMESTEP;
    for i in 1..=24 {
        runner.runtime_mut().drive(step)?;
        let panel = runner.runtime().world().resource::<Panel>();
        if i == 8 {
            check_prompts(runner.runtime().world(), ["A", "LB/RB", "X"])?;
        }
        if i == 9 && panel.progress().0 != panel.progress().1 {
            return Err("skip did not complete the line immediately".into());
        }
        if i == 8
            && (panel.family != Some(PromptFamily::Xbox)
                || panel.selected != 124
                || panel.progress().0 == 0
                || panel.progress().0 >= panel.progress().1)
        {
            return Err(format!(
                "expected gamepad, quest 125 and partial reveal, got {:?}, {}, {}",
                panel.family,
                panel.selected,
                panel.progress().0
            )
            .into());
        }
    }
    let frame = runner.step(step)?;
    let world = runner.runtime().world();
    let panel = world.resource::<Panel>();
    check_prompts(world, ["Space", "Tab", "F"])?;
    let stats = panel.frame;
    if frame.report.draw_calls(RenderFrameTarget::Image(primary)) == 0
        || world.resource::<Menu>().callsign != CALLSIGN
        || panel.family != Some(PromptFamily::KeyboardMouse)
        || stats.first_visible != Some(122)
        || stats.visible != 5
        || stats.mounted > 7
        || stats.projected != 0
        || panel.progress().0 != panel.progress().1
    {
        return Err(format!(
            "unexpected capture: {stats:?}, mode={:?}, reveal={}/{}",
            panel.family,
            panel.progress().0,
            panel.progress().1
        )
        .into());
    }
    runner.write_primary_png(&frame, dir.join("game_ui.png"))?;
    runner.finish()?;
    println!(
        "NARA_GAME_UI quests={} visible={} mounted={} first=122 prompts=gamepad,keyboard reveal=complete callsign={CALLSIGN} capture=640x400",
        stats.total, stats.visible, stats.mounted
    );
    Ok(())
}

fn capture_input(mut tick: Local<u8>, mut edges: MessageWriter<InputEdge>) {
    *tick += 1;
    let mut send = |kind| {
        edges.write(InputEdge::primary(kind));
    };
    match *tick {
        2 => send(InputEdgeKind::Wheel {
            pointer: POINTER,
            delta: Vec2::new(0., -123.),
            unit: MouseWheelUnit::Lines,
            phase: TouchPhase::Moved,
            position: Some(Vec2::new(452., 180.)),
        }),
        3 => {
            send(InputEdgeKind::Gamepad {
                gamepad: GAMEPAD,
                kind: GamepadInputKind::Connected,
            });
            for phase in [Pressed, Released] {
                send(InputEdgeKind::Gamepad {
                    gamepad: GAMEPAD,
                    kind: GamepadInputKind::Button {
                        button: GamepadButton::DPadDown,
                        phase,
                    },
                });
            }
        }
        9 => {
            for phase in [Pressed, Released] {
                send(InputEdgeKind::Key {
                    key: KeyCode::KeyF,
                    phase,
                });
            }
        }
        _ => {}
    }
}

// Image targets have no OS IME. Deliver one composition while the field owns focus.
fn capture_callsign(
    id: Res<MenuDocument>,
    mut ui: NonSendMut<Ui>,
    mut actions: MessageWriter<UiActionEvent>,
    mut done: Local<bool>,
) -> SystemResult {
    use nara::ui::core::InputEvent;
    let Some(mut doc) = ui.document_mut(id.0) else {
        return Ok(());
    };
    if *done {
        return Ok(());
    }
    let field = doc
        .tree()
        .find_by_key(doc.root(), "callsign")
        .ok_or("missing callsign")?;
    doc.set_focus(Some(field));
    let preedit = InputEvent::ImePreedit {
        text: "中继".into(),
        selection_utf16: None,
    };
    if !doc.dispatch(preedit).consumed
        || !doc
            .dispatch(InputEvent::TextCommit(CALLSIGN.into()))
            .consumed
    {
        return Err("callsign input was rejected".into());
    }
    for action in doc.publish_actions()?.into_actions() {
        if let FretAction::SetPath { path, .. } = action {
            let name = doc.data().resolve_path(path).map(str::to_owned);
            actions.write(UiActionEvent {
                ui: id.0,
                action,
                name,
            });
        }
    }
    doc.set_focus(None);
    *done = true;
    Ok(())
}

fn check_prompts(world: &World, expected: [&str; 3]) -> ExampleResult<()> {
    let id = world.resource::<MenuDocument>().0;
    let doc = world.non_send::<Ui>().document(id).ok_or("missing UI")?;
    for (key, caption) in ["confirm", "navigate", "advance"].into_iter().zip(expected) {
        let label = doc
            .tree()
            .find_by_key(doc.root(), key)
            .and_then(|n| doc.tree().authored_semantics(n))
            .and_then(|s| s.label.as_deref());
        if !label.is_some_and(|v| v.starts_with(caption)) {
            return Err(format!("expected {caption} for {key}, got {label:?}").into());
        }
    }
    Ok(())
}
