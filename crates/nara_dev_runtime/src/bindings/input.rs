use nara_core::Vec2;
use nara_dev_protocol::session_rpc::{InputReceipt, SyntheticInputKind as Kind, TickInputEvent};
use nara_ecs::World;
use nara_input::{
    self as input, AxisValue, ButtonTransitionPhase as Phase, GamepadInputKind, InputEdge,
    InputEdgeKind as Edge, InputPointerId, InputSeatId, InputWindowId, KeyCode, MouseButton,
    MouseWheelUnit, TouchPhase,
};

#[derive(Debug, thiserror::Error)]
#[error("synthetic_input_unavailable")]
pub(crate) struct SyntheticInputUnavailable;

/// Validate before selecting either a built-in or a user-installed input handler.
pub(crate) fn preflight(event: &TickInputEvent) -> Result<(), SyntheticInputUnavailable> {
    match event.kind {
        Kind::KeyDown { .. }
        | Kind::KeyUp { .. }
        | Kind::Text { .. }
        | Kind::PointerDown { .. }
        | Kind::PointerUp { .. }
        | Kind::PointerMove { .. }
        | Kind::PointerScroll { .. }
        | Kind::GamepadButton { .. }
        | Kind::GamepadAxis { .. }
        | Kind::SemanticUiClick { .. }
        | Kind::SemanticUiText { .. } => Ok(()),
        _ => Err(SyntheticInputUnavailable),
    }
}
pub(crate) fn inject(
    w: &mut World,
    index: usize,
    tick: u64,
    event: &TickInputEvent,
) -> InputReceipt {
    let result = dispatch(w, event);
    InputReceipt {
        index,
        tick,
        accepted: result.is_ok(),
        consumed_by_ui: matches!(result, Ok(true)),
        detail: result.err(),
    }
}
fn dispatch(w: &mut World, event: &TickInputEvent) -> Result<bool, String> {
    let seat = InputSeatId::new(event.seat);
    let pointer = InputPointerId::PRIMARY;
    let phase = |down| {
        if down {
            Phase::Pressed
        } else {
            Phase::Released
        }
    };
    let kind = match &event.kind {
        Kind::KeyDown { code, .. } | Kind::KeyUp { code } => Edge::Key {
            key: KeyCode::from_wire_name(code).ok_or("unknown physical key")?,
            phase: phase(matches!(event.kind, Kind::KeyDown { .. })),
        },
        Kind::Text { text } => Edge::Text(text.clone()),
        Kind::PointerMove { x, y } => Edge::PointerMoved {
            pointer,
            position: Vec2::new(*x, *y),
        },
        Kind::PointerDown { button, x, y } | Kind::PointerUp { button, x, y } => {
            Edge::PointerButton {
                pointer,
                button: match button.to_ascii_lowercase().as_str() {
                    "primary" | "left" => MouseButton::Left,
                    "secondary" | "right" => MouseButton::Right,
                    "middle" => MouseButton::Middle,
                    _ => return Err("unknown pointer button".into()),
                },
                phase: phase(matches!(event.kind, Kind::PointerDown { .. })),
                position: Some(Vec2::new(*x, *y)),
            }
        }
        Kind::PointerScroll { dx, dy } => Edge::Wheel {
            pointer,
            delta: Vec2::new(*dx, *dy),
            unit: MouseWheelUnit::Pixels,
            phase: TouchPhase::Moved,
            position: None,
        },
        Kind::GamepadButton {
            gamepad,
            button,
            pressed,
        } => Edge::Gamepad {
            gamepad: gamepad.unwrap_or(u64::from(event.seat)),
            kind: GamepadInputKind::Button {
                button: (0..=18)
                    .filter_map(input::GamepadButton::from_code)
                    .find(|v| format!("{v:?}").eq_ignore_ascii_case(button))
                    .ok_or("unknown gamepad button")?,
                phase: phase(*pressed),
            },
        },
        Kind::GamepadAxis {
            gamepad,
            axis,
            value,
        } => Edge::Gamepad {
            gamepad: gamepad.unwrap_or(u64::from(event.seat)),
            kind: GamepadInputKind::Axis {
                axis: (0..=15)
                    .filter_map(input::GamepadAxis::from_code)
                    .find(|v| format!("{v:?}").eq_ignore_ascii_case(axis))
                    .ok_or("unknown gamepad axis")?,
                value: AxisValue::new(*value).map_err(|e| e.to_string())?,
            },
        },
        Kind::TouchStart { .. }
        | Kind::TouchMove { .. }
        | Kind::TouchEnd { .. }
        | Kind::TouchCancel { .. }
        | Kind::ImeBegin { .. }
        | Kind::ImePreedit { .. }
        | Kind::ImeCommit { .. }
        | Kind::ImeCancel { .. }
        | Kind::GamepadConnect { .. }
        | Kind::GamepadDisconnect { .. }
        | Kind::WindowFocus { .. }
        | Kind::WindowBlur { .. }
        | Kind::ViewportMetricsChanged { .. } => return Err(SyntheticInputUnavailable.to_string()),
        Kind::SemanticUiClick { .. } | Kind::SemanticUiText { .. } => {
            #[cfg(feature = "ui-inspect")]
            return super::ui::dispatch(w, &event.kind);
            #[cfg(not(feature = "ui-inspect"))]
            return Err("UI inspection unavailable".into());
        }
    };
    let mut send = |kind| {
        w.write_message(InputEdge::new(InputWindowId::PRIMARY, seat, kind))
            .ok_or("input messages unavailable")
    };
    send(kind)?;
    if let Kind::KeyDown {
        text: Some(text), ..
    } = &event.kind
    {
        send(Edge::Text(text.clone()))?;
    }
    Ok(false)
}
