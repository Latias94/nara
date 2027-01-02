use std::collections::BTreeMap;

use nara_app::{App, FrameIntent, FrameIntentSet, PluginError, RealTime};
use nara_core::{Vec2, Vec3};
use nara_ecs::{Component, IntoScheduleConfigs, Res, ResMut, Resource, SystemParam};
use nara_input::{
    ButtonTransitionPhase, InputEdgeKind, InputFrame, InputPointerId, InputSeatId, InputSet,
    InputWindowEvent, InputWindowId, KeyCode, MouseButton, MouseWheelUnit, TouchPhase,
};
use nara_render_frame::{RenderViewId, WorldPointer};
use nara_window::WindowId;

/// Routes stock controls to one window and seat, optionally restricted to a presented view.
/// Put a viewport target on each rig that shares a window and seat. A drag stays with the
/// selected rig until release or capture loss, even when it crosses a viewport boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub enum CameraInputTarget {
    Window {
        window: WindowId,
        seat: InputSeatId,
    },
    Viewport {
        window: WindowId,
        seat: InputSeatId,
        view: RenderViewId,
    },
}

impl CameraInputTarget {
    #[must_use]
    pub const fn window(window: WindowId, seat: InputSeatId) -> Self {
        Self::Window { window, seat }
    }

    #[must_use]
    pub const fn viewport(window: WindowId, seat: InputSeatId, view: RenderViewId) -> Self {
        Self::Viewport { window, seat, view }
    }

    pub(crate) const fn window_id(self) -> WindowId {
        match self {
            Self::Window { window, .. } | Self::Viewport { window, .. } => window,
        }
    }

    fn endpoint(self) -> (InputWindowId, InputSeatId) {
        let seat = match self {
            Self::Window { seat, .. } | Self::Viewport { seat, .. } => seat,
        };
        (InputWindowId::new(self.window_id().get()), seat)
    }

    fn accepts(self, routes: &ViewportInput, index: usize) -> bool {
        match self {
            Self::Window { .. } => true,
            Self::Viewport { view, .. } => routes.views.get(index) == Some(&Some(view)),
        }
    }
}

#[derive(Default)]
struct ViewportPointer {
    position: Option<Vec2>,
    capture: Option<RenderViewId>,
    buttons: u8,
}

#[derive(Default, Resource)]
struct ViewportInput {
    pointers: BTreeMap<(InputWindowId, InputSeatId), ViewportPointer>,
    views: Vec<Option<RenderViewId>>,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<ViewportInput>() {
        app.init_resource::<ViewportInput>()?.add_systems(
            FrameIntent,
            route_viewports
                .in_set(FrameIntentSet::Prepare)
                .after(InputSet::PickWorld)
                .before(InputSet::CalibrateInput),
        )?;
    }
    Ok(())
}

fn route_viewports(
    frame: Option<Res<InputFrame>>,
    world: WorldPointer,
    mut input: ResMut<ViewportInput>,
) {
    let ViewportInput { pointers, views } = &mut *input;
    views.clear();
    let Some(frame) = frame else { return };
    for (index, edge) in frame.edges().iter().enumerate() {
        let endpoint = (edge.window, edge.seat);
        let window = WindowId::new(edge.window.get());
        let position = match edge.kind {
            InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended) => {
                pointers.clear();
                views.push(None);
                continue;
            }
            InputEdgeKind::Window(
                InputWindowEvent::Focused(false)
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired
                | InputWindowEvent::ScaleFactorChanged { .. }
                | InputWindowEvent::Resized { .. }
                | InputWindowEvent::ViewportMetricsChanged { .. },
            ) => {
                pointers.retain(|&(window, _), _| window != edge.window);
                views.push(None);
                continue;
            }
            InputEdgeKind::PointerLeft {
                pointer: InputPointerId::PRIMARY,
            }
            | InputEdgeKind::PointerCaptureLost {
                pointer: InputPointerId::PRIMARY,
            } => {
                pointers.remove(&endpoint);
                views.push(None);
                continue;
            }
            InputEdgeKind::PointerMoved {
                pointer: InputPointerId::PRIMARY,
                position,
            } => Some(position),
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                position,
                ..
            }
            | InputEdgeKind::Wheel {
                pointer: InputPointerId::PRIMARY,
                position,
                ..
            } => position,
            _ => None,
        };
        let pointer = pointers.entry(endpoint).or_default();
        if let Some(position) = position {
            pointer.position = Some(position);
        }
        if pointer
            .capture
            .is_some_and(|view| !world.is_view_presented(window, view))
        {
            pointer.capture = None;
            pointer.buttons = 0;
        }
        let view = pointer
            .capture
            .or_else(|| world.view_at(window, pointer.position?));
        views.push(view);
        if let InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button,
            phase,
            ..
        } = edge.kind
        {
            let mask = match button {
                MouseButton::Right => 1,
                MouseButton::Middle => 2,
                _ => continue,
            };
            match phase {
                ButtonTransitionPhase::Pressed if !frame.is_consumed(index) && view.is_some() => {
                    pointer.capture = view;
                    pointer.buttons |= mask;
                }
                ButtonTransitionPhase::Released => {
                    pointer.buttons &= !mask;
                    if pointer.buttons == 0 {
                        pointer.capture = None;
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct CameraInput<'w, 's> {
    frame: Option<Res<'w, InputFrame>>,
    time: Res<'w, RealTime>,
    routes: Res<'w, ViewportInput>,
    pub(crate) views: WorldPointer<'w, 's>,
}

const LEFT: u8 = 1 << 0;
const RIGHT: u8 = 1 << 1;
const DOWN: u8 = 1 << 2;
const UP: u8 = 1 << 3;
const BACK: u8 = 1 << 4;
const FORWARD: u8 = 1 << 5;
const LEFT_SHIFT: u8 = 1 << 6;
const RIGHT_SHIFT: u8 = 1 << 7;

const WHEEL_PIXELS_PER_LINE: f32 = 40.0;

#[derive(Debug, Default)]
pub(crate) struct RoutedInput {
    target: Option<CameraInputTarget>,
    sampled_frame: Option<u64>,
    held: u8,
    look: bool,
    pan: bool,
    position: Option<Vec2>,
}

#[derive(Default)]
pub(crate) struct RigControls {
    pub(crate) movement: Vec3,
    pub(crate) boost: bool,
    pub(crate) look: Vec2,
    pub(crate) pan: Vec2,
    pub(crate) wheel: f32,
}

impl RoutedInput {
    pub(crate) fn is_looking(&self) -> bool {
        self.look
    }

    fn is_dragging(&self) -> bool {
        self.look || self.pan
    }

    pub(crate) fn wants_cursor_grab(&self) -> bool {
        self.is_dragging()
    }

    pub(crate) fn sample(
        &mut self,
        input: &CameraInput,
        target: Option<CameraInputTarget>,
    ) -> RigControls {
        let target = target.filter(|target| match *target {
            CameraInputTarget::Viewport { window, view, .. } => {
                input.views.is_view_presented(window, view)
            }
            CameraInputTarget::Window { .. } => true,
        });
        if target != self.target {
            *self = Self {
                target,
                sampled_frame: self.sampled_frame,
                ..Self::default()
            };
        }
        let mut controls = RigControls::default();
        let (Some(target), Some(frame)) = (target, &input.frame) else {
            return controls;
        };
        let (window, seat) = target.endpoint();
        let mut raw_look = Vec2::ZERO;
        let mut raw_pan = Vec2::ZERO;
        let mut cursor_look = Vec2::ZERO;
        let mut cursor_pan = Vec2::ZERO;
        let mut saw_raw_look = false;
        let mut saw_raw_pan = false;

        let first_sample = self.sampled_frame.replace(input.time.frame) != Some(input.time.frame);
        for (index, edge) in frame.edges().iter().enumerate().filter(|_| first_sample) {
            if matches!(
                edge.kind,
                InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended)
            ) {
                self.held = 0;
                self.cancel_pointer(&mut controls);
                raw_look = Vec2::ZERO;
                raw_pan = Vec2::ZERO;
                cursor_look = Vec2::ZERO;
                cursor_pan = Vec2::ZERO;
                saw_raw_look = false;
                saw_raw_pan = false;
                continue;
            }
            if edge.window != window {
                continue;
            }
            let consumed = frame.is_consumed(index);
            match edge.kind {
                InputEdgeKind::Window(
                    InputWindowEvent::Focused(false)
                    | InputWindowEvent::CloseRequested
                    | InputWindowEvent::SurfaceRetired,
                ) => {
                    self.held = 0;
                    self.cancel_pointer(&mut controls);
                    raw_look = Vec2::ZERO;
                    raw_pan = Vec2::ZERO;
                    cursor_look = Vec2::ZERO;
                    cursor_pan = Vec2::ZERO;
                    saw_raw_look = false;
                    saw_raw_pan = false;
                }
                InputEdgeKind::Window(
                    InputWindowEvent::Resized { .. }
                    | InputWindowEvent::ScaleFactorChanged { .. }
                    | InputWindowEvent::ViewportMetricsChanged { .. },
                ) => {
                    if matches!(target, CameraInputTarget::Viewport { .. }) {
                        self.held = 0;
                    }
                    self.cancel_pointer(&mut controls);
                    raw_look = Vec2::ZERO;
                    raw_pan = Vec2::ZERO;
                    cursor_look = Vec2::ZERO;
                    cursor_pan = Vec2::ZERO;
                    saw_raw_look = false;
                    saw_raw_pan = false;
                }
                _ if edge.seat != seat => {}
                InputEdgeKind::Key { key, phase } => {
                    let mask = match key {
                        KeyCode::KeyA => LEFT,
                        KeyCode::KeyD => RIGHT,
                        KeyCode::KeyQ => DOWN,
                        KeyCode::KeyE => UP,
                        KeyCode::KeyS => BACK,
                        KeyCode::KeyW => FORWARD,
                        KeyCode::ShiftLeft => LEFT_SHIFT,
                        KeyCode::ShiftRight => RIGHT_SHIFT,
                        _ => continue,
                    };
                    match phase {
                        ButtonTransitionPhase::Pressed
                            if !consumed && target.accepts(&input.routes, index) =>
                        {
                            self.held |= mask;
                        }
                        ButtonTransitionPhase::Released => self.held &= !mask,
                        _ => {}
                    }
                }
                InputEdgeKind::PointerButton {
                    pointer: InputPointerId::PRIMARY,
                    button,
                    phase,
                    position,
                } => {
                    let accepted = target.accepts(&input.routes, index);
                    let active = match button {
                        MouseButton::Right => &mut self.look,
                        MouseButton::Middle => &mut self.pan,
                        _ => continue,
                    };
                    if let Some(position) = position {
                        self.position = Some(position);
                    }
                    match phase {
                        ButtonTransitionPhase::Pressed if !consumed && accepted => *active = true,
                        ButtonTransitionPhase::Released => {
                            *active = false;
                            if !self.is_dragging()
                                && matches!(
                                    target,
                                    CameraInputTarget::Viewport { window, view, .. }
                                        if self.position.is_none_or(|position| {
                                            input.views.view_at(window, position) != Some(view)
                                        })
                                )
                            {
                                self.held = 0;
                            }
                        }
                        _ => {}
                    }
                }
                InputEdgeKind::MouseMotion {
                    pointer: InputPointerId::PRIMARY,
                    delta,
                } => {
                    if !consumed && delta.is_finite() && target.accepts(&input.routes, index) {
                        if self.look {
                            raw_look += delta;
                            saw_raw_look = true;
                        }
                        if self.pan {
                            raw_pan += delta;
                            saw_raw_pan = true;
                        }
                    }
                }
                InputEdgeKind::PointerMoved {
                    pointer: InputPointerId::PRIMARY,
                    position,
                } => {
                    if let Some(previous) = self.position.replace(position)
                        && !consumed
                        && target.accepts(&input.routes, index)
                    {
                        let delta = position - previous;
                        if self.look {
                            cursor_look += delta;
                        }
                        if self.pan {
                            cursor_pan += delta;
                        }
                    }
                    if !self.is_dragging() && !target.accepts(&input.routes, index) {
                        self.held = 0;
                    }
                }
                InputEdgeKind::PointerLeft {
                    pointer: InputPointerId::PRIMARY,
                }
                | InputEdgeKind::PointerCaptureLost {
                    pointer: InputPointerId::PRIMARY,
                } => {
                    if matches!(target, CameraInputTarget::Viewport { .. }) {
                        self.held = 0;
                    }
                    self.cancel_pointer(&mut controls);
                    raw_look = Vec2::ZERO;
                    raw_pan = Vec2::ZERO;
                    cursor_look = Vec2::ZERO;
                    cursor_pan = Vec2::ZERO;
                    saw_raw_look = false;
                    saw_raw_pan = false;
                }
                InputEdgeKind::Wheel {
                    pointer: InputPointerId::PRIMARY,
                    delta,
                    unit,
                    phase,
                    position: Some(_),
                } if !consumed
                    && phase != TouchPhase::Cancelled
                    && target.accepts(&input.routes, index) =>
                {
                    controls.wheel += match unit {
                        MouseWheelUnit::Lines => delta.y,
                        MouseWheelUnit::Pixels => delta.y / WHEEL_PIXELS_PER_LINE,
                    };
                }
                _ => {}
            }
        }
        controls.look = if saw_raw_look { raw_look } else { cursor_look };
        controls.pan = if saw_raw_pan { raw_pan } else { cursor_pan };
        let held = |mask| if self.held & mask != 0 { 1.0 } else { 0.0 };
        controls.movement = Vec3::new(
            held(RIGHT) - held(LEFT),
            held(UP) - held(DOWN),
            held(FORWARD) - held(BACK),
        );
        controls.boost = self.held & (LEFT_SHIFT | RIGHT_SHIFT) != 0;
        controls
    }

    fn cancel_pointer(&mut self, controls: &mut RigControls) {
        self.look = false;
        self.pan = false;
        self.position = None;
        controls.look = Vec2::ZERO;
        controls.pan = Vec2::ZERO;
        controls.wheel = 0.0;
    }
}
