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
        GamepadButton, GamepadInputKind, GamepadRumble, ImeEventKind, InputEdge, InputEdgeKind,
        InputFrame, InputPointerId, InputSeatId, InputSet, InputWindowEvent, InputWindowId,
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
    rumble: MessageCursor<GamepadRumble>,
    sound_played: bool,
    gamepad_rumbled: bool,
    baseline_caret_width: f32,
    outside_click_passed: bool,
    steady_frames: u8,
}

pub(super) fn install(app: &mut App) -> ExampleResult<Receiver<Result<(), String>>> {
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
            rumble: MessageCursor::default(),
            sound_played: false,
            gamepad_rumbled: false,
            baseline_caret_width: 0.0,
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
                    && cue.cue.cue.0.as_str() == CUE
                    && cue.audio_started
                    && cue.cue.source_kind == ChangeSource::Gamepad
            });
        self.gamepad_rumbled |= self
            .rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .any(|rumble| {
                matches!(rumble, GamepadRumble::Pulse { gamepad: Some(GAMEPAD), weak, duration, .. }
                if *weak == 0.25 && *duration == Duration::from_millis(60))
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
                if world.resource::<Menu>().pulses != 1
                    || !self.sound_played
                    || !self.gamepad_rumbled
                {
                    return Err("South must trigger one menu action with an audio cue and a targeted haptic pulse".into());
                }
                let position = callsign_center(world)?;
                self.click(position);
                Step::Focus
            }
            Step::Focus => {
                self.baseline_caret_width = candidate_width(ime)?;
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
                if candidate_width(ime)? <= self.baseline_caret_width
                    || !world.resource::<Menu>().callsign.is_empty()
                {
                    return Err("CJK preedit must widen the native candidate rect before publishing a commit".into());
                }
                self.pending
                    .push(InputEdgeKind::Ime(ImeEventKind::Commit(CALLSIGN.into())));
                Step::Commit
            }
            Step::Commit => {
                if world.resource::<Menu>().callsign != CALLSIGN {
                    return Err("the CJK commit did not reach the bound menu resource".into());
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

fn callsign_center(world: &World) -> Result<Vec2, String> {
    let id = world.resource::<MenuDocument>().0;
    let ui = world.non_send::<Ui>();
    let document = ui.document(id).ok_or("missing menu document")?;
    let tree = document.tree();
    let [card] = tree.children(document.root()) else {
        return Err("missing menu card".into());
    };
    let rect = tree
        .children(*card)
        .iter()
        .find(|&&node| tree.key(node) == Some("callsign"))
        .and_then(|&node| tree.visual_bounds(node))
        .ok_or("the presented menu has no callsign bounds")?;
    Ok(Vec2::new(
        rect.x + rect.width * 0.5,
        rect.y + rect.height * 0.5,
    ))
}

fn candidate_width(ime: WindowImeState) -> Result<f32, String> {
    ime.candidate_rect
        .filter(|rect| {
            ime.enabled
                && rect.position.into_iter().all(f32::is_finite)
                && rect.size[0].is_finite()
                && rect.size[0] >= 0.0
                && rect.size[1].is_finite()
                && rect.size[1] > 0.0
        })
        .map(|rect| rect.size[0])
        .ok_or_else(|| format!("expected a finite presented IME candidate area, got {ime:?}"))
}
