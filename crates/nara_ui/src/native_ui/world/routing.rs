use super::*;

pub(in crate::native_ui) fn route_world_ui(
    ui: NonSend<Ui>,
    mut settings: RoutingSettings<'_>,
    mut input: ResMut<InputFrame>,
    mut routes: ResMut<WorldUiRoutes>,
    mut windows: Query<(
        &Window,
        &mut WindowCursorHint,
        &mut WindowImeState,
        &mut WindowImeClient,
    )>,
    mut projection: Projection<'_, '_>,
    mut output: Output,
) {
    if input.is_resolved() {
        return;
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    let WorldUiRoutes {
        seats: old_seats,
        active,
        stale,
        retired,
        dirty_cursors,
        navigation,
        ime_windows,
        window_focus,
    } = &mut *routes;
    let controls = &mut settings.controls;
    let seats = &settings.seats;
    let single = if seats.multiple.seats.is_none() {
        seats.single.0
    } else {
        InputSeatId::PRIMARY
    };
    let seat_changed = old_seats.0 != single || old_seats.1 != *seats.multiple;
    if seat_changed {
        *old_seats = (single, seats.multiple.clone());
        navigation.clear();
        blur_presented(&mut surfaces, &mut output, None);
    }
    navigation.retain(|&(_, seat), route| {
        route.begin_batch(settings.maps.evaluator().revision(seat));
        !settings.capture.is_active(seat)
    });
    stale.retain(|window, stamp| projection.pointer.presentation_stamp(*window) == Some(*stamp));
    active.retain(|&(window, _, pointer), route| {
        let valid = !seat_changed
            && projection.pointer.is_3d_view_presented(window, route.view)
            && projection
                .pointer
                .presentation_stamp(window)
                .is_some_and(|stamp| {
                    stamp.source_generation == route.source_generation
                        && surfaces.get(&route.ui).is_some_and(|surface| {
                            surface
                                .world_presentation(RenderTarget::Window(window), route.view, stamp)
                                .is_some()
                        })
                });
        if !valid {
            if !seat_changed {
                exit(&mut surfaces, &mut output, pointer, *route);
            }
            if pointer == Pointer::Mouse {
                dirty_cursors.insert(window);
            }
        }
        valid
    });
    let RouteScratch {
        seen_windows,
        candidates,
        keyboard_targets,
    } = &mut *projection.scratch;
    seen_windows.clear();
    for (window, ..) in &windows {
        seen_windows.insert(window.id);
        let native = window.focused;
        if retired.contains(&window.id)
            && !stale.contains_key(&window.id)
            && (projection.pointer.presentation_stamp(window.id).is_some()
                || surfaces.values().any(|s| {
                    s.screen_owner == Some(window.id)
                        && s.routing.endpoint_available()
                        && s.presented.is_some()
                }))
        {
            retired.remove(&window.id);
            window_focus.insert(window.id, (native, native));
        }
        window_focus
            .entry(window.id)
            .and_modify(|(effective, last_native)| {
                if *last_native != native {
                    *effective = native;
                    *last_native = native;
                }
            })
            .or_insert((native, native));
    }
    retired.retain(|id| seen_windows.contains(id));
    window_focus.retain(|id, _| seen_windows.contains(id));
    for index in 0..input.edges().len() {
        use nara_input::{TouchKey, TouchOwner, UiRouteToken};
        let edge = &input.edges()[index];
        let touch = TouchKey::from_edge(edge);
        let owner = touch.and_then(|key| controls.owner(key));
        let mut target = if let Some(TouchOwner::ScreenUi(token)) = owner {
            Some(token)
        } else {
            None
        };
        let offer_screen = touch.is_none()
            || target.is_some()
            || (owner.is_none()
                && matches!(
                    edge.kind,
                    InputEdgeKind::Touch {
                        phase: TouchPhase::Started,
                        ..
                    }
                ));
        let screen_continues = if offer_screen && index >= projection.screen.deferred_from {
            projection
                .screen
                .route_edge(&mut surfaces, &mut input, &mut output, index, &mut target)
        } else {
            projection
                .screen
                .continuations
                .binary_search(&index)
                .is_ok()
        };
        if !controls.after_screen(&mut input, index, &settings.maps, target) {
            continue;
        }
        if screen_continues {
            input.consume_by(index, nara_input::InputConsumptionOwner::Ui);
        }
        let edge = &input.edges()[index];
        let window = WindowId::new(edge.window.get());
        if let InputEdgeKind::Window(event) = edge.kind {
            if crate::input_route::retired_before_receipt(
                edge,
                projection
                    .handles
                    .as_ref()
                    .and_then(|h| h.current_presentation(window)),
            ) {
                active.retain(|&(owner, _, _), _| owner != window);
                navigation.retain(|&(owner, _), _| owner != window);
                dirty_cursors.insert(window);
                blur_presented(&mut surfaces, &mut output, Some(window));
                continue;
            }
            if event == InputWindowEvent::ApplicationSuspended {
                for (&id, (effective, _)) in window_focus.iter_mut() {
                    retired.insert(id);
                    *effective = false;
                    if let Some(stamp) = projection.pointer.presentation_stamp(id) {
                        stale.insert(id, stamp);
                    }
                    dirty_cursors.insert(id);
                }
                active.clear();
                navigation.clear();
                blur_presented(&mut surfaces, &mut output, None);
                continue;
            }
            if let InputWindowEvent::Focused(focused) = event {
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                window_focus
                    .entry(window)
                    .and_modify(|(effective, _)| *effective = focused)
                    .or_insert((focused, native));
            } else if let Some(stamp) = projection.pointer.presentation_stamp(window) {
                stale.insert(window, stamp);
            }
            if !matches!(event, InputWindowEvent::Focused(true)) {
                for surface in surfaces.values_mut().filter(|s| {
                    s.routes_world_window(window) || s.presented.is_some_and(|p| p.window == window)
                }) {
                    let presentation = &mut surface.document.inner.observation.presentation;
                    presentation.geometry_valid = false;
                    if let InputWindowEvent::ViewportMetricsChanged {
                        geometry_revision, ..
                    } = event
                    {
                        presentation.geometry_revision = geometry_revision;
                    }
                }
            }
            let lost = matches!(
                event,
                InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired
            );
            if lost {
                if event == InputWindowEvent::SurfaceRetired {
                    retired.insert(window);
                }
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                window_focus
                    .entry(window)
                    .and_modify(|(effective, _)| *effective = false)
                    .or_insert((false, native));
                navigation.retain(|&(owner, _), _| owner != window);
                blur_presented(&mut surfaces, &mut output, Some(window));
            }
            if event != InputWindowEvent::Focused(true) {
                if active
                    .keys()
                    .any(|&(owner, _, pointer)| owner == window && pointer == Pointer::Mouse)
                {
                    dirty_cursors.insert(window);
                }
                active.retain(|&(tracked_window, _, pointer), route| {
                    if tracked_window != window {
                        return true;
                    }
                    if !lost {
                        exit(&mut surfaces, &mut output, pointer, *route);
                    }
                    false
                });
            }
            continue;
        }
        let seat = edge.seat;
        if !seats.contains(seat) {
            controls.after_world(&mut input, index, None);
            continue;
        }
        let focused = !retired.contains(&window)
            && window_focus
                .entry(window)
                .or_insert_with(|| {
                    let native = windows
                        .iter()
                        .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                    (native, native)
                })
                .0;
        let world_stamp = projection
            .pointer
            .presentation_stamp(window)
            .filter(|_| !stale.contains_key(&window));
        let claimed = input.is_consumed(index);
        if navigation_edge(&edge.kind) {
            if focused {
                let route = navigation
                    .entry((window, seat))
                    .or_insert_with(|| NavigationRoute::new(window, seat));
                route.sync_revision(settings.maps.evaluator().revision(seat));
                let keyboard =
                    KeyboardBatch::new(window, seat, world_stamp, seats, &projection.screen.order);
                let gamepad = matches!(edge.kind, InputEdgeKind::Gamepad { .. });
                keyboard.find_targets(&surfaces, gamepad, keyboard_targets);
                if matches!(
                    edge.kind,
                    InputEdgeKind::Ime(_) | InputEdgeKind::Text(_) | InputEdgeKind::Key { .. }
                ) && !gamepad
                    && !keyboard_targets
                        .iter()
                        .any(|id| surfaces.get(id).is_some_and(Surface::has_interactive_modal))
                    && let Some((_, _, _, client)) = windows.iter().find(|(w, ..)| w.id == window)
                    && let Some((&id, _)) = surfaces.iter().find(|(id, s)| {
                        seats.pointer_seat(**id) == Some(seat)
                            && s.owns_world_ime(window, *client)
                            && world_stamp.is_none_or(|stamp| {
                                s.world_focus_presentation(window, stamp).is_none()
                            })
                    })
                {
                    keyboard_targets.clear();
                    keyboard_targets.push(id);
                }
                if let Some(menus) = &settings.menus {
                    keyboard_targets.retain(|id| menus.admits(window, seat, *id, true));
                }
                let editing = !gamepad
                    && matches!(edge.kind, InputEdgeKind::Key { .. })
                    && keyboard_targets.iter().any(|id| {
                        surfaces
                            .get_mut(id)
                            .is_some_and(|s| s.document.ime_query().is_some())
                    });
                let mut world_owner = false;
                if route.route_edge(
                    crate::input_route::NavigationInput {
                        edge,
                        consumed: claimed,
                        sample: input.navigation_sample(index),
                        editing,
                        now: settings.time.elapsed,
                        settings: *settings.repeat,
                    },
                    |event, gamepad| {
                        let result = keyboard.dispatch(
                            &mut surfaces,
                            &mut output,
                            keyboard_targets,
                            event,
                            gamepad,
                        );
                        world_owner = result
                            .1
                            .is_some_and(|id| !projection.screen.order.contains(&id));
                        result
                    },
                ) {
                    input.consume_by(
                        index,
                        if world_owner {
                            nara_input::InputConsumptionOwner::WorldUi
                        } else {
                            nara_input::InputConsumptionOwner::Ui
                        },
                    );
                }
            }
            continue;
        }
        let keys = navigation
            .get(&(window, seat))
            .map_or_else(Modifiers::default, NavigationRoute::modifiers);
        let Some((pointer, intent, position)) = pointer_intent(&edge.kind, keys) else {
            continue;
        };
        let key = (window, seat, pointer);
        let old = active.remove(&key).filter(|route| {
            settings
                .menus
                .as_ref()
                .is_none_or(|m| m.admits(window, seat, route.ui, false))
        });
        let available = focused && world_stamp.is_some() && !matches!(intent, Intent::Cancel);
        let captured = old.filter(|route| {
            route.captured
                || matches!(owner,Some(TouchOwner::WorldUi(token)) if token.0==route.ui.raw())
        });
        let continues = captured.is_some() && screen_continues;
        // UI layout already applies safe-area padding. Only clip fresh world hits to
        // the host's usable region, in unmodified window logical coordinates.
        let position = position.filter(|p| {
            available
                && (!claimed || continues)
                && (captured.is_some()
                    || settings
                        .metrics
                        .as_ref()
                        .and_then(|m| m.get(window))
                        .is_none_or(|m| {
                            m.usable_region(Default::default())
                                .contains([p.x as f64, p.y as f64])
                        }))
        });
        let query = position
            .and_then(|position| match &projection.queries {
                Some(queries) => queries
                    .get(index)
                    .map(|(ray, _)| (ray, queries.occluder_distance(index))),
                None => projection
                    .pointer
                    .topmost_ray_3d(window, position)
                    .map(|ray| (ray, None)),
            })
            .filter(|(ray, _)| {
                ray.window == window
                    && ray.target == RenderTarget::Window(window)
                    && world_stamp == Some(ray.presentation)
                    && projection.pointer.is_3d_view_presented(window, ray.view)
            });
        let mut batch = Batch {
            surfaces: &mut surfaces,
            output: &mut output,
            pointer,
            intent: &intent,
            accepts: &|ui| {
                seats.pointer_seat(ui) == Some(seat)
                    && settings
                        .menus
                        .as_ref()
                        .is_none_or(|m| m.admits(window, seat, ui, false))
                    && !matches!(owner,Some(TouchOwner::WorldUi(token)) if token.0!=ui.raw())
            },
        };
        let (next, consumed) = if !available {
            if let Some(route) = old {
                exit(batch.surfaces, batch.output, pointer, route);
            }
            (None, false)
        } else if let Some(route) = captured {
            let ray = position.and_then(|position| {
                projection
                    .pointer
                    .captured_ray_3d(window, route.view, position)
            });
            batch.captured(route, ray, query, continues)
        } else {
            batch.hover(old, query, candidates)
        };
        if available
            && (claimed || position.is_some())
            && matches!(intent, Intent::Down(PointerButton::Primary))
        {
            // A HUD claim or a press passed on to the scene has no world document owner.
            let owner = next.filter(|_| consumed);
            for (&id, surface) in surfaces.iter_mut() {
                if seats.pointer_seat(id) != Some(seat) {
                    continue;
                }
                if let Some(route) = owner.filter(|route| route.ui == id) {
                    surface.world_focus = surface
                        .document
                        .tree()
                        .focused()
                        .map(|_| (window, route.view));
                } else if surface.routes_world_window(window)
                    || owner.is_some()
                        && surface
                            .route_owner
                            .is_some_and(|(owner, _)| owner == window)
                {
                    surface.world_focus = None;
                    surface.document.set_focus(None);
                    surface.document.clear_seat_focus(SeatId(seat.get()));
                    output.drain(id, &mut surface.document, surface.binding_generation, None);
                }
            }
        }
        if let Some(next) = next {
            active.insert(key, next);
        }
        if touch.is_some() {
            controls.after_world(
                &mut input,
                index,
                next.filter(|_| consumed).map(|r| UiRouteToken(r.ui.raw())),
            );
        }
        if consumed {
            input.consume_by(index, nara_input::InputConsumptionOwner::WorldUi);
        }
        if pointer == Pointer::Mouse && (old.is_some() || next.is_some()) {
            dirty_cursors.insert(window);
        }
    }
    navigation.retain(|&(window, seat), route| {
        if !window_focus
            .entry(window)
            .or_insert_with(|| {
                let native = windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused);
                (native, native)
            })
            .0
        {
            return false;
        }
        let world_stamp = projection
            .pointer
            .presentation_stamp(window)
            .filter(|_| !stale.contains_key(&window));
        let keyboard =
            KeyboardBatch::new(window, seat, world_stamp, seats, &projection.screen.order);
        let mut target_for_polarity: [Option<Option<UiId>>; 2] = [None, None];
        route.repeat(
            settings.time.elapsed,
            *settings.repeat,
            |owner, is_gamepad, event| {
                let slot = usize::from(is_gamepad);
                let target = *target_for_polarity[slot].get_or_insert_with(|| {
                    keyboard.find_targets(&surfaces, is_gamepad, keyboard_targets);
                    if let Some(menus) = &settings.menus {
                        keyboard_targets.retain(|id| menus.admits(window, seat, *id, true));
                    }
                    keyboard_targets.first().copied()
                });
                if target != Some(owner) {
                    return false;
                }
                if let Some((event, gamepad)) = event {
                    keyboard.dispatch(&mut surfaces, &mut output, &[owner], event, gamepad);
                    target_for_polarity = [None, None];
                }
                true
            },
        );
        true
    });

    let mut state = UiPointerState::default();
    let mut detached = ui.detached_routes.borrow_mut();
    ui.surfaces.drain_retired_routes(&mut detached);
    for (window, mut hint, mut ime, mut client) in &mut windows {
        let window_id = window.id;
        let focused = !retired.contains(&window_id)
            && window_focus
                .get(&window_id)
                .map_or(window.focused, |&(effective, _)| effective);
        let world_stamp = projection
            .pointer
            .presentation_stamp(window_id)
            .filter(|_| !stale.contains_key(&window_id));
        let mut screen_cursor = None;
        let mut has_screen_route = false;
        let cursor_invalidated =
            detached.contains(&window_id) || dirty_cursors.contains(&window_id);
        for &id in &projection.screen.order {
            let Some(surface) = surfaces.get_mut(&id).filter(|surface| {
                surface
                    .route_owner
                    .is_some_and(|(owner, _)| owner == window_id)
            }) else {
                continue;
            };
            has_screen_route = true;
            let mouse_updated = surface.routing.take_cursor().is_some();
            if focused {
                let hovered = surface.routing.hovered(&surface.document);
                let capturing = surface.routing.capturing(&surface.document);
                let pointer_seat = seats.pointer_seat(id).unwrap_or(InputSeatId::PRIMARY);
                if hovered {
                    state.hovered.get_or_insert(id);
                }
                state.pointer_capture |= capturing;
                if hovered || capturing {
                    let seat_state = state.seat_mut(window_id, pointer_seat);
                    if hovered {
                        seat_state.hovered.get_or_insert(id);
                    }
                    seat_state.pointer_capture |= capturing;
                }
                let cursor = if mouse_updated {
                    surface.routing.cursor()
                } else {
                    cursor_hint(surface.document.tree().cursor_icon(PointerId::Mouse))
                };
                if cursor != WindowCursorHint::Inherit {
                    screen_cursor.get_or_insert(cursor);
                }
                record_keyboard_state(&mut state, window_id, id, surface, seats);
            }
        }
        let world_mouse = active.iter().find_map(|(&(owner, _, pointer), route)| {
            if !focused || owner != window_id || pointer != Pointer::Mouse {
                return None;
            }
            let tree = surfaces.get(&route.ui)?.document.tree();
            let cursor = cursor_hint(tree.cursor_icon(PointerId::Mouse));
            Some((route.captured, cursor))
        });
        for (&(_, seat, _), route) in active
            .iter()
            .filter(|((owner, ..), _)| focused && *owner == window_id)
        {
            if let Some(surface) = surfaces.get(&route.ui) {
                let hovered = surface
                    .document
                    .tree()
                    .hit_test(surface.document.root(), route.point.to_array())
                    .is_some();
                if hovered {
                    state.hovered.get_or_insert(route.ui);
                }
                state.pointer_capture |= route.captured;
                if hovered || route.captured {
                    let seat_state = state.seat_mut(window_id, seat);
                    if hovered {
                        seat_state.hovered.get_or_insert(route.ui);
                    }
                    seat_state.pointer_capture |= route.captured;
                }
            }
        }
        if focused && let Some(stamp) = world_stamp {
            for (&id, surface) in surfaces
                .iter()
                .rev()
                .filter(|(_, surface)| surface.world_focus_presentation(window_id, stamp).is_some())
            {
                record_keyboard_state(&mut state, window_id, id, surface, seats);
            }
        }
        if focused
            && let Some((&id, surface)) = surfaces.iter().find(|(_, s)| {
                s.owns_world_ime(window_id, *client)
                    && world_stamp
                        .is_none_or(|stamp| s.world_focus_presentation(window_id, stamp).is_none())
            })
        {
            record_keyboard_state(&mut state, window_id, id, surface, seats);
        }
        if cursor_invalidated || has_screen_route || world_mouse.is_some() {
            let cursor = world_mouse
                .filter(|(captured, _)| *captured)
                .map(|(_, cursor)| cursor)
                .or(screen_cursor)
                .or_else(|| world_mouse.map(|(_, cursor)| cursor));
            hint.set_if_neq(cursor.unwrap_or_default());
        }
        let next_ime = if focused {
            window_ime(
                &mut surfaces,
                window_id,
                world_stamp,
                window.resolution.scale_factor as f32,
                *client,
            )
        } else {
            None
        };
        if !focused {
            for surface in surfaces
                .values_mut()
                .filter(|s| s.ime_client.is_some_and(|(_, _, id)| id == *client))
            {
                surface.ime_client = None;
                surface.document.inner.observation.ime = Default::default();
            }
        }
        if let Some((intent, owner)) = next_ime {
            ime_windows.insert(window_id);
            ime.set_if_neq(intent);
            client.set_if_neq(owner);
        } else if ime_windows.remove(&window_id) || detached.contains(&window_id) {
            ime.set_if_neq(WindowImeState::default());
            client.set_if_neq(WindowImeClient::default());
        }
    }
    if let Some(tooltips) = settings.tooltips.as_ref()
        && tooltips.is_pointer_captured()
    {
        if let Some((window, seat)) = tooltips.owner() {
            state.seat_mut(window, seat).pointer_capture = true;
            state.pointer_capture = true;
        } else {
            state.pointer_capture = true;
            if let Some((window, ..)) = windows.iter().find(|(w, ..)| w.focused) {
                state.seat_mut(window.id, seats.single.0).pointer_capture = true;
            }
        }
    }
    if let Some(causal) = settings.causal.as_mut() {
        causal.update_pointer_capture(|w, s| {
            state
                .for_seat(WindowId::new(w.get()), s)
                .is_capturing_pointer()
        });
    }
    settings.state.set_if_neq(state);
    dirty_cursors.clear();
    detached.clear();
}

fn record_keyboard_state(
    state: &mut UiPointerState,
    window: WindowId,
    ui: UiId,
    surface: &Surface,
    seats: &ActiveUiSeats<'_>,
) {
    let document = &surface.document;
    let wants_keyboard = document.tree().wants_keyboard(document.root());
    let mut focused_any = false;
    for (seat, _) in document.tree().focused_seats() {
        let input_seat = if seat == SeatId::PRIMARY {
            seats.pointer_seat(ui)
        } else {
            let candidate = InputSeatId::new(seat.0);
            (seats.contains(candidate) && seats.target(candidate).is_none_or(|target| target == ui))
                .then_some(candidate)
        };
        if let Some(input_seat) = input_seat {
            focused_any = true;
            state.focused.get_or_insert(ui);
            let seat_state = state.seat_mut(window, input_seat);
            seat_state.focused.get_or_insert(ui);
            seat_state.keyboard_capture |= wants_keyboard;
        }
    }
    if wants_keyboard {
        state.keyboard_capture = true;
        if !focused_any && let Some(pointer_seat) = seats.pointer_seat(ui) {
            state.seat_mut(window, pointer_seat).keyboard_capture = true;
        }
    }
}

fn blur_presented(surfaces: &mut Surfaces, output: &mut Output, window: Option<WindowId>) {
    for (&id, surface) in surfaces.iter_mut() {
        if !surface.world_presented.is_empty()
            && window.is_none_or(|window| surface.routes_world_window(window))
        {
            surface.world_focus = None;
            surface.document.blur_world_input();
            output.drain(id, &mut surface.document, surface.binding_generation, None);
        }
    }
}
