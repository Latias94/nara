use nara_core::Vec2;
use nara_ecs::World;
use nara_input::{
    ButtonTransitionPhase::{Pressed, Released},
    InputEdgeKind, MouseButton,
};

use crate::{
    kernel::{UiFrame, UiHitRegion, UiPoint, UiRect},
    runtime::UiSurfaceSlot,
    widgets::{OPTION_ARROW_WIDTH, UiFocusMode, UiSlider, unit_interval},
};

use super::{
    Route, SurfaceInteraction, UiActivationSource, UiTarget, UiTargetKind, accepted_target,
    live_target,
    scroll::{self, ScrollbarAxis},
};

#[derive(Debug, PartialEq)]
pub(super) struct UiPress {
    target: UiTarget,
    hit: UiHitRegion,
    option_forward: Option<bool>,
}

pub(super) struct PointerCapture {
    pub(super) target: UiTarget,
    kind: Drag,
}

#[derive(Clone, Copy)]
enum Drag {
    Slider {
        rect: UiRect,
    },
    Scrollbar {
        axis: ScrollbarAxis,
        grip_fraction: f32,
    },
}

impl SurfaceInteraction {
    // Keep the matching release when presentation changes cancel a click or drag.
    pub(super) fn pair_pointer_release(
        &mut self,
        slot: UiSurfaceSlot,
        kind: &InputEdgeKind,
        handled: bool,
    ) -> bool {
        if let InputEdgeKind::PointerButton {
            pointer,
            button: MouseButton::Left,
            phase,
            ..
        } = *kind
            && pointer == slot.endpoint().pointer()
        {
            match phase {
                Pressed => self.owns_left_press = handled,
                Released => return std::mem::take(&mut self.owns_left_press) || handled,
            }
        }
        handled
    }

    pub(crate) fn pressed_target(&self) -> Option<&UiTarget> {
        self.pressed.as_ref().map(|press| &press.target)
    }

    pub(super) fn validate_pointer(&mut self, world: &World, frame: &UiFrame) {
        if self.pressed.as_ref().is_some_and(|press| {
            !live_target(world, frame, &press.target) || !frame.hit_regions().contains(&press.hit)
        }) {
            self.pressed = None;
        }
        if self.capture.as_ref().is_some_and(|capture| {
            !live_target(world, frame, &capture.target)
                || match capture.kind {
                    Drag::Slider { .. } => !frame
                        .hit_regions()
                        .iter()
                        .any(|hit| hit.enabled() && hit.key() == &capture.target.key),
                    Drag::Scrollbar { axis, .. } => {
                        scroll::scrollbar(world, frame, &capture.target, axis).is_none()
                    }
                }
        }) {
            self.capture = None;
            self.hovered = None;
        }
    }

    pub(super) fn route_pointer(
        &mut self,
        route: &mut Route<'_, '_>,
        slot: UiSurfaceSlot,
        kind: &InputEdgeKind,
    ) -> bool {
        let primary = slot.endpoint().pointer();
        let transform = route.frame.environment().content_transform();
        let authored = |position: Vec2| {
            transform.platform_logical_to_authored(UiPoint::new(position.x, position.y))
        };
        let unclipped = |position: Vec2| {
            let physical = position * transform.platform_scale_factor();
            let point =
                transform.physical_to_authored_unclipped(UiPoint::new(physical.x, physical.y));
            point.is_finite().then_some(point)
        };

        match *kind {
            InputEdgeKind::PointerMoved {
                pointer,
                position: logical,
            } if pointer == primary => {
                self.use_pointer(route, authored(logical));
                if let Some(capture) = &self.capture {
                    if let Some(point) = unclipped(logical) {
                        capture.update(route, point);
                    }
                    return true;
                }
                false
            }
            InputEdgeKind::PointerButton {
                pointer,
                button: MouseButton::Left,
                phase,
                position,
            } if pointer == primary => {
                let point = position.and_then(authored);
                match phase {
                    Pressed => {
                        self.use_pointer(route, point);
                        self.pointer_down(route, kind, point)
                    }
                    Released => {
                        let handled = self.pointer_up(route, point, position.and_then(unclipped));
                        if handled || position.is_some() {
                            self.use_pointer(route, point);
                        }
                        handled
                    }
                }
            }
            InputEdgeKind::PointerButton {
                pointer,
                phase: Pressed,
                position,
                ..
            } if pointer == primary => {
                self.use_pointer(route, position.and_then(authored));
                false
            }
            InputEdgeKind::Wheel {
                pointer,
                delta,
                unit,
                position,
                ..
            } if pointer == primary => {
                let point = match position {
                    Some(position) => authored(position),
                    None => self.pointer,
                };
                let Some((_, target)) =
                    point.and_then(|point| first_hit(route.world, route.frame, point))
                else {
                    return false;
                };
                if scroll::wheel(route.world, route.frame, &target, delta, unit) {
                    self.use_pointer(route, point);
                    self.pending_focus = None;
                    true
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn use_pointer(&mut self, route: &mut Route<'_, '_>, position: Option<UiPoint>) {
        self.mode = UiFocusMode::Pointer;
        self.stick.disarm();
        self.adjusting = false;
        self.pointer = position;
        self.refresh_hover(route.world, route.frame);
    }

    pub(super) fn refresh_hover(&mut self, world: &mut World, frame: &UiFrame) {
        let hovered = if let Some(capture) = &self.capture {
            Some(capture.target.clone())
        } else {
            self.pointer
                .and_then(|point| hover_target(world, frame, point))
        };
        self.set_hover(world, frame.environment().surface_id(), hovered);
    }

    fn pointer_down(
        &mut self,
        route: &mut Route<'_, '_>,
        edge: &InputEdgeKind,
        point: Option<UiPoint>,
    ) -> bool {
        self.pending_focus = None;
        self.pressed = None;
        self.capture = None;
        let surface_id = route.surface_id();
        let Some((point, hit, target)) = point.and_then(|point| {
            let (hit, target) = first_hit(route.world, route.frame, point)?;
            Some((point, hit, target))
        }) else {
            self.set_focus(route.world, surface_id, None);
            return false;
        };
        if let Some((target, axis, bar)) =
            scroll::thumb_hit(route.world, route.frame, &target, point)
        {
            let thumb = bar.thumb();
            let start = axis.coordinate(thumb.origin());
            let grip_fraction =
                (axis.coordinate(point) - start) / (axis.coordinate(thumb.max()) - start);
            self.capture = Some(PointerCapture {
                target,
                kind: Drag::Scrollbar {
                    axis,
                    grip_fraction,
                },
            });
            return true;
        }
        if target.binding.kind == UiTargetKind::ScrollView {
            self.set_focus(route.world, surface_id, None);
            return false;
        }

        self.set_focus(route.world, surface_id, Some(target.clone()));
        match target.binding.kind {
            UiTargetKind::Slider => {
                let capture = PointerCapture {
                    target,
                    kind: Drag::Slider { rect: hit.rect() },
                };
                route.clicked(capture.target.binding.entity, UiActivationSource::Pointer);
                capture.update(route, point);
                self.capture = Some(capture);
            }
            UiTargetKind::TextInput => {
                self.edit_text(
                    route.world,
                    surface_id,
                    Some(route.frame),
                    edge,
                    Some(point),
                );
                self.pressed = Some(UiPress {
                    target,
                    hit: hit.clone(),
                    option_forward: None,
                });
            }
            _ => {
                let option_forward = if target.binding.kind == UiTargetKind::OptionPicker {
                    option_arrow(hit.rect(), point)
                } else {
                    None
                };
                self.pressed = Some(UiPress {
                    target,
                    hit: hit.clone(),
                    option_forward,
                });
            }
        }
        true
    }

    fn pointer_up(
        &mut self,
        route: &mut Route<'_, '_>,
        point: Option<UiPoint>,
        unclipped: Option<UiPoint>,
    ) -> bool {
        if let Some(capture) = self.capture.take() {
            if let Some(point) = unclipped {
                capture.update(route, point);
            }
            return true;
        }
        let Some(press) = self.pressed.take() else {
            return false;
        };
        if let Some(point) = point
            && let Some((hit, target)) = first_hit(route.world, route.frame, point)
            && hit == &press.hit
            && target == press.target
            && scroll::thumb_hit(route.world, route.frame, &target, point).is_none()
        {
            match target.binding.kind {
                UiTargetKind::OptionPicker => {
                    if let Some(direction) = press
                        .option_forward
                        .filter(|&side| Some(side) == option_arrow(hit.rect(), point))
                    {
                        route.clicked(target.binding.entity, UiActivationSource::Pointer);
                        route.step(&target, direction);
                    }
                }
                UiTargetKind::TextInput => {
                    route.clicked(target.binding.entity, UiActivationSource::Pointer)
                }
                _ => route.activate(&target, UiActivationSource::Pointer),
            }
        }
        true
    }
}

impl PointerCapture {
    fn update(&self, route: &mut Route<'_, '_>, point: UiPoint) {
        let entity = self.target.binding.entity;
        match self.kind {
            Drag::Slider { rect } => {
                let fraction = (point.x() - rect.origin().x()) / rect.size().width();
                if let Some(value) = route
                    .world
                    .get::<UiSlider>(entity)
                    .and_then(|slider| slider.at_fraction(fraction))
                {
                    route.set_slider(entity, value);
                }
            }
            Drag::Scrollbar {
                axis,
                grip_fraction,
            } => {
                scroll::drag(
                    route.world,
                    route.frame,
                    &self.target,
                    axis,
                    grip_fraction,
                    point,
                );
            }
        }
    }
}

pub(super) fn hover_target(world: &World, frame: &UiFrame, point: UiPoint) -> Option<UiTarget> {
    let (_, target) = first_hit(world, frame, point)?;
    if let Some((thumb, _, _)) = scroll::thumb_hit(world, frame, &target, point) {
        Some(thumb)
    } else {
        (target.binding.kind != UiTargetKind::ScrollView).then_some(target)
    }
}

fn first_hit<'a>(
    world: &World,
    frame: &'a UiFrame,
    point: UiPoint,
) -> Option<(&'a UiHitRegion, UiTarget)> {
    frame
        .matching_hit_regions(point)
        .filter(|hit| hit.enabled())
        .find_map(|hit| Some((hit, accepted_target(world, frame, hit.key())?)))
}

fn option_arrow(rect: UiRect, point: UiPoint) -> Option<bool> {
    let position = unit_interval((point.x() - rect.origin().x()) / rect.size().width());
    if position < OPTION_ARROW_WIDTH {
        Some(false)
    } else if position >= 1.0 - OPTION_ARROW_WIDTH {
        Some(true)
    } else {
        None
    }
}
