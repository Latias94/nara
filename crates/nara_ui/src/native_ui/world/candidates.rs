use super::*;

#[derive(Clone, Copy)]
pub(super) struct Candidate {
    order: PanelOrder,
    ray_distance: f32,
    point: Vec2,
}

pub(super) struct Batch<'a, 'w> {
    pub(super) surfaces: &'a mut Surfaces,
    pub(super) output: &'a mut Output<'w>,
    pub(super) pointer: Pointer,
    pub(super) intent: &'a Intent,
    pub(super) accepts: &'a dyn Fn(UiId) -> bool,
}

impl Batch<'_, '_> {
    pub(super) fn captured(
        &mut self,
        route: Route,
        ray: Option<PresentedRay3d>,
        query: Option<(PresentedRay3d, Option<f32>)>,
        screen_claimed: bool,
    ) -> (Option<Route>, bool) {
        let Some(surface) = self.surfaces.get(&route.ui) else {
            return (None, false);
        };
        if self.pointer == Pointer::Mouse
            && let Intent::Down(button) | Intent::Up(button) = self.intent
            && surface
                .document
                .mouse_capture_button()
                .is_some_and(|held| held != *button)
        {
            return (Some(route), false);
        }
        let Some((capture_ray, hit)) = ray.and_then(|ray| {
            Candidate::project(route.ui, surface, ray, false).map(|hit| (ray, hit))
        }) else {
            if matches!(self.intent, Intent::Wheel(..)) {
                return (Some(route), false);
            }
            if ray.is_some() && matches!(self.intent, Intent::Move) {
                return (Some(route), true);
            }
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        };
        // Capture extends across the panel's XY bounds, never past the far plane.
        if !hit.within_depth(capture_ray) {
            exit(self.surfaces, self.output, self.pointer, route);
            return (None, true);
        }
        let mut released_outside = false;
        if matches!(self.intent, Intent::Up(_)) {
            // The capture ray extends beyond its viewport. Only the topmost view can receive a click.
            let in_bounds = Candidate::project(route.ui, surface, capture_ray, true).is_some();
            let in_view = query.is_some_and(|(ray, _)| ray.view == route.view);
            released_outside = !in_view || !in_bounds;
            if (in_bounds && (screen_claimed || !in_view))
                || query.is_some_and(|(ray, occluder)| {
                    (ray.view == route.view && hit.occluded(occluder))
                        || self.surfaces.iter().any(|(&id, surface)| {
                            (self.accepts)(id)
                                && (id != route.ui || ray.view != route.view)
                                && Candidate::visible(id, surface, ray, occluder).is_some_and(
                                    |other| {
                                        ray.view != route.view
                                            || other.order.front_to_back(&hit.order).is_lt()
                                    },
                                )
                        })
                })
            {
                exit(self.surfaces, self.output, self.pointer, route);
                return (None, true);
            }
        }
        let next = self.dispatch(route.ui, capture_ray, hit.point, Some(route));
        (
            next.filter(|next| !self.touch_ended() && (next.captured || !released_outside)),
            true,
        )
    }

    pub(super) fn hover(
        &mut self,
        old: Option<Route>,
        query: Option<(PresentedRay3d, Option<f32>)>,
        candidates: &mut Vec<Candidate>,
    ) -> (Option<Route>, bool) {
        if let Some((ray, occluder)) = query {
            candidates.clear();
            candidates.extend(
                self.surfaces
                    .iter()
                    .filter(|(ui, _)| (self.accepts)(**ui))
                    .filter_map(|(&ui, surface)| Candidate::visible(ui, surface, ray, occluder)),
            );
            candidates.sort_unstable_by(|lhs, rhs| lhs.order.front_to_back(&rhs.order));
            for &candidate in candidates.iter() {
                let ui = candidate.order.ui;
                let previous = old.filter(|old| old.ui == ui && old.view == ray.view);
                if let Some(route) = self.dispatch(ui, ray, candidate.point, previous) {
                    if let Some(old) = old.filter(|old| old.ui != route.ui) {
                        exit(self.surfaces, self.output, self.pointer, old);
                    }
                    return ((!self.touch_ended()).then_some(route), true);
                }
            }
        }
        if let Some(old) = old {
            exit(self.surfaces, self.output, self.pointer, old);
        }
        (None, false)
    }

    fn dispatch(
        &mut self,
        ui: UiId,
        ray: PresentedRay3d,
        point: Vec2,
        previous: Option<Route>,
    ) -> Option<Route> {
        let surface = self.surfaces.get_mut(&ui)?;
        keyboard::restore_window_focus(self.output, ui, surface);
        let id = self.pointer.id();
        let from = previous.map_or(point, |route| route.point);
        if matches!(self.intent, Intent::Move) && !(point - from).is_finite() {
            return previous;
        }
        let binding_generation = surface.binding_generation;
        let response = self.output.dispatch(
            ui,
            &mut surface.document,
            binding_generation,
            self.intent.event(id, point, from),
            None,
        );
        let captured = surface.document.captures_pointer(id);
        if !captured && !response.consumed {
            if previous.is_none_or(|route| !route.captured) {
                self.output.dispatch(
                    ui,
                    &mut surface.document,
                    binding_generation,
                    InputEvent::PointerLeave { id },
                    None,
                );
            }
            return None;
        }
        Some(Route {
            ui,
            view: ray.view,
            source_generation: ray.presentation.source_generation,
            point,
            captured,
        })
    }

    fn touch_ended(&self) -> bool {
        matches!(
            (self.pointer, self.intent),
            (Pointer::Touch(_), Intent::Up(_))
        )
    }
}

impl Candidate {
    fn project(ui: UiId, surface: &Surface, ray: PresentedRay3d, clipped: bool) -> Option<Self> {
        let presented = surface.world_presentation(ray.target, ray.view, ray.presentation)?;
        let mode = presented.mode;
        let UiSurfaceMode::WorldSpace3d { depth_test, .. } = mode else {
            return None;
        };
        let hit = mode.project_world_ray(ray.ray, clipped)?;
        let candidate = Self {
            ray_distance: hit.distance,
            order: PanelOrder {
                ui,
                depth_test,
                distance: if depth_test {
                    f64::from(hit.distance)
                } else {
                    presented.painter_depth
                },
            },
            point: Vec2::new(hit.x, hit.y),
        };
        (!clipped || candidate.within_depth(ray)).then_some(candidate)
    }

    fn within_depth(self, ray: PresentedRay3d) -> bool {
        self.ray_distance.is_finite()
            && self.ray_distance >= 0.
            && ray.far_distance.is_none_or(|far| self.ray_distance <= far)
    }

    fn visible(
        ui: UiId,
        surface: &Surface,
        ray: PresentedRay3d,
        occluder: Option<f32>,
    ) -> Option<Self> {
        Self::project(ui, surface, ray, true).filter(|hit| !hit.occluded(occluder))
    }

    fn occluded(self, occluder: Option<f32>) -> bool {
        let distance = f64::from(self.ray_distance);
        let tolerance = f64::from(8.0 * f32::EPSILON) * distance.max(1.0);
        self.order.depth_test && occluder.is_some_and(|t| distance + tolerance >= f64::from(t))
    }
}
