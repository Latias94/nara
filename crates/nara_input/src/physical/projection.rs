use super::*;

#[derive(nara_ecs::SystemParam)]
pub(crate) struct ProjectionInputs<'w> {
    incoming: ResMut<'w, Messages<InputEdge>>,
    physical: ResMut<'w, PhysicalInput>,
    frame: ResMut<'w, InputFrame>,
    keyboard: ResMut<'w, ButtonInput<KeyCode>>,
    mouse: ResMut<'w, ButtonInput<MouseButton>>,
    pointers: ResMut<'w, PointerState>,
    active: ResMut<'w, ActiveInputDevice>,
    ledger: ResMut<'w, crate::InputCorrelationLedger>,
}
pub(crate) fn project_input(params: ProjectionInputs<'_>) {
    let ProjectionInputs {
        mut incoming,
        mut physical,
        mut frame,
        mut keyboard,
        mut mouse,
        mut pointers,
        mut active,
        mut ledger,
    } = params;
    if frame.projected {
        return;
    }
    frame.projected = true;
    for mut edge in incoming.drain() {
        let correlation = edge.correlation;
        let mut reject = || {
            if let Some(correlation) = correlation {
                ledger.record(crate::InputDispositionRecord {
                    correlation,
                    edge_id: crate::state::next_revision().0,
                    contribution_id: None,
                    owner: crate::InputConsumptionOwner::System,
                    reason: crate::InputDispositionReason::Rejected,
                });
            }
        };
        let endpoint = (edge.window, edge.seat);
        if physical.blurred.contains(&edge.window)
            && !matches!(
                edge.kind,
                InputEdgeKind::Window(_)
                    | InputEdgeKind::PointerMoved { .. }
                    | InputEdgeKind::PointerLeft { .. }
                    | InputEdgeKind::PointerCaptureLost { .. }
                    | InputEdgeKind::Gamepad {
                        kind: GamepadInputKind::Connected | GamepadInputKind::Disconnected,
                        ..
                    }
            )
        {
            reject();
            continue;
        }
        let loss = match &mut edge.kind {
            InputEdgeKind::Key { key, phase } => {
                if !keyboard.apply((endpoint, None), *key, *phase) {
                    reject();
                    continue;
                }
                None
            }
            InputEdgeKind::PointerMoved { pointer, position } => {
                if !position.is_finite() {
                    reject();
                    continue;
                }
                let owner = (endpoint, *pointer);
                let previous = pointers.positions.insert(owner, *position);
                if let Some(previous) = previous
                    && !physical.blurred.contains(&edge.window)
                {
                    let delta = Motion::between(*position, previous);
                    if delta != Motion::ZERO {
                        let index = frame.edges.len();
                        frame.pointer_deltas.push((index, delta));
                    }
                }
                pointers.last = Some(owner);
                None
            }
            InputEdgeKind::MouseMotion { pointer, delta } => {
                if !delta.is_finite() || *delta == Vec2::ZERO {
                    reject();
                    continue;
                }
                let owner = (endpoint, *pointer);
                *pointers.raw_deltas.entry(owner).or_default() += Motion::from(*delta);
                pointers.last_delta = Some(owner);
                None
            }
            InputEdgeKind::PointerButton {
                pointer,
                button,
                phase,
                position,
            } => {
                if !mouse.apply((endpoint, Some(*pointer)), *button, *phase) {
                    reject();
                    continue;
                }
                *position = position
                    .filter(|value| value.is_finite())
                    .or_else(|| pointers.position_at(edge.window, edge.seat, *pointer));
                None
            }
            InputEdgeKind::Wheel {
                pointer,
                delta,
                position,
                ..
            } => {
                if !delta.is_finite() {
                    reject();
                    continue;
                }
                *position = position
                    .filter(|value| value.is_finite())
                    .or_else(|| pointers.position_at(edge.window, edge.seat, *pointer));
                None
            }
            InputEdgeKind::PointerLeft { pointer } => Some(PhysicalLoss::Pointer(*pointer)),
            InputEdgeKind::PointerCaptureLost { pointer } => Some(PhysicalLoss::Capture(*pointer)),
            InputEdgeKind::Window(event) => match event {
                InputWindowEvent::ApplicationSuspended => Some(PhysicalLoss::Application),
                InputWindowEvent::ViewportMetricsChanged {
                    logical_width,
                    logical_height,
                    usable_min,
                    usable_max,
                    ..
                } if logical_width.is_finite()
                    && logical_height.is_finite()
                    && *logical_width >= 0.
                    && *logical_height >= 0.
                    && (0..2).all(|i| {
                        usable_min[i].is_finite()
                            && usable_max[i].is_finite()
                            && usable_min[i] <= usable_max[i]
                    }) =>
                {
                    Some(PhysicalLoss::WindowPointers)
                }
                InputWindowEvent::Focused(true) => {
                    physical.blurred.remove(&edge.window);
                    None
                }
                InputWindowEvent::Focused(false) => {
                    physical.blurred.insert(edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::CloseRequested => {
                    physical.blurred.insert(edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::SurfaceRetired => {
                    physical.blurred.remove(&edge.window);
                    Some(PhysicalLoss::Window)
                }
                InputWindowEvent::Resized { logical_size } if logical_size.is_finite() => {
                    Some(PhysicalLoss::WindowPointers)
                }
                InputWindowEvent::ScaleFactorChanged { scale_factor }
                    if scale_factor.is_finite() && *scale_factor > 0.0 =>
                {
                    Some(PhysicalLoss::WindowPointers)
                }
                _ => {
                    reject();
                    continue;
                }
            },
            _ => {
                if !physical.samples.accept(&mut edge) {
                    reject();
                    continue;
                }
                None
            }
        };
        if !matches!(edge.kind, InputEdgeKind::PointerMoved { .. })
            || !physical.blurred.contains(&edge.window)
        {
            active.observe(&edge);
        }
        // Coalesce adjacent raw mouse motion deltas for the same pointer so high-polling mice
        // stay O(1) per frame without reordering across button or key transitions.
        let frame = &mut *frame;
        if let InputEdgeKind::MouseMotion { pointer, delta } = edge.kind
            && let Some(last) = frame.edges.last_mut()
            && correlation.is_none()
            && last.correlation.is_none()
            && last.window == edge.window
            && last.seat == edge.seat
            && let InputEdgeKind::MouseMotion {
                pointer: prev_pointer,
                delta: prev_delta,
            } = &mut last.kind
            && *prev_pointer == pointer
        {
            // Keep the full sum for calibration and any later cancellation in this run.
            let (_, sum) = frame.pointer_deltas.last_mut().expect("motion has a delta");
            *sum += Motion::from(delta);
            *prev_delta = sum.finite();
        } else {
            if let InputEdgeKind::MouseMotion { delta, .. } = edge.kind {
                frame.pointer_deltas.push((frame.edges.len(), delta.into()));
            }
            frame.edges.push(edge);
        }
        let Some(loss) = loss else {
            continue;
        };
        let mut emit = |window, seat, kind| {
            let mut projected = InputEdge::new(window, seat, kind);
            projected.correlation = correlation;
            frame.edges.push(projected);
        };
        let affected = |(owner, pointer): ButtonOwner| {
            (matches!(loss, PhysicalLoss::Application) || owner.0 == endpoint.0)
                && match loss {
                    PhysicalLoss::Pointer(only) | PhysicalLoss::Capture(only) => {
                        owner == endpoint && pointer == Some(only)
                    }
                    _ => true,
                }
        };
        if matches!(loss, PhysicalLoss::Window | PhysicalLoss::Application) {
            keyboard.release(affected, |((window, seat), _), key| {
                emit(
                    window,
                    seat,
                    InputEdgeKind::Key {
                        key,
                        phase: ButtonTransitionPhase::Released,
                    },
                )
            });
            physical.samples.cancel(
                matches!(loss, PhysicalLoss::Window).then_some(endpoint.0),
                true,
                &mut emit,
            );
        } else if matches!(loss, PhysicalLoss::WindowPointers) {
            physical.samples.cancel(Some(endpoint.0), false, &mut emit);
        }
        if matches!(loss, PhysicalLoss::Capture(_)) {
            mouse.clear_held(affected);
        } else {
            mouse.release(affected, |((window, seat), id), button| {
                if let Some(pointer) = id {
                    emit(
                        window,
                        seat,
                        InputEdgeKind::PointerButton {
                            pointer,
                            button,
                            phase: ButtonTransitionPhase::Released,
                            position: None,
                        },
                    );
                }
            });
        }
        pointers.clear(|(owner, pointer)| affected((owner, Some(pointer))));
    }
    let edge_count = frame.edges.len();
    frame.consumed.resize(edge_count, false);
    frame
        .owners
        .resize(edge_count, crate::InputConsumptionOwner::Unclaimed);
    frame
        .event_ids
        .extend((0..edge_count).map(|_| crate::state::next_revision().0));
}

#[derive(Clone, Copy)]
enum PhysicalLoss {
    Application,
    Window,
    WindowPointers,
    Pointer(InputPointerId),
    Capture(InputPointerId),
}
