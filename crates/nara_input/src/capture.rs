use std::collections::{BTreeMap, BTreeSet};

use nara_ecs::{Res, ResMut, Resource};

use crate::{
    ActionMaps, ActionState,
    ButtonTransitionPhase::Pressed,
    ImeEventKind, InputBinding, InputEdge, InputEdgeKind, InputFrame, InputSeatId, InputWindowId,
    KeyCode,
    axis::GAMEPAD_NEUTRAL,
    calibration::pipeline::CalibratedInput,
    control::{Control, ControlLoss, Sample},
    devices::DeviceMessageWriters,
    physical::PhysicalInput,
    relative,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaptureDevices {
    #[default]
    All,
    KeyboardMouse,
    Gamepad,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturePolicy {
    pub cancel_controls: Vec<InputBinding>,
    pub allowed_devices: CaptureDevices,
    pub excluded_controls: Vec<InputBinding>,
}
impl CapturePolicy {
    pub fn for_seat(maps: &ActionMaps, seat: InputSeatId) -> Self {
        let context = crate::ActionContext::navigation();
        let mut query = crate::BindingQuery::new(seat, &context, "ui.cancel");
        query.include_inactive_contexts = true;
        let controls = maps
            .evaluator()
            .effective_bindings(query)
            .map(|c| c.binding.input)
            .collect();
        Self::new(controls)
    }
    pub(crate) fn new(mut cancel_controls: Vec<InputBinding>) -> Self {
        if cancel_controls.is_empty() {
            cancel_controls.push(InputBinding::Key(KeyCode::Escape));
        }
        Self {
            cancel_controls,
            allowed_devices: CaptureDevices::All,
            excluded_controls: Vec::new(),
        }
    }
    pub(crate) fn allows(&self, input: InputBinding) -> bool {
        let pad = matches!(
            input,
            InputBinding::GamepadAxis(_) | InputBinding::GamepadButton(_)
        );
        !self.excluded_controls.contains(&input)
            && match self.allowed_devices {
                CaptureDevices::All => true,
                CaptureDevices::Gamepad => pad,
                CaptureDevices::KeyboardMouse => !pad,
            }
    }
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
    policy: Option<CapturePolicy>,
    pending_result: Option<InputCaptureResult>,
}

/// The active rebinding operation and the controls it has consumed until release or recentering.
/// There is one operation at a time, scoped to exactly one window and seat.
#[derive(Debug, Default, Resource)]
pub struct InputCapture {
    request: Option<Request>,
    result: Option<InputCaptureResult>,
    last_cancel: Option<(Endpoint, u64)>,
    held: BTreeMap<SeatControl, Sample>,
    suppressed: BTreeSet<SeatControl>,
    navigation: crate::navigation::NavigationState,
}

impl InputCapture {
    pub fn begin_button_capture(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.begin((window, seat), CaptureKind::Button);
    }

    pub fn begin_axis_capture(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.begin((window, seat), CaptureKind::Axis);
    }

    pub fn begin_with_policy(
        &mut self,
        window: InputWindowId,
        seat: InputSeatId,
        button: bool,
        mut policy: CapturePolicy,
    ) {
        if policy.cancel_controls.is_empty() {
            policy
                .cancel_controls
                .push(InputBinding::Key(KeyCode::Escape));
        }
        self.begin(
            (window, seat),
            if button {
                CaptureKind::Button
            } else {
                CaptureKind::Axis
            },
        );
        self.request.as_mut().unwrap().policy = Some(policy);
    }
    pub fn is_active(&self, seat: InputSeatId) -> bool {
        self.request.as_ref().is_some_and(|r| r.endpoint.1 == seat)
    }
    /// Cancels the active operation, keeping any consumed controls suppressed until release.
    pub fn cancel(&mut self) -> bool {
        let Some(request) = self.request.take() else {
            return false;
        };
        self.last_cancel = Some((request.endpoint, crate::state::next_revision().0));
        self.result = Some(InputCaptureResult::Cancelled);
        true
    }

    pub fn last_cancellation(&self, window: InputWindowId, seat: InputSeatId) -> Option<u64> {
        self.last_cancel
            .filter(|(e, _)| *e == (window, seat))
            .map(|(_, n)| n)
    }
    pub fn suppress_held(&mut self, window: InputWindowId, seat: InputSeatId) {
        self.suppressed.extend(
            self.held
                .keys()
                .copied()
                .filter(|(s, c)| (*s, c.window) == (seat, window)),
        );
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
            policy: None,
            pending_result: None,
        });
        self.result = None;
    }

    fn route(
        &mut self,
        edge: &InputEdge,
        relative: Option<InputBinding>,
        preview: Option<crate::calibration::pipeline::CalibratedSample>,
    ) -> bool {
        if let Some(loss) = ControlLoss::from_edge(edge) {
            self.held
                .retain(|&(seat, control), _| !loss.affects(seat, control));
            self.suppressed
                .retain(|&(seat, control)| !loss.affects(seat, control));
            if let Some(request) = &mut self.request {
                if matches!(loss, ControlLoss::Device(w,s,crate::control::Device::Gamepad(_)) if (w,s)==request.endpoint)
                    || matches!(loss, ControlLoss::Application)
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
                && request.policy.as_ref().unwrap().allows(binding)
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
        let sample = match preview {
            Some(crate::calibration::pipeline::CalibratedSample::Axis(value, _)) => {
                Sample::Axis(value)
            }
            _ => sample,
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

        let policy = request.policy.as_ref().unwrap();
        if policy.cancel_controls.contains(&control.binding) && previous.is_none() {
            request.pending_result = Some(InputCaptureResult::Cancelled);
        } else if policy.allows(control.binding)
            && request.opening_buttons.is_empty()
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
    profiles: Res<crate::DeviceCalibrations>,
    #[cfg(feature = "gamepad")] gamepads: Option<Res<crate::native_gamepad::GamepadDevices>>,
    #[cfg(feature = "replay")] replay: Option<Res<crate::replay::FixedInputReplay>>,
) {
    if frame.resolved || std::mem::replace(&mut frame.captured, true) {
        return;
    }
    #[cfg(feature = "replay")]
    actions.track_fixed_input(replay.is_none_or(|replay| replay.accepts_live_input()));
    #[cfg(not(feature = "replay"))]
    actions.track_fixed_input(true);
    let capture = &mut *capture;
    actions.invalidate_mappings(&maps);
    let blocked_text = capture.request.as_ref().map(|request| request.endpoint);
    if let Some(request) = &mut capture.request
        && std::mem::take(&mut request.takeover)
    {
        let (window, seat) = request.endpoint;
        request
            .policy
            .get_or_insert_with(|| CapturePolicy::for_seat(&maps, seat));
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
        #[cfg(feature = "gamepad")]
        let hardware = match edge.kind {
            InputEdgeKind::Gamepad {
                gamepad,
                kind: crate::GamepadInputKind::Axis { axis, .. },
            } => gamepads
                .as_deref()
                .map_or(0.0, |g| g.hardware_deadzone(gamepad, axis)),
            _ => 0.0,
        };
        #[cfg(not(feature = "gamepad"))]
        let hardware = 0.0;
        let scoped = capture
            .request
            .as_ref()
            .is_some_and(|r| r.endpoint == (edge.window, edge.seat))
            || Control::sample(edge)
                .is_some_and(|(c, _)| capture.suppressed.contains(&(edge.seat, c)));
        let preview = calibrated.preview_navigation(
            edge,
            &profiles,
            hardware,
            scoped || frame.is_consumed(index),
        );
        let claimed = capture.route(edge, relative, preview) || text_blocked;
        let nav =
            capture
                .navigation
                .evaluate(&maps, edge, preview, claimed || frame.is_consumed(index));
        frame.navigation.push(nav);
        if claimed {
            frame.consume_by(index, crate::InputConsumptionOwner::Capture);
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
        if result == InputCaptureResult::Cancelled {
            let endpoint = capture.request.as_ref().unwrap().endpoint;
            capture.last_cancel = Some((endpoint, crate::state::next_revision().0));
        }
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
        frame.owners.push(crate::InputConsumptionOwner::Unclaimed);
        frame.event_ids.push(crate::state::next_revision().0);
        frame.navigation.push(None);
    }
}
