use std::collections::{BTreeMap, BTreeSet};

use nara_core::Vec2;

use crate::{
    InputBinding, InputEdgeKind, InputFrame, InputPointerId, InputSeatId, InputWindowId, MouseAxis,
    PointerState, TouchPhase,
    control::{Control, ControlLoss, Device},
};

type Pointer = (InputWindowId, InputSeatId, InputPointerId);

/// Pointer axes accumulated after routing. Raw motion takes precedence over the
/// cursor events for its pointer, including when UI consumes the raw sample or it sums to zero.
#[derive(Debug, Default)]
pub(crate) struct RelativeInput(BTreeMap<Pointer, Deltas>);

#[derive(Debug, Default)]
struct Deltas {
    raw: Option<Vec2>,
    filtered: bool,
    cursor: Vec2,
    wheel: Vec2,
}

impl RelativeInput {
    pub(crate) fn apply_loss(&mut self, loss: ControlLoss) {
        self.0.retain(|&(window, seat, pointer), _| {
            !loss.affects_device(window, seat, Device::Pointer(pointer))
        });
    }

    pub(crate) fn observe(&mut self, frame: &InputFrame, index: usize) {
        let edge = &frame.edges()[index];
        let consumed = frame.is_consumed(index);
        let deltas = |pointer| (edge.window, edge.seat, pointer);
        match edge.kind {
            InputEdgeKind::MouseMotion { pointer, delta } => {
                let entry = self.0.entry(deltas(pointer)).or_default();
                let raw = entry.raw.get_or_insert(Vec2::ZERO);
                if consumed {
                    entry.filtered = true;
                } else {
                    *raw += delta;
                }
            }
            InputEdgeKind::PointerMoved { pointer, .. } if !consumed => {
                let delta = frame.pointer_delta(index);
                if delta != Vec2::ZERO {
                    self.0.entry(deltas(pointer)).or_default().cursor += delta;
                }
            }
            InputEdgeKind::Wheel {
                pointer,
                delta,
                phase,
                ..
            } if !consumed && phase != TouchPhase::Cancelled => {
                self.0.entry(deltas(pointer)).or_default().wheel += delta;
            }
            _ => {}
        }
    }

    pub(crate) fn controls<'a>(
        &'a self,
        pointers: Option<&'a PointerState>,
    ) -> impl Iterator<Item = (InputSeatId, Control, Vec2)> + 'a {
        self.0
            .iter()
            .flat_map(move |(&(window, seat, pointer), deltas)| {
                let physical =
                    pointers.map(|pointers| pointers.raw_delta_at(window, seat, pointer));
                let motion = deltas.motion(physical);
                [
                    (InputBinding::MouseMotionAxis(MouseAxis::X), motion),
                    (InputBinding::MouseMotionAxis(MouseAxis::Y), motion),
                    (InputBinding::MouseWheelAxis(MouseAxis::X), deltas.wheel),
                    (InputBinding::MouseWheelAxis(MouseAxis::Y), deltas.wheel),
                ]
                .into_iter()
                .filter_map(move |(binding, delta)| {
                    (delta != Vec2::ZERO && delta.is_finite()).then_some((
                        seat,
                        Control {
                            window,
                            device: Device::Pointer(pointer),
                            binding,
                        },
                        delta,
                    ))
                })
            })
    }

    pub(crate) fn motion_at(
        &self,
        window: InputWindowId,
        seat: InputSeatId,
        pointer: InputPointerId,
        pointers: &PointerState,
    ) -> Vec2 {
        self.0
            .get(&(window, seat, pointer))
            .map_or(Vec2::ZERO, |deltas| {
                deltas.motion(Some(pointers.raw_delta_at(window, seat, pointer)))
            })
    }
}

impl Deltas {
    fn motion(&self, physical: Option<Vec2>) -> Vec2 {
        match (self.raw, physical) {
            (Some(_), Some(raw)) if !self.filtered => raw,
            (Some(raw), _) => raw,
            (None, _) => self.cursor,
        }
    }
}

pub(crate) fn raw_pointers(frame: &InputFrame) -> BTreeSet<Pointer> {
    frame
        .edges()
        .iter()
        .filter_map(|edge| match edge.kind {
            InputEdgeKind::MouseMotion { pointer, .. } => Some((edge.window, edge.seat, pointer)),
            _ => None,
        })
        .collect()
}

#[cfg(feature = "replay")]
pub(crate) fn event_controls(
    frame: &InputFrame,
    index: usize,
    raw: &BTreeSet<Pointer>,
) -> impl Iterator<Item = (InputSeatId, Control, Vec2)> {
    let edge = &frame.edges()[index];
    let sample = if frame.is_consumed(index) {
        None
    } else {
        match edge.kind {
            InputEdgeKind::MouseMotion { pointer, delta } => Some((pointer, delta, true)),
            InputEdgeKind::PointerMoved { pointer, .. }
                if !raw.contains(&(edge.window, edge.seat, pointer)) =>
            {
                Some((pointer, frame.pointer_delta(index), true))
            }
            InputEdgeKind::Wheel {
                pointer,
                delta,
                phase,
                ..
            } if phase != TouchPhase::Cancelled => Some((pointer, delta, false)),
            _ => None,
        }
    };
    sample
        .into_iter()
        .flat_map(move |(pointer, delta, motion)| {
            [MouseAxis::X, MouseAxis::Y]
                .into_iter()
                .filter_map(move |axis| {
                    (delta != Vec2::ZERO && delta.is_finite()).then_some((
                        edge.seat,
                        Control {
                            window: edge.window,
                            device: Device::Pointer(pointer),
                            binding: if motion {
                                InputBinding::MouseMotionAxis(axis)
                            } else {
                                InputBinding::MouseWheelAxis(axis)
                            },
                        },
                        delta,
                    ))
                })
        })
}

/// Returns a candidate for a capture without introducing a held input sample.
pub(crate) fn capture_binding(
    frame: &InputFrame,
    index: usize,
    raw: &BTreeSet<Pointer>,
) -> Option<InputBinding> {
    let edge = &frame.edges()[index];
    let (delta, motion) = match edge.kind {
        InputEdgeKind::MouseMotion { delta, .. } => (delta, true),
        InputEdgeKind::PointerMoved { pointer, .. }
            if !raw.contains(&(edge.window, edge.seat, pointer)) =>
        {
            (frame.pointer_delta(index), true)
        }
        InputEdgeKind::Wheel { delta, phase, .. } if phase != TouchPhase::Cancelled => {
            (delta, false)
        }
        _ => return None,
    };
    let axis = if delta.x.abs() >= delta.y.abs() {
        MouseAxis::X
    } else {
        MouseAxis::Y
    };
    let magnitude = axis.component(delta).abs();
    if !magnitude.is_finite() || magnitude == 0.0 || (motion && magnitude < 1.0) {
        return None;
    }
    Some(if motion {
        InputBinding::MouseMotionAxis(axis)
    } else {
        InputBinding::MouseWheelAxis(axis)
    })
}
