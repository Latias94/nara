use crate::{
    AxisValue, ButtonTransitionPhase, GamepadInputKind, InputBinding, InputEdge, InputEdgeKind,
    InputPointerId, InputSeatId, InputWindowEvent, InputWindowId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Device {
    Keyboard,
    Pointer(InputPointerId),
    Gamepad(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Control {
    pub(crate) window: InputWindowId,
    pub(crate) device: Device,
    pub(crate) binding: InputBinding,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Sample {
    Button(ButtonTransitionPhase),
    Axis(AxisValue),
}

impl Control {
    pub(crate) fn sample(edge: &InputEdge) -> Option<(Self, Sample)> {
        let (device, binding, sample) = match edge.kind {
            InputEdgeKind::Key { key, phase } => (
                Device::Keyboard,
                InputBinding::Key(key),
                Sample::Button(phase),
            ),
            InputEdgeKind::PointerButton {
                pointer,
                button,
                phase,
                ..
            } => (
                Device::Pointer(pointer),
                InputBinding::Mouse(button),
                Sample::Button(phase),
            ),
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Button { button, phase },
            } => (
                Device::Gamepad(gamepad),
                InputBinding::GamepadButton(button.code()),
                Sample::Button(phase),
            ),
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Axis { axis, value },
            } => (
                Device::Gamepad(gamepad),
                InputBinding::GamepadAxis(axis.code()),
                Sample::Axis(value),
            ),
            _ => return None,
        };
        Some((
            Self {
                window: edge.window,
                device,
                binding,
            },
            sample,
        ))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ControlLoss {
    Application,
    Window(InputWindowId),
    WindowPointers(InputWindowId),
    Device(InputWindowId, InputSeatId, Device),
}

impl ControlLoss {
    pub(crate) fn from_edge(edge: &InputEdge) -> Option<Self> {
        let loss = match edge.kind {
            InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended) => Self::Application,
            InputEdgeKind::Window(
                InputWindowEvent::Focused(false)
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired,
            ) => Self::Window(edge.window),
            InputEdgeKind::Window(
                InputWindowEvent::ViewportMetricsChanged { .. }
                | InputWindowEvent::Resized { .. }
                | InputWindowEvent::ScaleFactorChanged { .. },
            ) => Self::WindowPointers(edge.window),
            InputEdgeKind::PointerLeft { pointer }
            | InputEdgeKind::PointerCaptureLost { pointer } => {
                Self::Device(edge.window, edge.seat, Device::Pointer(pointer))
            }
            InputEdgeKind::Gamepad {
                gamepad,
                kind: GamepadInputKind::Disconnected,
            } => Self::Device(edge.window, edge.seat, Device::Gamepad(gamepad)),
            _ => return None,
        };
        Some(loss)
    }

    pub(crate) fn affects(self, seat: InputSeatId, control: Control) -> bool {
        self.affects_device(control.window, seat, control.device)
    }

    pub(crate) fn affects_device(
        self,
        window: InputWindowId,
        seat: InputSeatId,
        device: Device,
    ) -> bool {
        match self {
            Self::Application => true,
            Self::Window(owner) => owner == window,
            Self::WindowPointers(owner) => owner == window && matches!(device, Device::Pointer(_)),
            Self::Device(owner, player, lost) => (owner, player, lost) == (window, seat, device),
        }
    }
}
