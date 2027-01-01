use super::*;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Pointer {
    Mouse,
    Touch(u64),
}

impl Pointer {
    pub(super) fn id(self) -> PointerId {
        match self {
            Self::Mouse => PointerId::Mouse,
            Self::Touch(id) => PointerId::Touch(id),
        }
    }
}

pub(super) enum Intent {
    Move,
    Down(PointerButton),
    Up(PointerButton),
    Wheel([f32; 2], Modifiers),
    Cancel,
}

impl Intent {
    pub(super) fn event(&self, id: PointerId, point: Vec2, previous: Vec2) -> InputEvent {
        let point_array = point.to_array();
        match *self {
            Self::Move => InputEvent::PointerMove {
                id,
                point: point_array,
                delta: (point - previous).to_array(),
            },
            Self::Down(button) => InputEvent::PointerDown {
                id,
                point: point_array,
                button,
            },
            Self::Up(button) => InputEvent::PointerUp {
                id,
                point: point_array,
                button,
            },
            Self::Wheel(delta, modifiers) => InputEvent::Wheel {
                id,
                point: point_array,
                delta,
                modifiers,
            },
            Self::Cancel => InputEvent::PointerCancel { id },
        }
    }
}

pub(super) fn exit(surfaces: &mut Surfaces, output: &mut Output, pointer: Pointer, route: Route) {
    if let Some(surface) = surfaces.get_mut(&route.ui) {
        let binding_generation = surface.binding_generation;
        output.dispatch(
            route.ui,
            &mut surface.document,
            binding_generation,
            if route.captured {
                InputEvent::PointerCancel { id: pointer.id() }
            } else {
                InputEvent::PointerLeave { id: pointer.id() }
            },
            None,
        );
    }
}

pub(super) fn pointer_intent(
    kind: &InputEdgeKind,
    modifiers: Modifiers,
) -> Option<(Pointer, Intent, Option<Vec2>)> {
    let mouse = InputPointerId::PRIMARY;
    let (pointer, intent, position) = match *kind {
        InputEdgeKind::PointerMoved { pointer, position } if pointer == mouse => {
            (Pointer::Mouse, Intent::Move, Some(position))
        }
        InputEdgeKind::PointerLeft { pointer } | InputEdgeKind::PointerCaptureLost { pointer }
            if pointer == mouse =>
        {
            (Pointer::Mouse, Intent::Cancel, None)
        }
        InputEdgeKind::PointerButton {
            pointer,
            button,
            phase,
            position,
        } if pointer == mouse => {
            let button = mouse_button(button);
            let intent = match phase {
                ButtonTransitionPhase::Pressed => Intent::Down(button),
                ButtonTransitionPhase::Released => Intent::Up(button),
            };
            (Pointer::Mouse, intent, position)
        }
        InputEdgeKind::Wheel {
            pointer,
            delta,
            unit,
            phase,
            position,
        } if pointer == mouse && phase != TouchPhase::Cancelled && delta != Vec2::ZERO => {
            let scaled = wheel_delta(delta, unit);
            if !scaled.into_iter().all(f32::is_finite) {
                return None;
            }
            (Pointer::Mouse, Intent::Wheel(scaled, modifiers), position)
        }
        InputEdgeKind::Touch {
            id,
            phase,
            position,
            ..
        } => {
            let intent = match phase {
                TouchPhase::Started => Intent::Down(PointerButton::Primary),
                TouchPhase::Moved => Intent::Move,
                TouchPhase::Ended => Intent::Up(PointerButton::Primary),
                TouchPhase::Cancelled => Intent::Cancel,
            };
            (Pointer::Touch(id), intent, Some(position))
        }
        _ => return None,
    };
    Some((pointer, intent, position.filter(|point| point.is_finite())))
}
