use nara_core::Vec2;
use nara_dev_protocol::session_rpc::{SyntheticInputKind as Kind, TickInputEvent};
use nara_ecs::World;
use nara_input::{
    self as input, AxisValue, ButtonTransitionPhase as Phase, GamepadInputKind, InputEdge,
    InputEdgeKind as Edge, InputPointerId, InputSeatId, InputWindowId, KeyCode, MouseButton,
    MouseWheelUnit, TouchPhase,
};

use super::faults::LifecycleTestHost;
use input::{
    ImeEventKind as Ime, InputConsumptionOwner, InputCorrelationId, InputCorrelationLedger,
    InputDispositionReason, InputDispositionRecord, InputWindowEvent as Window,
};
use nara_dev_protocol::session_rpc::{SyntheticKeyboardMode as Mode, SyntheticViewportMetrics};
use nara_ecs::{DetectChanges, Messages};
use nara_window::{
    InteractionRegionPolicy, KeyboardOcclusionMode, LifecycleEvent, WindowId, WindowLogicalRect,
    WindowResolution, WindowSafeAreaInsets, WindowViewportMetrics, WindowViewportRegistry,
};
use nara_window::{LifecycleStateMachine, WindowGeneration, WindowImeClient};
use std::collections::{BTreeMap, BTreeSet};

const INVALID: &str = "invalid_synthetic_input";
const ABSENT: &str = "synthetic_input_unavailable";
type TouchKey = (u32, u64, u64, u64);
#[derive(Clone, Copy, PartialEq, Eq)]
struct Client {
    entity: nara_ecs::Entity,
    client: WindowImeClient,
    generation: u32,
}
fn ime_client(w: &World, id: u64) -> Result<Option<Client>, &'static str> {
    let Some(e) = w.iter_entities().find(|e| {
        e.get::<nara_window::Window>()
            .is_some_and(|window| window.id.get() == id)
    }) else {
        // Logical test windows have no native text client.
        return Ok(None);
    };
    if !e
        .get::<nara_window::WindowImeState>()
        .is_some_and(|ime| ime.enabled)
        || !e
            .get::<nara_window::Window>()
            .is_some_and(|window| window.focused)
    {
        return Err(INVALID);
    }
    let client = e.get_ref::<WindowImeClient>().ok_or(INVALID)?;
    if *client == WindowImeClient::default() {
        return Err(INVALID);
    }
    Ok(Some(Client {
        entity: e.id(),
        client: *client,
        generation: client.last_changed().get(),
    }))
}
fn generation(w: &World, id: u64) -> Option<WindowGeneration> {
    w.get_resource::<LifecycleStateMachine>()?
        .window(WindowId::new(id))
        .filter(|win| !win.closing)
        .map(|win| win.generation)
}
#[derive(Clone, Default)]
pub(crate) struct State {
    touches: BTreeMap<TouchKey, (Option<u64>, Vec2, u64)>,
    // High watermarks survive cancellation, lease changes, suspend and rollback.
    last_contact: Option<u64>,
    last_incarnation: Option<u64>,
    last_composition: Option<u64>,
    compositions: BTreeMap<u64, (u32, u64, Option<Client>)>,
    geometry: BTreeMap<u64, WindowViewportMetrics>,
    next_gamepad: u64,
    gamepads: BTreeMap<u64, (u32, u64)>,
    held: Vec<InputEdge>,
    blurred: BTreeSet<u64>,
}
fn fresh(high: &mut Option<u64>, id: u64) -> Result<(), &'static str> {
    if high.is_some_and(|v| v >= id) {
        return Err(INVALID);
    }
    *high = Some(id);
    Ok(())
}
fn viewport(v: &SyntheticViewportMetrics) -> Result<WindowViewportMetrics, &'static str> {
    let rect = |[x, y, w, h]: [f64; 4]| WindowLogicalRect {
        min: [x, y],
        max: [x + w, y + h],
    };
    let [l, t, r, b] = v.safe_area_px;
    let metrics = WindowViewportMetrics {
        resolution: WindowResolution::new(v.physical_width, v.physical_height)
            .with_scale_factor(v.scale_factor)
            .with_safe_area_insets(WindowSafeAreaInsets::new(l, t, r, b).ok_or(INVALID)?),
        visible_rect: rect(v.visible_rect),
        ime_occlusion: v.ime_occlusion.map(rect),
        keyboard_mode: match v.keyboard_mode {
            Mode::Hidden => KeyboardOcclusionMode::Hidden,
            Mode::Resized => KeyboardOcclusionMode::Resized,
            Mode::Overlay => KeyboardOcclusionMode::Overlay,
            Mode::Unknown => KeyboardOcclusionMode::Unknown,
        },
        geometry_revision: 0,
    };
    metrics.validate().map_err(|_| INVALID)?;
    if metrics
        .screen_rect()
        .max
        .iter()
        .any(|v| !(*v as f32).is_finite())
    {
        return Err(INVALID);
    }
    Ok(metrics)
}
// The physical projector drains the whole queue. Keep the cancellations for the
// last projected prefix until the first message in this suffix has disappeared.
#[derive(nara_ecs::Resource)]
struct PendingProjection {
    first: usize,
    owned: BTreeSet<InputCorrelationId>,
    cancellations: Vec<InputEdge>,
}

pub(crate) enum Prepared {
    Edge(u64, Edge),
    Metrics(u64, WindowGeneration, WindowViewportMetrics, bool),
    Semantic,
}
impl State {
    fn track_held(&mut self, window: u64, seat: u32, kind: &Edge) {
        let mut release = kind.clone();
        let phase = match &mut release {
            Edge::Key { phase, .. }
            | Edge::Gamepad {
                kind: GamepadInputKind::Button { phase, .. },
                ..
            } => phase,
            Edge::PointerButton {
                phase, position, ..
            } => {
                *position = None;
                phase
            }
            Edge::Gamepad {
                kind: GamepadInputKind::Axis { value, .. },
                ..
            } => {
                let active = *value != AxisValue::ZERO;
                *value = AxisValue::ZERO;
                self.set_release(window, seat, release, active);
                return;
            }
            _ => return,
        };
        let active = *phase == Phase::Pressed;
        *phase = Phase::Released;
        self.set_release(window, seat, release, active);
    }
    fn set_release(&mut self, window: u64, seat: u32, release: Edge, active: bool) {
        let edge = InputEdge::new(InputWindowId::new(window), InputSeatId::new(seat), release);
        self.held.retain(|e| *e != edge);
        if active {
            self.held.push(edge);
        }
    }
    fn cancellations(&self) -> Vec<InputEdge> {
        let mut edges = self.held.clone();
        let mut emit = |window, seat, kind| {
            edges.push(InputEdge::new(
                InputWindowId::new(window),
                InputSeatId::new(seat),
                kind,
            ))
        };
        for (&(seat, window, _, _), &(_, position, id)) in &self.touches {
            emit(
                window,
                seat,
                Edge::Touch {
                    id,
                    position,
                    force: None,
                    phase: TouchPhase::Cancelled,
                },
            );
        }
        for (&window, &(seat, _, _)) in &self.compositions {
            emit(window, seat, Edge::Ime(Ime::Disabled));
        }
        for &(seat, gamepad) in self.gamepads.values() {
            emit(
                1,
                seat,
                Edge::Gamepad {
                    gamepad,
                    kind: GamepadInputKind::Disconnected,
                },
            );
        }
        for &window in &self.blurred {
            emit(window, 0, Edge::Window(Window::Focused(true)));
        }
        edges
    }
    pub(crate) fn release(&mut self, w: &mut World) {
        let pending = w.remove_resource::<PendingProjection>();
        if let Some(mut messages) = w.get_resource_mut::<Messages<InputEdge>>() {
            let cancellations = if let Some(pending) =
                pending.filter(|p| messages.get_message(p.first).is_some())
            {
                let others: Vec<_> = messages
                    .drain()
                    .filter(|edge| {
                        edge.correlation
                            .is_none_or(|id| !pending.owned.contains(&id))
                    })
                    .collect();
                messages.write_batch(others);
                pending.cancellations
            } else {
                self.cancellations()
            };
            messages.write_batch(cancellations);
        }
        if let Some(mut host) = w.get_resource_mut::<LifecycleTestHost>() {
            for &id in &self.blurred {
                host.emit(LifecycleEvent::FocusChanged {
                    window: WindowId::new(id),
                    focused: true,
                });
            }
        }
        self.revoke();
    }
    pub(crate) fn stale_ime(&self, w: &World) -> bool {
        self.compositions
            .iter()
            .any(|(&id, &(_, _, client))| ime_client(w, id) != Ok(client))
    }
    pub(crate) fn reconcile_ime(&mut self, w: &mut World) {
        self.compositions.retain(|&window, &mut (seat, _, client)| {
            if ime_client(w, window) == Ok(client) {
                return true;
            }
            if w.contains_resource::<Messages<InputEdge>>() {
                w.write_message(InputEdge::new(
                    InputWindowId::new(window),
                    InputSeatId::new(seat),
                    Edge::Ime(Ime::Disabled),
                ));
            }
            false
        });
    }
    pub(crate) fn revoke(&mut self) {
        self.touches.clear();
        self.compositions.clear();
        self.gamepads.clear();
        self.held.clear();
        self.geometry.clear();
        self.blurred.clear();
    }
    pub(crate) fn blur(&mut self, window: u64) {
        self.touches.retain(|k, _| k.1 != window);
        self.compositions.remove(&window);
        self.held.retain(|e| e.window.get() != window);
    }
    pub(crate) fn refresh_geometry(&mut self) {
        self.geometry.clear();
    }
    pub(crate) fn prepare(
        &mut self,
        w: &World,
        event: &TickInputEvent,
        custom: bool,
        reserved: Option<&Prepared>,
    ) -> Result<Prepared, &'static str> {
        let seat = event.seat;
        let host = w.get_resource::<LifecycleTestHost>();
        let mut window = 1;
        let semantic = matches!(
            event.kind,
            Kind::SemanticUiClick { .. } | Kind::SemanticUiText { .. }
        );
        if !semantic
            && !w.contains_resource::<nara_ecs::Messages<InputEdge>>()
            && (!custom
                || !matches!(
                    event.kind,
                    Kind::KeyDown { .. }
                        | Kind::KeyUp { .. }
                        | Kind::Text { .. }
                        | Kind::PointerDown { .. }
                        | Kind::PointerUp { .. }
                        | Kind::PointerMove { .. }
                        | Kind::PointerScroll { .. }
                        | Kind::GamepadButton { .. }
                        | Kind::GamepadAxis { .. }
                ))
        {
            return Err(ABSENT);
        }
        let live = |id: u64| {
            if host.map_or(id == 1, |h| h.has_window(id)) {
                Ok(id)
            } else {
                Err(INVALID)
            }
        };
        match &event.kind {
            Kind::GamepadButton {
                gamepad: Some(id), ..
            }
            | Kind::GamepadAxis {
                gamepad: Some(id), ..
            } if self.gamepads.get(id).is_none_or(|g| g.0 != seat) => return Err(INVALID),
            Kind::PointerMove { x, y }
            | Kind::PointerDown { x, y, .. }
            | Kind::PointerUp { x, y, .. }
            | Kind::PointerScroll { dx: x, dy: y }
                if !x.is_finite() || !y.is_finite() =>
            {
                return Err(INVALID);
            }
            Kind::Text { text }
            | Kind::KeyDown {
                text: Some(text), ..
            }
            | Kind::SemanticUiText { text, .. }
                if text.len() > 4096 =>
            {
                return Err(INVALID);
            }
            _ => (),
        }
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
                        _ => return Err(INVALID),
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
                gamepad: gamepad.map_or(u64::from(seat), |id| self.gamepads[&id].1),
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
                gamepad: gamepad.map_or(u64::from(seat), |id| self.gamepads[&id].1),
                kind: GamepadInputKind::Axis {
                    axis: (0..=15)
                        .filter_map(input::GamepadAxis::from_code)
                        .find(|v| format!("{v:?}").eq_ignore_ascii_case(axis))
                        .ok_or("unknown gamepad axis")?,
                    value: AxisValue::new(*value).map_err(|_| INVALID)?,
                },
            },

            Kind::TouchStart {
                window: id,
                device,
                contact,
                incarnation,
                x,
                y,
                force,
            }
            | Kind::TouchMove {
                window: id,
                device,
                contact,
                incarnation,
                x,
                y,
                force,
            } => {
                window = live(*id)?;
                let key = (seat, window, *device, *contact);
                let position = Vec2::new(*x, *y);
                if !position.is_finite()
                    || self.blurred.contains(id)
                    || force.is_some_and(|v| !(0.0..=1.0).contains(&v))
                {
                    return Err(INVALID);
                }
                let (phase, token) = if matches!(event.kind, Kind::TouchStart { .. }) {
                    if self.touches.contains_key(&key)
                        || self.touches.keys().filter(|k| k.0 == seat).count() >= 16
                        || self.touches.len() >= 256
                    {
                        return Err(INVALID);
                    }
                    if let Some(i) = incarnation {
                        fresh(&mut self.last_incarnation, *i)?
                    } else {
                        fresh(&mut self.last_contact, *contact)?
                    }
                    let token = match reserved {
                        Some(Prepared::Edge(_, Edge::Touch { id, .. })) => *id,
                        _ => nara_window::TouchCaptureToken::allocate(
                            WindowId::new(window),
                            *contact,
                        )
                        .ok_or(INVALID)?
                        .generation
                        .get(),
                    };
                    self.touches.insert(key, (*incarnation, position, token));
                    (TouchPhase::Started, token)
                } else {
                    let entry = self
                        .touches
                        .get_mut(&key)
                        .filter(|t| t.0 == *incarnation)
                        .ok_or(INVALID)?;
                    entry.1 = position;
                    (TouchPhase::Moved, entry.2)
                };
                Edge::Touch {
                    id: token,
                    phase,
                    position,
                    force: *force,
                }
            }
            Kind::TouchEnd {
                window: id,
                device,
                contact,
                incarnation,
                ..
            }
            | Kind::TouchCancel {
                window: id,
                device,
                contact,
                incarnation,
            } => {
                window = live(*id)?;
                let key = (seat, window, *device, *contact);
                let &(_, pos, token) = self
                    .touches
                    .get(&key)
                    .filter(|t| t.0 == *incarnation)
                    .ok_or(INVALID)?;
                let (phase, position) = if let Kind::TouchEnd { x, y, .. } = event.kind {
                    (TouchPhase::Ended, Vec2::new(x, y))
                } else {
                    (TouchPhase::Cancelled, pos)
                };
                if !position.is_finite() {
                    return Err(INVALID);
                }
                self.touches.remove(&key);
                Edge::Touch {
                    id: token,
                    phase,
                    position,
                    force: None,
                }
            }
            Kind::ImeBegin {
                window: id,
                composition,
            } => {
                window = live(*id)?;
                let client = ime_client(w, window)?;
                if self.blurred.contains(id) || self.compositions.contains_key(id) {
                    return Err(INVALID);
                }
                fresh(&mut self.last_composition, *composition)?;
                self.compositions
                    .insert(window, (seat, *composition, client));
                Edge::Ime(Ime::Enabled)
            }
            Kind::ImePreedit {
                window: id,
                composition,
                ..
            }
            | Kind::ImeCommit {
                window: id,
                composition,
                ..
            }
            | Kind::ImeCancel {
                window: id,
                composition,
            } => {
                window = live(*id)?;
                if self.compositions.get(id) != Some(&(seat, *composition, ime_client(w, window)?))
                {
                    return Err(INVALID);
                }
                let ime = match &event.kind {
                    Kind::ImePreedit { text, cursor, .. } => {
                        let cursor = cursor.map(|[a, b]| (a as usize, b as usize));
                        if text.len() > 4096
                            || cursor.is_some_and(|(a, b)| {
                                a > b || !text.is_char_boundary(a) || !text.is_char_boundary(b)
                            })
                        {
                            return Err(INVALID);
                        }
                        Ime::Preedit {
                            text: text.clone(),
                            cursor,
                        }
                    }
                    Kind::ImeCommit { text, .. } => {
                        if text.len() > 4096 {
                            return Err(INVALID);
                        }
                        self.compositions.remove(id);
                        Ime::Commit(text.clone())
                    }
                    _ => {
                        self.compositions.remove(id);
                        Ime::Disabled
                    }
                };
                Edge::Ime(ime)
            }
            Kind::GamepadConnect { gamepad } => {
                if self.gamepads.len() >= 16 || self.gamepads.contains_key(gamepad) {
                    return Err(INVALID);
                }
                // Reserve IDs in batch order. A rejected earlier connect can leave a
                // gap, but must never redirect a later sample to another connection.
                let physical = match reserved {
                    Some(Prepared::Edge(_, Edge::Gamepad { gamepad, .. })) => *gamepad,
                    _ => self
                        .next_gamepad
                        .max(1 << 63)
                        .checked_add(1)
                        .ok_or(INVALID)?,
                };
                if physical <= self.next_gamepad {
                    return Err(INVALID);
                }
                self.next_gamepad = physical;
                self.gamepads.insert(*gamepad, (seat, physical));
                Edge::Gamepad {
                    gamepad: physical,
                    kind: GamepadInputKind::Connected,
                }
            }
            Kind::GamepadDisconnect { gamepad } => {
                let &(_, physical) = self
                    .gamepads
                    .get(gamepad)
                    .filter(|g| g.0 == seat)
                    .ok_or(INVALID)?;
                self.gamepads.remove(gamepad);
                self.held.retain(
                    |e| !matches!(e.kind,Edge::Gamepad {gamepad,..} if gamepad == physical),
                );
                Edge::Gamepad {
                    gamepad: physical,
                    kind: GamepadInputKind::Disconnected,
                }
            }
            Kind::WindowFocus { window: id } | Kind::WindowBlur { window: id } => {
                window = live(*id)?;
                let focused = matches!(event.kind, Kind::WindowFocus { .. });
                if focused {
                    self.blurred.remove(id);
                } else {
                    self.blur(window);
                    self.blurred.insert(window);
                }
                Edge::Window(Window::Focused(focused))
            }
            Kind::ViewportMetricsChanged {
                window: id,
                metrics,
            } => {
                if host.is_none()
                    || w.get_resource::<nara_window::backend::BackendWindowHandles>()
                        .is_some_and(|handles| handles.is_registered(WindowId::new(*id)))
                {
                    return Err(ABSENT);
                }
                let id = live(*id)?;
                let generation = generation(w, id).ok_or(INVALID)?;
                let metrics = viewport(metrics)?;
                let old = self.geometry.get(&id).or_else(|| {
                    w.get_resource::<WindowViewportRegistry>()?
                        .get(WindowId::new(id))
                });
                let changed = old.is_none_or(|old| {
                    WindowViewportMetrics {
                        geometry_revision: 0,
                        ..*old
                    } != metrics
                });
                if changed {
                    self.touches.retain(|key, _| key.1 != id);
                    self.held.retain(|e| {
                        e.window.get() != id || !matches!(e.kind, Edge::PointerButton { .. })
                    });
                }
                self.geometry.insert(id, metrics);
                return Ok(Prepared::Metrics(id, generation, metrics, changed));
            }
            Kind::SemanticUiClick { .. } | Kind::SemanticUiText { .. } => {
                return Ok(Prepared::Semantic);
            }
        };
        self.track_held(window, seat, &kind);
        Ok(Prepared::Edge(window, kind))
    }
}
impl Prepared {
    pub(crate) fn matches_plan(&self, planned: &Self) -> bool {
        match (self, planned) {
            (
                Self::Metrics(_, generation, _, changed),
                Self::Metrics(_, expected, _, planned_change),
            ) => generation == expected && changed == planned_change,
            (
                Self::Edge(_, Edge::Gamepad { gamepad, .. }),
                Self::Edge(
                    _,
                    Edge::Gamepad {
                        gamepad: expected, ..
                    },
                ),
            ) => gamepad == expected,
            (
                Self::Edge(_, Edge::Touch { id, .. }),
                Self::Edge(_, Edge::Touch { id: expected, .. }),
            ) => id == expected,
            (Self::Edge(..), Self::Edge(..)) | (Self::Semantic, Self::Semantic) => true,
            _ => false,
        }
    }
    pub(crate) fn send(
        self,
        w: &mut World,
        event: &TickInputEvent,
        correlation: InputCorrelationId,
        prior: &State,
    ) -> Result<bool, &'static str> {
        let (id, edge) = match self {
            Self::Edge(id, kind) => {
                if let Edge::Window(Window::Focused(focused)) = kind
                    && let Some(mut h) = w.get_resource_mut::<LifecycleTestHost>()
                {
                    h.emit(LifecycleEvent::FocusChanged {
                        window: WindowId::new(id),
                        focused,
                    });
                }
                (id, kind)
            }
            Self::Semantic => {
                #[cfg(feature = "ui-inspect")]
                return super::ui::dispatch(w, &event.kind).map_err(|_| INVALID);
                #[cfg(not(feature = "ui-inspect"))]
                return Err(ABSENT);
            }
            Self::Metrics(id, captured, mut metrics, expected) => {
                if generation(w, id) != Some(captured) {
                    return Err(INVALID);
                }
                let window = WindowId::new(id);
                if w.get_resource::<nara_window::backend::BackendWindowHandles>()
                    .is_some_and(|handles| handles.is_registered(window))
                {
                    return Err(ABSENT);
                }
                let changed = match nara_window::set_window_viewport(w, window, metrics) {
                    Ok(changed) => changed,
                    // A minimal headless host can own geometry without any Window entities.
                    Err(nara_window::backend::WindowTargetError::UnknownWindow { .. }) => {
                        let mut registry = w.get_resource_or_init::<WindowViewportRegistry>();
                        let old = registry.get(window).map(|m| m.geometry_revision);
                        Some(registry.publish(window, metrics).map_err(|_| INVALID)?) != old
                    }
                    Err(_) => return Err(INVALID),
                };
                if changed != expected {
                    return Err(INVALID);
                }
                if !changed {
                    return Ok(false);
                }
                let rev = w
                    .resource::<WindowViewportRegistry>()
                    .get(window)
                    .ok_or(INVALID)?
                    .geometry_revision;
                nara_window::push_window_event(
                    w,
                    nara_window::WindowEvent::Resized {
                        window_id: window,
                        resolution: metrics.resolution,
                    },
                );
                metrics.geometry_revision = rev;
                let outcome = w
                    .get_resource_mut::<LifecycleTestHost>()
                    .ok_or(ABSENT)?
                    .emit(LifecycleEvent::ViewportChanged {
                        window,
                        generation: captured,
                        metrics,
                    });
                if outcome == nara_window::TransitionOutcome::Rejected {
                    return Err(INVALID);
                }
                let usable = metrics
                    .usable_region(InteractionRegionPolicy {
                        apply_safe_area: true,
                        clip_to_visible_viewport: true,
                        avoid_keyboard: true,
                    })
                    .largest_rect()
                    .unwrap_or_default();
                let [width, height] = metrics.screen_rect().max;
                (
                    id,
                    Edge::Window(Window::ViewportMetricsChanged {
                        geometry_revision: rev,
                        logical_width: width as f32,
                        logical_height: height as f32,
                        usable_min: usable.min.map(|v| v as f32),
                        usable_max: usable.max.map(|v| v as f32),
                    }),
                )
            }
        };
        let mut send = |kind| {
            let msg = w
                .write_message(
                    InputEdge::new(InputWindowId::new(id), InputSeatId::new(event.seat), kind)
                        .with_correlation(correlation),
                )
                .ok_or(ABSENT)?;
            if w.get_resource::<PendingProjection>().is_none_or(|p| {
                w.resource::<Messages<InputEdge>>()
                    .get_message(p.first)
                    .is_none()
            }) {
                w.insert_resource(PendingProjection {
                    first: msg.id,
                    owned: Default::default(),
                    cancellations: prior.cancellations(),
                });
            }
            w.resource_mut::<PendingProjection>()
                .owned
                .insert(correlation);
            w.get_resource_or_init::<crate::providers::SyntheticInputCorrelations>()
                .record_message(msg.id, correlation);
            w.resource_mut::<InputCorrelationLedger>()
                .record(InputDispositionRecord {
                    correlation,
                    edge_id: msg.id as u64,
                    contribution_id: None,
                    owner: InputConsumptionOwner::Unclaimed,
                    reason: InputDispositionReason::Pending,
                });
            Ok::<_, &'static str>(())
        };
        send(edge)?;
        if let Kind::KeyDown {
            text: Some(text), ..
        } = &event.kind
        {
            send(Edge::Text(text.clone()))?;
        }
        Ok(false)
    }
}

use super::view::*;
fn device(d: input::InputDeviceKind) -> Value {
    match d {
        input::InputDeviceKind::KeyboardMouse => json!({"kind":0}),
        input::InputDeviceKind::Gamepad(id) => json!({"kind":1,"gamepad":id}),
    }
}
fn event_device(d: input::InputEventDevice) -> Value {
    match d {
        input::InputEventDevice::KeyboardMouse => json!({"kind":0}),
        input::InputEventDevice::Gamepad(id) => json!({"kind":1,"gamepad":id}),
        input::InputEventDevice::Touch => json!({"kind":2}),
    }
}
pub(super) fn observe(
    w: &World,
    q: &ObserveRequest,
    s: SessionSampleStamp,
) -> Result<ObserveResponse, String> {
    let query = q.filter.causal.as_ref().unwrap();
    let (v, decision) = if let Some((snapshot, why)) = w
        .get_resource::<crate::providers::ObservedCausality>()
        .and_then(|p| p.input.as_ref())
    {
        (
            snapshot.clone(),
            why.filter(|d| Some(d.event_id) == query.target_id),
        )
    } else if let Some(state) = w.get_resource::<input::InputCausalState>() {
        (
            state.snapshot(),
            query.target_id.and_then(|id| state.why(id)),
        )
    } else {
        return Ok(unavailable(q, s));
    };
    if !v.available
        || query.window.is_some_and(|i| i != v.window.get())
        || query.seat.is_some_and(|i| i != v.seat.get())
    {
        return Ok(unavailable(q, s));
    }
    let contexts = v
        .contexts
        .iter()
        .take(16)
        .map(|c| {
            json!({
                "context_id":c.context_id,"priority":c.priority,"policy":c.policy as u8
            })
        })
        .collect::<Vec<_>>();
    let mut data = json!({
        "available":true,"window":v.window.get(),"seat":v.seat.get(),
        "active_device":device(v.active_device),"layout":v.layout.map(|d|d as u8),
        "confirm":v.confirm.map(|d|d as u8),"binding_revision":v.binding_revision.0,
        "contexts":contexts,
        "last_action":v.last_action.map(|a|json!({"event_id":a.event_id,
            "action_id":a.action_id,"phase":a.phase as u8,"consumed_by":a.consumed_by as u8,
            "scope_id":a.scope_id})),
        "buffers":diagnostic_fields!(v.buffers;pending,expired,discarded),
        "capture":diagnostic_fields!(v.capture;pointer,touches,remapping),
        "haptics":v.haptics.map(|h|json!({"capability":h.capability as u8,
            "supported":h.supported,"active":h.active}))
    });
    if query.target_id.is_some() {
        data["why"]=decision.map(|d|json!({
            "event_id":d.event_id,"device":event_device(d.source_device),"control":d.control,
            "raw_value":d.raw_value,"calibrated_value":d.calibrated_value,
            "binding_id":d.binding_id,"winning_context_id":d.winning_context_id,
            "consumed_by":d.consumed_by as u8,"trigger_phase":d.trigger_phase.map(|p|p as u8),
            "fixed_tick":d.fixed_tick,"fixed_action_emitted":d.fixed_action_emitted,
            "stage":d.stage as u8,"reason":d.reason as u8
        })).unwrap_or_else(missing_target);
    }
    Ok(response(
        q,
        s,
        v.contexts.len(),
        v.contexts.len().min(16),
        json!({"input":data}),
    ))
}
