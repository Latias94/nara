use std::collections::{BTreeMap, BTreeSet};

use nara_ecs::{Res, ResMut, Resource};

use crate::{
    ActionMaps, ActionState,
    ButtonTransitionPhase::Pressed,
    GamepadButton, ImeEventKind, InputBinding, InputEdge, InputEdgeKind, InputFrame, InputSeatId,
    InputWindowId, KeyCode,
    axis::GAMEPAD_NEUTRAL,
    calibration::pipeline::CalibratedInput,
    control::{Control, ControlLoss, Sample},
    devices::DeviceMessageWriters,
    physical::PhysicalInput,
    relative,
};

pub(crate) fn is_cancel_input(input: InputBinding) -> bool {
    input == InputBinding::Key(KeyCode::Escape)
        || input == InputBinding::GamepadButton(GamepadButton::East.code())
}

const AXIS_ACTIVATION: f32 = 0.5;

type Endpoint = (InputWindowId, InputSeatId);
type SeatControl = (InputSeatId, Control);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputCaptureResult {
    Captured(InputBinding),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureKind {
    Button,
    Axis,
}

#[derive(Debug)]
struct Request {
    endpoint: Endpoint,
    kind: CaptureKind,
    opening_buttons: BTreeSet<SeatControl>,
    takeover: bool,
    pending_result: Option<InputCaptureResult>,
}

/// The active rebinding operation and the controls it has consumed until release or recentering.
/// There is one operation at a time, scoped to exactly one window and seat.
#[derive(Debug, Default, Resource)]
pub struct InputCapture {
    request: Option<Request>,
    result: Option<InputCaptureResult>,
    held: BTreeMap<SeatControl, Sample>,
    suppressed: BTreeSet<SeatControl>,
}

impl InputCapture {
    pub fn begin_button_capture(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.begin((window, seat), CaptureKind::Button);
    }

    pub fn begin_axis_capture(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.begin((window, seat), CaptureKind::Axis);
    }

    /// Cancels the active operation, keeping any consumed controls suppressed until release.
    pub fn cancel(&mut self) -> bool {
        if self.request.take().is_none() {
            return false;
        }
        self.result = Some(InputCaptureResult::Cancelled);
        true
    }

    pub fn take_result(&mut self) -> Option<InputCaptureResult> {
        self.result.take()
    }

    #[must_use]
    pub fn blocks_ime(&self, window: InputWindowId) -> bool {
        self.request
            .as_ref()
            .is_some_and(|request| request.endpoint.0 == window)
    }

    fn begin(&mut self, endpoint: Endpoint, kind: CaptureKind) {
        let opening_buttons = self
            .held
            .iter()
            .filter(|&(&(seat, control), sample)| {
                (control.window, seat) == endpoint && matches!(sample, Sample::Button(Pressed))
            })
            .map(|(&address, _)| address)
            .collect();
        self.request = Some(Request {
            endpoint,
            kind,
            opening_buttons,
            takeover: true,
            pending_result: None,
        });
        self.result = None;
    }

    fn route(&mut self, edge: &InputEdge, relative: Option<InputBinding>) -> bool {
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.held
                .retain(|&(seat, control), _| !loss.affects(seat, control));
            self.suppressed
                .retain(|&(seat, control)| !loss.affects(seat, control));
            if let Some(request) = &mut self.request {
                if matches!(loss, ControlLoss::Application)
                    || matches!(loss, ControlLoss::Window(window) if window == request.endpoint.0)
                {
                    self.cancel();
                } else {
                    request
                        .opening_buttons
                        .retain(|&(seat, control)| !loss.affects(seat, control));
                }
            }
            return false;
        }

        let endpoint = (edge.window, edge.seat);
        let request = self
            .request
            .as_mut()
            .filter(|request| request.endpoint == endpoint);
        let Some((control, sample)) = Control::sample(edge) else {
            let Some(request) = request else {
                return false;
            };
            if request.kind == CaptureKind::Axis
                && request.opening_buttons.is_empty()
                && request.pending_result.is_none()
                && let Some(binding) = relative
            {
                request.pending_result = Some(InputCaptureResult::Captured(binding));
            }
            return matches!(
                edge.kind,
                InputEdgeKind::Wheel { .. }
                    | InputEdgeKind::Touch { .. }
                    | InputEdgeKind::MouseMotion { .. }
                    | InputEdgeKind::PointerMoved { .. }
            );
        };
        let address = (edge.seat, control);
        let active = match sample {
            Sample::Button(phase) => phase == Pressed,
            Sample::Axis(value) => value.get().abs() > GAMEPAD_NEUTRAL,
        };
        let (previous, was_suppressed) = if active {
            (
                self.held.insert(address, sample),
                self.suppressed.contains(&address),
            )
        } else {
            (self.held.remove(&address), self.suppressed.remove(&address))
        };
        let Some(request) = request else {
            return was_suppressed;
        };
        if !active {
            request.opening_buttons.remove(&address);
            return true;
        }
        self.suppressed.insert(address);
        if request.pending_result.is_some() {
            return true;
        }

        if is_cancel_input(control.binding) && previous.is_none() {
            request.pending_result = Some(InputCaptureResult::Cancelled);
        } else if request.opening_buttons.is_empty()
            && match (request.kind, sample) {
                (CaptureKind::Button, Sample::Button(Pressed)) => previous.is_none(),
                (CaptureKind::Axis, Sample::Axis(value)) => {
                    value.get().abs() >= AXIS_ACTIVATION
                        && !matches!(previous, Some(Sample::Axis(last)) if last.get().abs() >= AXIS_ACTIVATION)
                }
                _ => false,
            }
        {
            request.pending_result = Some(InputCaptureResult::Captured(control.binding));
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture_input(
    mut frame: ResMut<InputFrame>,
    mut capture: ResMut<InputCapture>,
    mut physical: ResMut<PhysicalInput>,
    maps: Res<ActionMaps>,
    mut actions: ResMut<ActionState>,
    mut calibrated: ResMut<CalibratedInput>,
    mut messages: DeviceMessageWriters,
    #[cfg(feature = "replay")] replay: Option<Res<crate::replay::FixedInputReplay>>,
) {
    if frame.resolved {
        return;
    }
    #[cfg(feature = "replay")]
    actions.track_fixed_input(replay.is_none_or(|replay| replay.accepts_live_input()));
    #[cfg(not(feature = "replay"))]
    actions.track_fixed_input(true);
    let capture = &mut *capture;
    let blocked_text = capture.request.as_ref().map(|request| request.endpoint);
    if let Some(request) = &mut capture.request
        && std::mem::take(&mut request.takeover)
    {
        let (window, seat) = request.endpoint;
        capture.suppressed.extend(
            capture
                .held
                .keys()
                .copied()
                .filter(|(player, control)| (control.window, *player) == (window, seat)),
        );
        calibrated.clear_gamepads_at(window, seat);
        actions.release(&maps, |player, control| {
            (control.window, player) == (window, seat)
        });
        actions.clear_fixed_relative(window, seat);
    }
    let raw = capture
        .request
        .as_ref()
        .filter(|request| request.kind == CaptureKind::Axis)
        .map(|_| relative::raw_pointers(&frame));
    for index in 0..frame.edges().len() {
        let edge = &frame.edges()[index];
        let text_blocked = blocked_text == Some((edge.window, edge.seat))
            && matches!(
                edge.kind,
                InputEdgeKind::Text(_)
                    | InputEdgeKind::Ime(
                        ImeEventKind::Enabled
                            | ImeEventKind::Preedit { .. }
                            | ImeEventKind::Commit(_)
                    )
            );
        let relative = raw
            .as_ref()
            .and_then(|raw| relative::capture_binding(&frame, index, raw));
        if capture.route(edge, relative) || text_blocked {
            frame.consume(index);
        }
        if !text_blocked {
            messages.write(&frame.edges()[index]);
        }
    }
    // A window loss in this batch can cancel a selection before it reaches the caller.
    if let Some(result) = capture
        .request
        .as_ref()
        .and_then(|request| request.pending_result)
    {
        capture.request = None;
        capture.result = Some(result);
    }
    if let Some((window, seat)) = blocked_text
        && physical.cancel_composition(window, seat)
    {
        let disabled = InputEdge::new(window, seat, InputEdgeKind::Ime(ImeEventKind::Disabled));
        messages.write(&disabled);
        frame.edges.push(disabled);
        frame.consumed.push(false);
    }
}
