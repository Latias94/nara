use nara_core::Vec2;
use nara_ecs::{Entity, World};
use nara_input::MouseWheelUnit;

use crate::{
    kernel::{UiFocusFact, UiFrame, UiKey, UiPoint, UiScrollFact, UiScrollbarFact},
    widgets::{UiScrollAxis, UiScrollView},
};

use super::{UiTarget, UiTargetKind, accepted_target, layout};

#[derive(Debug, Clone, Copy)]
pub(super) enum ScrollbarAxis {
    Horizontal,
    Vertical,
}

impl ScrollbarAxis {
    fn index(self) -> usize {
        usize::from(matches!(self, Self::Vertical))
    }

    fn allowed(self, view: UiScrollView) -> bool {
        view.show_scrollbar
            && match self {
                Self::Horizontal => view.axis.horizontal(),
                Self::Vertical => view.axis.vertical(),
            }
    }

    fn bar(self, fact: &UiScrollFact) -> Option<UiScrollbarFact> {
        match self {
            Self::Horizontal => fact.horizontal(),
            Self::Vertical => fact.vertical(),
        }
    }

    pub(super) fn coordinate(self, point: UiPoint) -> f32 {
        match self {
            Self::Horizontal => point.x(),
            Self::Vertical => point.y(),
        }
    }
}

pub(super) fn scrollbar(
    world: &World,
    frame: &UiFrame,
    target: &UiTarget,
    axis: ScrollbarAxis,
) -> Option<UiScrollbarFact> {
    let view = *world.get::<UiScrollView>(target.binding.entity)?;
    if !axis.allowed(view) {
        return None;
    }
    let fact = layout(frame, &target.key)?.scroll()?;
    let bar = axis.bar(fact)?;
    bar.thumb().intersect(fact.viewport())?;
    Some(bar)
}

pub(super) fn thumb_hit(
    world: &World,
    frame: &UiFrame,
    origin: &UiTarget,
    point: UiPoint,
) -> Option<(UiTarget, ScrollbarAxis, UiScrollbarFact)> {
    scroll_chain(frame, origin)
        .filter_map(|key| {
            let fact = layout(frame, key)?.scroll()?;
            if !fact.viewport().contains(point) {
                return None;
            }
            let target = accepted_target(world, frame, key)?;
            [ScrollbarAxis::Vertical, ScrollbarAxis::Horizontal]
                .into_iter()
                .find_map(|axis| {
                    let bar = scrollbar(world, frame, &target, axis)?;
                    bar.thumb()
                        .contains(point)
                        .then(|| (target.clone(), axis, bar))
                })
        })
        .last()
}

pub(super) fn drag(
    world: &mut World,
    frame: &UiFrame,
    target: &UiTarget,
    axis: ScrollbarAxis,
    grip_fraction: f32,
    position: UiPoint,
) {
    let Some(bar) = scrollbar(world, frame, target, axis) else {
        return;
    };
    let Some(fact) = layout(frame, &target.key).and_then(|layout| layout.scroll()) else {
        return;
    };
    let track = bar.track();
    let thumb = bar.thumb();
    let thumb_extent = axis.coordinate(thumb.max()) - axis.coordinate(thumb.origin());
    let travel = axis.coordinate(track.max()) - axis.coordinate(track.origin()) - thumb_extent;
    if travel <= 0.0 {
        return;
    }
    let fraction = (axis.coordinate(position)
        - axis.coordinate(track.origin())
        - thumb_extent * grip_fraction)
        / travel;
    let index = axis.index();
    let Some((current, max)) = offsets(world, target.binding.entity, fact) else {
        return;
    };
    let mut offset = current;
    offset[index] = fraction.clamp(0.0, 1.0) * max[index];
    write_offset(world, target.binding.entity, offset);
}

pub(super) fn wheel(
    world: &mut World,
    frame: &UiFrame,
    origin: &UiTarget,
    delta: Vec2,
    unit: MouseWheelUnit,
) -> bool {
    for key in scroll_chain(frame, origin) {
        let Some(target) = accepted_target(world, frame, key) else {
            continue;
        };
        let Some(fact) = layout(frame, key).and_then(|layout| layout.scroll()) else {
            continue;
        };
        let entity = target.binding.entity;
        let Some(view) = world.get::<UiScrollView>(entity) else {
            continue;
        };
        let factor = match unit {
            MouseWheelUnit::Lines if view.wheel_step.is_finite() && view.wheel_step > 0.0 => {
                view.wheel_step
            }
            MouseWheelUnit::Lines => continue,
            MouseWheelUnit::Pixels => {
                let transform = frame.environment().content_transform();
                transform.platform_scale_factor() / transform.content_scale_factor()
            }
        };
        let delta = if view.axis == UiScrollAxis::Horizontal && delta.x == 0.0 {
            Vec2::new(delta.y, 0.0)
        } else {
            delta
        };
        let Some((current, max)) = offsets(world, entity, fact) else {
            continue;
        };
        let next = (current - delta * factor).clamp(Vec2::ZERO, max);
        if next != current {
            write_offset(world, entity, next);
            return true;
        }
    }
    false
}

/// Requests an offset from the accepted allocation. The caller keeps confirmation gated until a
/// later presentation shows the target.
pub(super) fn reveal(world: &mut World, frame: &UiFrame, target: &UiFocusFact) -> bool {
    let Some(key) = target.scroll_parent() else {
        return false;
    };
    let Some(view) = accepted_target(world, frame, key) else {
        return false;
    };
    let Some(fact) = layout(frame, key).and_then(|layout| layout.scroll()) else {
        return false;
    };
    let entity = view.binding.entity;
    let Some((mut offset, max)) = offsets(world, entity, fact) else {
        return false;
    };
    let viewport = fact.viewport();
    let rect = target.rect();
    let rect_min = rect.origin();
    let rect_max = rect.max();
    let viewport_min = viewport.origin();
    let viewport_max = viewport.max();
    let correction = |start: f32, end: f32, low: f32, high: f32| {
        if end - start <= high - low {
            if start < low {
                start - low
            } else {
                (end - high).max(0.0)
            }
        } else if end <= low {
            end - high
        } else if start >= high {
            start - low
        } else {
            0.0
        }
    };
    let delta = Vec2::new(
        correction(
            rect_min.x(),
            rect_max.x(),
            viewport_min.x(),
            viewport_max.x(),
        ),
        correction(
            rect_min.y(),
            rect_max.y(),
            viewport_min.y(),
            viewport_max.y(),
        ),
    );
    let applied = Vec2::from_array(fact.offset());
    let requested = (applied + delta).clamp(Vec2::ZERO, max);
    let mut can_reveal = false;
    for axis in 0..2 {
        if requested[axis] != applied[axis] {
            offset[axis] = requested[axis];
            can_reveal = true;
        }
    }
    if can_reveal {
        write_offset(world, entity, offset);
    }
    can_reveal
}

fn scroll_chain<'a>(frame: &'a UiFrame, origin: &'a UiTarget) -> impl Iterator<Item = &'a UiKey> {
    let parent = move |key: &UiKey| frame.bindings.as_ref()?.scroll_parent(key);
    let first = if origin.binding.kind == UiTargetKind::ScrollView {
        Some(&origin.key)
    } else {
        parent(&origin.key)
    };
    std::iter::successors(first, move |key| parent(key))
}

fn offsets(world: &World, entity: Entity, fact: &UiScrollFact) -> Option<(Vec2, Vec2)> {
    let view = world.get::<UiScrollView>(entity)?;
    let [x, y] = fact.max_offset();
    let max = Vec2::new(
        if view.axis.horizontal() { x } else { 0.0 },
        if view.axis.vertical() { y } else { 0.0 },
    );
    let requested = Vec2::from_array(
        view.offset
            .to_array()
            .map(|value| if value.is_finite() { value } else { 0.0 }),
    );
    Some((requested.clamp(Vec2::ZERO, max), max))
}

fn write_offset(world: &mut World, entity: Entity, offset: Vec2) {
    if let Some(mut view) = world
        .get_mut::<UiScrollView>(entity)
        .filter(|view| view.offset != offset)
    {
        view.offset = offset;
    }
}
