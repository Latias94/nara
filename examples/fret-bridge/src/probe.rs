//! Drive synthetic input through the desktop runner after the Fret overlay presents.

use std::time::{Duration, Instant};

use fret_core::{
    ChangeSource, EditPhase, NodeId, UiAction, UiValue,
    input::{CueTrigger, HapticKind},
};
use nara::{
    app::FrameExecutionStart,
    ecs::{
        NonSend, With,
        bevy_ecs::message::{MessageReader, MessageWriter},
        schedule::IntoScheduleConfigs,
        system::SystemParam,
    },
    input::{
        ActionPhase,
        ButtonTransitionPhase::{Pressed, Released},
        ImeEventKind, InputEdge, InputEdgeKind, InputFrame, InputPointerId, InputSeatId, InputSet,
        InputWindowEvent, InputWindowId,
    },
    prelude::*,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentedFrame},
    window::{
        CursorIcon, CursorOptions, PrimaryWindow, Window, WindowCursorHint, WindowImeRect,
        WindowImeState, WindowResolution,
    },
};

use crate::{
    BridgeResult, PresentedFrame, SharedUi,
    hud::logical_safe_area,
    input::{FretUiAction, FretUiCue, FretUiInputSeat},
};

const SEAT: InputSeatId = InputSeatId::new(91);
const GAMEPAD: u64 = 91;
const STEADY_FRAMES: u8 = 8;
const POINTER: InputPointerId = InputPointerId::PRIMARY;
const PULSE: &str = "hud.pulse";
const RESET: &str = "hud.reset";
const PULSE_POINT: Vec2 = Vec2::new(72.0, 100.0);
const SCROLL_POINT: Vec2 = Vec2::new(72.0, 160.0);
const TEXT_POINT: Vec2 = Vec2::new(72.0, 240.0);
const OUTSIDE_POINT: Vec2 = Vec2::new(400.0, 100.0);
const IME_PREEDIT: &str = "中继";
const IME_COMMIT: &str = "航路";
const GAME_CURSOR: CursorOptions = CursorOptions {
    icon: CursorIcon::ZoomIn,
    visible: true,
};
const GAME_KEY: KeyCode = KeyCode::F10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    FirstPresent,
    Key,
    Click,
    Wheel,
    Gamepad,
    TextFocus,
    PreeditStart,
    PreeditExtend,
    Commit,
    Gameplay,
    Steady,
    Finished,
}

type ExpectedEdge = (InputEdgeKind, Option<bool>);

#[derive(Resource)]
struct Probe {
    deadline: Instant,
    step: Step,
    window: InputWindowId,
    cameras: usize,
    batch: Vec<ExpectedEdge>,
    sent: bool,
    last_input_frame: u64,
    first_candidate: Option<WindowImeRect>,
    before_hud_fingerprint: u64,
    previous: Option<DesktopPresentedFrame>,
    steady_frames: u8,
}

#[derive(SystemParam)]
struct ProbeInput<'w, 's> {
    frame: Res<'w, InputFrame>,
    actions: Res<'w, ActionState>,
    fret_actions: MessageReader<'w, 's, FretUiAction>,
    fret_cues: MessageReader<'w, 's, FretUiCue>,
    rumble: MessageReader<'w, 's, GamepadRumble>,
}

pub(crate) fn window(app: &mut App) -> BridgeResult<()> {
    let map = ActionMap::from_bindings([
        ActionBinding::mouse(ActionId::new("probe.click")?, MouseButton::Left),
        ActionBinding::key(ActionId::new("probe.tab")?, KeyCode::Tab),
        ActionBinding::key(ActionId::new("probe.confirm")?, KeyCode::Enter),
        ActionBinding::gamepad_button(
            ActionId::new("probe.navigate_right")?,
            GamepadButton::DPadRight.code(),
        ),
        ActionBinding::gamepad_button(
            ActionId::new("probe.navigate_left")?,
            GamepadButton::DPadLeft.code(),
        ),
        ActionBinding::gamepad_button(
            ActionId::new("probe.gamepad_confirm")?,
            GamepadButton::South.code(),
        ),
        ActionBinding::key(ActionId::new("probe.gameplay")?, GAME_KEY),
    ])?;
    let world = app.world_mut()?;
    let mut windows = world.query_filtered::<(&Window, &mut CursorOptions), With<PrimaryWindow>>();
    let (window, mut cursor) = windows.single_mut(world)?;
    let window = InputWindowId::new(window.id.get());
    *cursor = GAME_CURSOR;
    world.resource_mut::<ActionMaps>().insert(SEAT, map)?;
    let cameras = world.query::<&Camera3d>().iter(world).count();
    app.insert_resource(FretUiInputSeat(SEAT))?
        .insert_resource(Probe {
            deadline: Instant::now() + Duration::from_secs(25),
            step: Step::FirstPresent,
            window,
            cameras,
            batch: Vec::new(),
            sent: false,
            last_input_frame: 0,
            first_candidate: None,
            before_hud_fingerprint: 0,
            previous: None,
            steady_frames: 0,
        })?
        .add_systems(First, inject.before(InputSet::ProjectInput))?
        .add_systems(Last, observe)?;
    Ok(())
}

fn inject(
    mut probe: ResMut<Probe>,
    presentation: Res<DesktopPresentation>,
    ui: NonSend<SharedUi>,
    mut ingress: MessageWriter<InputEdge>,
) {
    if probe.batch.is_empty() || probe.sent {
        return;
    }
    // Each batch sees the layout and host state published by the previous batch's present.
    if matching_present(&presentation, ui.borrow().presented, probe.window)
        .is_none_or(|(desktop, _)| desktop.frame_index < probe.last_input_frame)
    {
        return;
    }
    // Nara's physical projection tracks focus per window, including for synthetic seats.
    ingress.write(InputEdge::new(
        probe.window,
        SEAT,
        InputEdgeKind::Window(InputWindowEvent::Focused(true)),
    ));
    ingress.write_batch(
        probe
            .batch
            .iter()
            .map(|(kind, _)| InputEdge::new(probe.window, SEAT, kind.clone())),
    );
    probe.sent = true;
}

fn observe(
    mut probe: ResMut<Probe>,
    presentation: Res<DesktopPresentation>,
    execution: Res<FrameExecutionStart>,
    ui: NonSend<SharedUi>,
    windows: Query<
        (&Window, &CursorOptions, &WindowCursorHint, &WindowImeState),
        With<PrimaryWindow>,
    >,
    mut input: ProbeInput,
    mut exit: ResMut<AppExitRequests>,
) {
    if probe.step == Step::Finished {
        return;
    }
    let result = (|| {
        let ui = ui.borrow();
        if Instant::now() >= probe.deadline {
            return Err(format!(
                "timed out with {} steady frames (last native present: {:?}, last Fret work: {:?}, last render error: {:?})",
                probe.steady_frames,
                presentation.latest(),
                ui.presented.map(|frame| frame.work),
                presentation.last_error(),
            ));
        }
        let (window, cursor, hint, ime) = windows.single().map_err(|error| error.to_string())?;
        if *cursor != GAME_CURSOR {
            return Err(format!("the game cursor changed to {cursor:?}"));
        }
        let presented = matching_present(&presentation, ui.presented, probe.window);
        let fret_actions = input.fret_actions.read().collect::<Vec<_>>();
        let fret_cues = input.fret_cues.read().collect::<Vec<_>>();
        let rumble = input.rumble.read().collect::<Vec<_>>();
        match probe.step {
            Step::FirstPresent => {
                if presented.is_some() {
                    probe.queue(Step::Key, window)?;
                }
            }
            Step::Steady => {
                if let Some((desktop, fret)) = presented {
                    if desktop.frame_index > probe.last_input_frame
                        && *ime != WindowImeState::default()
                    {
                        return Err(format!(
                            "expected inactive IME after leaving the HUD, got {ime:?}"
                        ));
                    }
                    if probe.record_steady(desktop, fret) {
                        println!(
                            "M9C_FRET_NATIVE first_present=true extent={}x{} cameras={} world_instances={} \
                             click=true key=true scroll=true gamepad=true game_action=true \
                             cursor_fallback=true cursor_override=true cursor_inherit=true \
                             ime_preedit_commit=true ime_host_candidate_rect=true \
                             steady_frames={} nara_new_buffers=0 nara_new_textures=0 \
                             fret_buffer_growth=0 fret_texture_growth=0 fret_atlas_upload_bytes=0 \
                             fret_instance_upload_bytes={} fret_draw_calls={}",
                            desktop.extent.width,
                            desktop.extent.height,
                            probe.cameras,
                            desktop.world_instances,
                            probe.steady_frames,
                            fret.work.instance_upload_bytes,
                            fret.work.draw_calls,
                        );
                        probe.step = Step::Finished;
                        exit.request_success();
                    }
                } else {
                    probe.previous = None;
                    probe.steady_frames = 0;
                }
            }
            Step::Finished => {}
            step => {
                if !probe.sent {
                    return Ok(());
                }
                if presented.is_none() {
                    return Err("lost the matching native and Fret presentation".into());
                }
                probe.check_edges(&input.frame)?;
                let game = input.actions.for_seat(SEAT);
                let started = game
                    .edges()
                    .filter(|edge| edge.phase == ActionPhase::Started)
                    .map(|edge| edge.action.as_str())
                    .collect::<Vec<_>>();
                let expected: &[&str] = match step {
                    Step::Key => &["probe.gameplay"],
                    Step::Gameplay => &["probe.click"],
                    _ => &[],
                };
                if started.as_slice() != expected {
                    return Err(format!(
                        "expected game actions {expected:?}, got {started:?}"
                    ));
                }
                if matches!(step, Step::Gamepad | Step::Gameplay)
                    && probe.before_hud_fingerprint == ui.hud.draw_list().fingerprint()
                {
                    return Err("the previous input did not change the presented HUD".into());
                }
                if matches!(step, Step::Wheel | Step::Commit) {
                    probe.before_hud_fingerprint = ui.hud.draw_list().fingerprint();
                }
                let next =
                    check_bridge(&mut probe, *hint, *ime, &fret_actions, &fret_cues, &rumble)?;
                probe.queue(next, window)?;
                probe.last_input_frame = execution.frame();
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        eprintln!("M9C Fret verification failed at {:?}: {error}", probe.step);
        probe.step = Step::Finished;
        probe.batch.clear();
        exit.request_exit();
    }
}

fn matching_present(
    presentation: &DesktopPresentation,
    fret: Option<PresentedFrame>,
    window: InputWindowId,
) -> Option<(DesktopPresentedFrame, PresentedFrame)> {
    presentation.latest().zip(fret).filter(|(desktop, fret)| {
        desktop.window.get() == window.get()
            && desktop.window == fret.window
            && desktop.frame_index == fret.frame_index
            && desktop.direct_surface
            && fret.work.draw_calls > 0
    })
}

impl Probe {
    fn queue(&mut self, step: Step, window: &Window) -> Result<(), String> {
        const CONSUMED: Option<bool> = Some(true);
        const FORWARDED: Option<bool> = Some(false);
        let resolution = window.resolution;
        let origin = hud_origin(resolution);
        let mouse = |position, phase| InputEdgeKind::PointerButton {
            pointer: POINTER,
            button: MouseButton::Left,
            phase,
            position: Some(position),
        };
        let move_pointer = |position| InputEdgeKind::PointerMoved {
            pointer: POINTER,
            position,
        };
        let key = |key, phase| InputEdgeKind::Key { key, phase };
        let gamepad = |button, phase| InputEdgeKind::Gamepad {
            gamepad: GAMEPAD,
            kind: GamepadInputKind::Button { button, phase },
        };
        self.step = step;
        self.sent = false;
        self.batch.clear();
        match step {
            Step::Key => self.batch.extend([
                (key(KeyCode::Tab, Pressed), CONSUMED),
                (key(KeyCode::Tab, Released), None),
                (key(KeyCode::Enter, Pressed), CONSUMED),
                (key(KeyCode::Enter, Released), None),
                (key(GAME_KEY, Pressed), FORWARDED),
                (key(GAME_KEY, Released), FORWARDED),
            ]),
            Step::Click => {
                let point = origin + PULSE_POINT;
                self.batch.extend([
                    (move_pointer(point), CONSUMED),
                    (mouse(point, Pressed), CONSUMED),
                    (mouse(point, Released), CONSUMED),
                ]);
            }
            Step::Wheel => self.batch.push((
                InputEdgeKind::Wheel {
                    pointer: POINTER,
                    delta: Vec2::new(0.0, -1.0),
                    unit: MouseWheelUnit::Lines,
                    phase: TouchPhase::Moved,
                    position: Some(origin + SCROLL_POINT),
                },
                CONSUMED,
            )),
            Step::Gamepad => {
                self.batch.push((
                    InputEdgeKind::Gamepad {
                        gamepad: GAMEPAD,
                        kind: GamepadInputKind::Connected,
                    },
                    FORWARDED,
                ));
                for button in [
                    GamepadButton::DPadRight,
                    GamepadButton::South,
                    GamepadButton::DPadLeft,
                    GamepadButton::South,
                ] {
                    self.batch.extend([
                        (gamepad(button, Pressed), CONSUMED),
                        (gamepad(button, Released), None),
                    ]);
                }
            }
            Step::TextFocus => {
                let point = check_text_point(resolution)?;
                self.batch.extend([
                    (move_pointer(point), CONSUMED),
                    (mouse(point, Pressed), CONSUMED),
                    (mouse(point, Released), CONSUMED),
                ]);
            }
            Step::PreeditStart => self.batch.extend([
                (InputEdgeKind::Ime(ImeEventKind::Enabled), None),
                (preedit("中"), CONSUMED),
            ]),
            Step::PreeditExtend => self.batch.push((preedit(IME_PREEDIT), CONSUMED)),
            Step::Commit => self.batch.push((
                InputEdgeKind::Ime(ImeEventKind::Commit(IME_COMMIT.to_owned())),
                CONSUMED,
            )),
            Step::Gameplay => {
                let width = f64::from(resolution.physical_width) / resolution.scale_factor;
                let point = origin + OUTSIDE_POINT;
                let outside = if width > f64::from(point.x) {
                    point
                } else {
                    // The embedded HUD starts at a logical margin of 16 px.
                    Vec2::splat(4.0)
                };
                self.batch.extend([
                    (InputEdgeKind::Ime(ImeEventKind::Disabled), None),
                    (move_pointer(outside), FORWARDED),
                    (mouse(outside, Pressed), FORWARDED),
                    (mouse(outside, Released), FORWARDED),
                ]);
            }
            _ => {}
        }
        Ok(())
    }

    fn check_edges(&self, frame: &InputFrame) -> Result<(), String> {
        if !frame.is_resolved() {
            return Err("gameplay actions have not been resolved".into());
        }
        let mut actual = frame.edges().iter().enumerate().filter(|(_, edge)| {
            edge.window == self.window
                && edge.seat == SEAT
                && !matches!(edge.kind, InputEdgeKind::Window(_))
        });
        for (kind, consumed) in &self.batch {
            let Some((index, edge)) = actual.next() else {
                return Err(format!("missing projected edge {kind:?}"));
            };
            if edge.kind != *kind {
                return Err(format!("expected edge {kind:?}, got {:?}", edge.kind));
            }
            if consumed.is_some_and(|expected| frame.is_consumed(index) != expected) {
                return Err(format!(
                    "unexpected consumed={} for {kind:?}",
                    frame.is_consumed(index)
                ));
            }
        }
        if let Some((_, extra)) = actual.next() {
            return Err(format!("unexpected synthetic edge {:?}", extra.kind));
        }
        Ok(())
    }

    fn record_steady(&mut self, desktop: DesktopPresentedFrame, fret: PresentedFrame) -> bool {
        if desktop.frame_index <= self.last_input_frame
            || self
                .previous
                .is_some_and(|previous| previous.frame_index == desktop.frame_index)
        {
            return false;
        }
        if !self.previous.is_some_and(|previous| {
            previous.frame_index.checked_add(1) == Some(desktop.frame_index)
                && previous.surface_generation == desktop.surface_generation
                && previous.extent == desktop.extent
        }) {
            self.steady_frames = 0;
        }
        self.previous = Some(desktop);
        if desktop.work.created_buffer_calls == 0
            && desktop.work.created_texture_calls == 0
            && fret.work.is_steady()
        {
            self.steady_frames += 1;
        } else {
            self.steady_frames = 0;
        }
        self.steady_frames >= STEADY_FRAMES
    }
}

fn hud_origin(resolution: WindowResolution) -> Vec2 {
    let safe_area = logical_safe_area(resolution.safe_area_insets, resolution.scale_factor as f32);
    Vec2::new(safe_area.left, safe_area.top)
}

fn check_text_point(resolution: WindowResolution) -> Result<Vec2, String> {
    let scale = resolution.scale_factor;
    let width = f64::from(resolution.physical_width) / scale;
    let height = f64::from(resolution.physical_height) / scale;
    let point = hud_origin(resolution) + TEXT_POINT;
    let [x, y] = point.to_array().map(f64::from);
    if width.is_finite()
        && height.is_finite()
        && (0.0..width).contains(&x)
        && (0.0..height).contains(&y)
    {
        Ok(point)
    } else {
        Err(format!(
            "the Callsign probe point {point:?} is outside the {width}x{height} logical window at scale {scale}"
        ))
    }
}

fn preedit(text: &str) -> InputEdgeKind {
    InputEdgeKind::Ime(ImeEventKind::Preedit {
        text: text.to_owned(),
        cursor: Some((text.len(), text.len())),
    })
}

fn check_triggers(
    actions: &[&FretUiAction],
    names: &[&str],
    source: ChangeSource,
) -> Result<NodeId, String> {
    if actions.len() == names.len()
        && actions.iter().zip(names).all(|(message, &name)| {
            matches!(message.action, UiAction::Trigger { source_kind, .. } if source_kind == source)
                && message.name.as_deref() == Some(name)
        })
        && let Some(message) = actions.last()
        && let UiAction::Trigger { source: node, .. } = message.action
    {
        return Ok(node);
    }
    Err(format!(
        "expected Fret {source:?} actions {names:?}, got {actions:?}"
    ))
}

fn check_click_cue(cues: &[&FretUiCue], node: NodeId, source: ChangeSource) -> Result<(), String> {
    if !cues.iter().any(|message| {
        message.cue.source == node
            && message.cue.source_kind == source
            && message.cue.trigger == CueTrigger::Click
            && message.cue.cue.0.as_str() == "audio/click.wav"
            && message.cue.haptic == HapticKind::Light
            && message.audio_started
    }) {
        return Err(format!(
            "no accepted Pulse audio and haptic cue for {source:?}"
        ));
    }
    Ok(())
}

fn check_bridge(
    probe: &mut Probe,
    hint: WindowCursorHint,
    ime: WindowImeState,
    actions: &[&FretUiAction],
    cues: &[&FretUiCue],
    rumble: &[&GamepadRumble],
) -> Result<Step, String> {
    match probe.step {
        Step::Key => {
            let node = check_triggers(actions, &[PULSE], ChangeSource::Keyboard)?;
            check_click_cue(cues, node, ChangeSource::Keyboard)?;
            Ok(Step::Click)
        }
        Step::Click => {
            let node = check_triggers(actions, &[PULSE], ChangeSource::Mouse)?;
            check_click_cue(cues, node, ChangeSource::Mouse)?;
            check_cursor(hint, WindowCursorHint::Fallback(CursorIcon::Pointer))?;
            Ok(Step::Wheel)
        }
        Step::Wheel if actions.is_empty() => Ok(Step::Gamepad),
        Step::Wheel => Err(format!("the scroll emitted Fret actions {actions:?}")),
        Step::Gamepad => {
            let node = check_triggers(actions, &[RESET, PULSE], ChangeSource::Gamepad)?;
            check_click_cue(cues, node, ChangeSource::Gamepad)?;
            let expected = GamepadRumble::Pulse {
                gamepad: Some(GAMEPAD),
                strong: 0.0,
                weak: 0.25,
                duration: Duration::from_millis(60),
            };
            if rumble != [&expected] {
                return Err(format!(
                    "missing targeted Light gamepad rumble, got {rumble:?}"
                ));
            }
            Ok(Step::TextFocus)
        }
        Step::TextFocus => {
            check_cursor(hint, WindowCursorHint::Override(CursorIcon::Text))?;
            check_no_edit(actions)?;
            Ok(Step::PreeditStart)
        }
        Step::PreeditStart => {
            ime_candidate(ime)?;
            check_no_edit(actions)?;
            Ok(Step::PreeditExtend)
        }
        Step::PreeditExtend => {
            check_no_edit(actions)?;
            probe.first_candidate = Some(ime_candidate(ime)?);
            Ok(Step::Commit)
        }
        Step::Commit => {
            let candidate = ime_candidate(ime)?;
            if probe.first_candidate.is_none_or(|first| {
                candidate.position != first.position || candidate.size[0] <= first.size[0]
            }) {
                return Err(format!(
                    "IME candidate area did not grow with the CJK preedit: {:?} to {candidate:?}",
                    probe.first_candidate
                ));
            }
            if !matches!(
                actions,
                [message] if matches!(
                    &message.action,
                    UiAction::SetPath {
                        value: UiValue::Str(text),
                        phase: EditPhase::Commit,
                        source_kind: ChangeSource::Keyboard,
                        ..
                    } if text.as_ref() == IME_COMMIT
                )
            ) {
                return Err(format!("expected one CJK text commit, got {actions:?}"));
            }
            Ok(Step::Gameplay)
        }
        Step::Gameplay => {
            check_cursor(hint, WindowCursorHint::Inherit)?;
            ime_candidate(ime)?;
            if !actions.is_empty() {
                return Err(format!(
                    "the outside click emitted Fret actions {actions:?}"
                ));
            }
            Ok(Step::Steady)
        }
        step => Err(format!("invalid verification step {step:?}")),
    }
}

fn check_no_edit(actions: &[&FretUiAction]) -> Result<(), String> {
    if actions.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "preedit emitted Fret actions before commit: {actions:?}"
        ))
    }
}

fn ime_candidate(ime: WindowImeState) -> Result<WindowImeRect, String> {
    ime.candidate_rect
        .filter(|rect| {
            ime.enabled
                && rect.position.into_iter().all(f32::is_finite)
                && rect.position[1] > 210.0
                && rect
                    .size
                    .into_iter()
                    .all(|value| value.is_finite() && value > 0.0)
        })
        .ok_or_else(|| format!("expected a valid IME candidate area at the callsign, got {ime:?}"))
}

fn check_cursor(actual: WindowCursorHint, expected: WindowCursorHint) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!("expected cursor hint {expected:?}, got {actual:?}"))
    }
}

#[test]
fn callsign_probe_fits_the_initial_window_at_high_dpi() {
    let [width, height] = crate::INITIAL_WINDOW_SIZE;
    for scale in [1.5, 2.0] {
        check_text_point(WindowResolution::new(width, height).with_scale_factor(scale)).unwrap();
        assert!(
            check_text_point(WindowResolution::new(480, 320).with_scale_factor(scale)).is_err()
        );
    }
}
