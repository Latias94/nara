use std::collections::BTreeMap;

use fret_core::{ChangeSource, InputEvent, PointerId, SeatId, input::UiCue};
use nara_app::{App, CoreStage::First, FrameIntent, PluginError};
#[cfg(feature = "audio")]
use nara_audio::{AudioBusId, AudioClip, AudioMixer};

use nara_ecs::{
    IntoScheduleConfigs, NonSend, Query, Res, ResMut, Resource, SystemParam,
    bevy_ecs::{
        self,
        message::{Message, MessageWriter},
    },
};
use nara_input::{
    ButtonTransitionPhase, GamepadRumble, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputSet, TouchPhase,
};
use nara_render_core::{ViewDimension, gpu::RenderPassRegistry, graph::PassId};
use nara_window::{
    Window, WindowId,
    backend::{BackendWindowHandles, WindowPresentationRequirement},
};

use crate::{
    Ui, UiDocument, UiId, UiSurfaceMode,
    fret_plugin::setup_error,
    input_route::{UiNavigationRepeatSettings, haptic_pulse},
    overlay::{FretOverlay, OverlayKind},
    surface::{Surface, UiActionEvent},
};

mod world;
pub(crate) use world::WorldUiRoutes;

pub const SCREEN_UI_PASS: PassId = PassId("fret.ui.screen");
pub const WORLD_UI_PASS: PassId = PassId("fret.ui.world");

/// Chooses the game input seat that owns the mounted UI.
#[derive(Debug, Default, Clone, Copy, Resource)]
pub struct UiInputSeat(pub InputSeatId);

/// Enables multiple local input seats. The default follows [`UiInputSeat`].
/// Give each seat a preferred document with [`Self::set_target`] for split-screen menus.
/// Seats sharing a document have independent gamepad focus and one native keyboard and pointer.
#[derive(Debug, Default, Clone, PartialEq, Eq, Resource)]
pub struct UiInputSeats {
    seats: Option<BTreeMap<InputSeatId, Option<UiId>>>,
}

impl UiInputSeats {
    pub(crate) fn contains(&self, seat: InputSeatId, single: InputSeatId) -> bool {
        self.seats
            .as_ref()
            .map_or(seat == single, |s| s.contains_key(&seat))
    }

    pub(crate) fn pointer_seat(&self, ui: UiId, single: InputSeatId) -> Option<InputSeatId> {
        match &self.seats {
            None => Some(single),
            Some(seats) => seats
                .iter()
                .find_map(|(&seat, &target)| (target == Some(ui)).then_some(seat))
                .or_else(|| {
                    seats
                        .iter()
                        .find_map(|(&seat, target)| target.is_none().then_some(seat))
                }),
        }
    }
    pub fn new(seats: impl IntoIterator<Item = InputSeatId>) -> Self {
        Self {
            seats: Some(seats.into_iter().map(|seat| (seat, None)).collect()),
        }
    }

    /// Restricts an active seat to a document, or clears the restriction with `None`.
    pub fn set_target(&mut self, seat: InputSeatId, target: Option<UiId>) -> bool {
        let Some(current) = self.seats.as_mut().and_then(|seats| seats.get_mut(&seat)) else {
            return false;
        };
        *current = target;
        true
    }
}

#[derive(SystemParam)]
pub(crate) struct ActiveUiSeats<'w> {
    single: Res<'w, UiInputSeat>,
    multiple: Res<'w, UiInputSeats>,
}

impl ActiveUiSeats<'_> {
    fn contains(&self, seat: InputSeatId) -> bool {
        self.multiple
            .seats
            .as_ref()
            .map_or(seat == self.single.0, |seats| seats.contains_key(&seat))
    }

    fn target(&self, seat: InputSeatId) -> Option<UiId> {
        self.multiple.seats.as_ref()?.get(&seat).copied().flatten()
    }

    pub(crate) fn pointer_seat(&self, ui: UiId) -> Option<InputSeatId> {
        self.multiple.pointer_seat(ui, self.single.0)
    }
}

/// Routing state for a single `(WindowId, InputSeatId)` pair.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UiSeatFocusState {
    pub(super) hovered: Option<UiId>,
    pub(super) focused: Option<UiId>,
    pub(super) pointer_capture: bool,
    pub(super) keyboard_capture: bool,
}

impl UiSeatFocusState {
    pub const fn is_over_ui(&self) -> bool {
        self.hovered.is_some()
    }

    pub const fn is_capturing_pointer(&self) -> bool {
        self.pointer_capture
    }

    /// Whether a text editor, modal, or another keyboard-owning control wants keyboard input.
    pub const fn is_capturing_keyboard(&self) -> bool {
        self.keyboard_capture
    }

    pub const fn hovered_ui(&self) -> Option<UiId> {
        self.hovered
    }

    pub const fn focused_ui(&self) -> Option<UiId> {
        self.focused
    }
}

/// Routing state for the focused windows and active seats, published before gameplay resolves input.
///
/// The top-level accessors report the aggregate across focused windows and active seats. Multi-window
/// or local split-seat callers can query [`Self::for_window`] or [`Self::for_seat`] directly.
#[derive(Debug, Default, Clone, PartialEq, Eq, Resource)]
pub struct UiPointerState {
    hovered: Option<UiId>,
    focused: Option<UiId>,
    pointer_capture: bool,
    keyboard_capture: bool,
    per_seat: BTreeMap<(WindowId, InputSeatId), UiSeatFocusState>,
}

impl UiPointerState {
    pub const fn is_over_ui(&self) -> bool {
        self.hovered.is_some()
    }

    pub const fn is_capturing_pointer(&self) -> bool {
        self.pointer_capture
    }

    /// Whether a text editor, modal, or another keyboard-owning control wants keyboard input.
    pub const fn is_capturing_keyboard(&self) -> bool {
        self.keyboard_capture
    }

    pub const fn hovered_ui(&self) -> Option<UiId> {
        self.hovered
    }

    pub const fn focused_ui(&self) -> Option<UiId> {
        self.focused
    }

    /// Returns the UI routing state for a specific window and input seat.
    #[must_use]
    pub fn for_seat(&self, window: WindowId, seat: InputSeatId) -> UiSeatFocusState {
        self.per_seat
            .get(&(window, seat))
            .copied()
            .unwrap_or_default()
    }

    /// Returns the aggregate UI routing state across all active seats on `window`.
    #[must_use]
    pub fn for_window(&self, window: WindowId) -> UiSeatFocusState {
        let mut combined = UiSeatFocusState::default();
        for (&(entry_window, _), entry) in &self.per_seat {
            if entry_window != window {
                continue;
            }
            if combined.hovered.is_none() {
                combined.hovered = entry.hovered;
            }
            if combined.focused.is_none() {
                combined.focused = entry.focused;
            }
            combined.pointer_capture |= entry.pointer_capture;
            combined.keyboard_capture |= entry.keyboard_capture;
        }
        combined
    }

    /// Iterates every tracked `(WindowId, InputSeatId)` with non-empty routing state.
    pub fn seats(&self) -> impl Iterator<Item = (WindowId, InputSeatId, UiSeatFocusState)> + '_ {
        self.per_seat
            .iter()
            .map(|(&(window, seat), &state)| (window, seat, state))
    }

    pub(super) fn seat_mut(
        &mut self,
        window: WindowId,
        seat: InputSeatId,
    ) -> &mut UiSeatFocusState {
        self.per_seat.entry((window, seat)).or_default()
    }
}

#[derive(Default, Resource)]
struct ScreenRoutes {
    // Incidental HUD hits which may belong to a pointer already captured by a world document.
    continuations: Vec<usize>,
    order: Vec<UiId>,
    deferred_from: usize,
    has_world: bool,
}

impl ScreenRoutes {
    fn route_edge(
        &self,
        surfaces: &mut BTreeMap<UiId, Surface>,
        input: &mut InputFrame,
        output: &mut Output<'_>,
        index: usize,
        touch_target: &mut Option<nara_input::UiRouteToken>,
    ) -> bool {
        let mut claimed = input.is_consumed(index);
        let edge = &input.edges()[index];
        if matches!(edge.kind, InputEdgeKind::Key { .. }) {
            for &id in &self.order {
                if let Some(surface) = surfaces.get_mut(&id) {
                    surface.routing.observe_key(edge, claimed);
                }
            }
            return false;
        }
        if navigation_edge(&edge.kind) {
            return false;
        }
        let continuation = screen_continuation(&edge.kind).filter(|_| self.has_world);
        let mut continues = false;
        let mut pressed = None;
        for &id in &self.order {
            let Some(surface) = surfaces.get_mut(&id) else {
                continue;
            };
            let edge = &input.edges()[index];
            if !matches!(edge.kind, InputEdgeKind::Window(_))
                && output.menus.as_ref().is_some_and(|menus| {
                    !menus.admits(WindowId::new(edge.window.get()), edge.seat, id, false)
                })
            {
                continue;
            }
            if touch_target.is_some_and(|t| t.0 != id.raw()) {
                continue;
            }
            let incidental =
                continuation.filter(|(pointer, _)| !surface.document.captures_pointer(*pointer));
            let capture = match edge.kind {
                InputEdgeKind::PointerButton { .. }
                | InputEdgeKind::PointerLeft { .. }
                | InputEdgeKind::PointerCaptureLost { .. } => {
                    surface.document.mouse_capture_button()
                }
                _ => None,
            };
            let binding_generation = surface.binding_generation;
            let accepted = surface
                .routing
                .route_edge(edge, claimed, capture, |event, gamepad| {
                    let response = output.dispatch(
                        id,
                        &mut surface.document,
                        binding_generation,
                        event,
                        gamepad,
                    );
                    (
                        response,
                        surface.document.tree().cursor_icon(PointerId::Mouse),
                    )
                });
            let captured = if let InputEdgeKind::Touch {
                id,
                phase: TouchPhase::Started,
                ..
            } = edge.kind
            {
                let captured = surface.document.captures_pointer(PointerId::Touch(id));
                if !accepted && !captured {
                    surface.routing.forget_touch(id);
                }
                captured
            } else {
                false
            };
            if (accepted || captured) && !claimed {
                if matches!(edge.kind, InputEdgeKind::Touch { .. }) {
                    *touch_target = Some(nara_input::UiRouteToken(id.raw()));
                }
                claimed = true;
                if primary_press(&edge.kind) {
                    pressed = Some((id, edge.window, edge.seat));
                }
                if let Some((pointer, release)) = incidental
                    && !surface.document.captures_pointer(pointer)
                {
                    continues = true;
                    // Picking needs the release ray before world UI settles the capture.
                    if release {
                        continue;
                    }
                }
                input.consume_by(index, nara_input::InputConsumptionOwner::Ui);
            }
        }
        if let Some((owner, window, seat)) = pressed {
            for &id in self.order.iter().filter(|&&id| id != owner) {
                if let Some(surface) = surfaces.get_mut(&id)
                    && surface
                        .route_owner
                        .is_some_and(|(id, owner)| id.get() == window.get() && owner == seat)
                {
                    surface.document.set_focus(None);
                    surface.document.clear_seat_focus(SeatId(seat.get()));
                    output.drain(id, &mut surface.document, surface.binding_generation, None);
                }
            }
        }
        continues
    }
}

/// Ready audio clips bound to authored Fret cue names.
#[cfg(feature = "audio")]
#[derive(Default, Resource)]
pub struct UiSounds(BTreeMap<String, AudioClip>);

#[cfg(feature = "audio")]
impl UiSounds {
    pub fn insert(&mut self, name: impl Into<String>, clip: AudioClip) -> Option<AudioClip> {
        self.0.insert(name.into(), clip)
    }
}

#[derive(Debug, Message)]
pub struct UiCueEvent {
    pub ui: UiId,
    pub cue: UiCue,
    pub audio_started: bool,
}

pub(crate) fn install(app: &mut App, ui: &Ui) -> Result<(), PluginError> {
    #[cfg(feature = "audio")]
    app.init_resource::<UiSounds>()?;
    app.init_resource::<UiInputSeat>()?
        .init_resource::<UiInputSeats>()?
        .init_resource::<UiPointerState>()?
        .init_resource::<UiNavigationRepeatSettings>()?
        .init_resource::<crate::overlay::UiGlyphPrewarmQueue>()?
        .init_resource::<ScreenRoutes>()?
        .init_resource::<world::WorldUiRoutes>()?
        .add_message::<UiCueEvent>()?
        .add_systems(
            First,
            (
                route_ui.in_set(InputSet::RouteUi),
                world::route_world_ui.in_set(InputSet::RouteWorldUi),
            ),
        )?
        .add_systems(
            FrameIntent,
            (
                route_ui.in_set(InputSet::RouteUi),
                world::route_world_ui.in_set(InputSet::RouteWorldUi),
            ),
        )?;
    let world = app.world_mut()?;
    world.init_non_send::<RenderPassRegistry>();
    ui.install_overlays(world.non_send_mut::<RenderPassRegistry>().as_mut())
        .map_err(setup_error)
}

impl Ui {
    /// Registers screen, image, and world UI passes on a renderer owned by the caller.
    pub fn install_overlays(
        &self,
        passes: &mut RenderPassRegistry,
    ) -> Result<(), nara_render_core::graph::GraphError> {
        passes.register_overlay(SCREEN_UI_PASS, FretOverlay::new(self, OverlayKind::Screen))?;
        if let Err(error) = passes.register_view_overlay(
            ViewDimension::ThreeD,
            WORLD_UI_PASS,
            FretOverlay::new(self, OverlayKind::World),
        ) {
            passes.remove_overlay(SCREEN_UI_PASS);
            return Err(error);
        }
        #[cfg(feature = "ui-inspect")]
        self.overlays_installed.set(true);
        Ok(())
    }
}

impl UiDocument {
    pub(crate) fn blur_world_input(&mut self) {
        self.dispatch(InputEvent::WindowFocus(false));
        self.clear_input_focus();
    }
}

#[derive(SystemParam)]
pub(crate) struct Output<'w> {
    menus: Option<Res<'w, crate::navigation::MenuScopes>>,
    actions: MessageWriter<'w, UiActionEvent>,
    commit_origins: Option<ResMut<'w, crate::binding::CommitOrigins>>,
    cues: MessageWriter<'w, UiCueEvent>,
    rumble: ResMut<'w, nara_input::HapticsMixer>,
    #[cfg(feature = "audio")]
    sounds: Res<'w, UiSounds>,
    #[cfg(feature = "audio")]
    mixer: Option<ResMut<'w, AudioMixer>>,
}

impl Output<'_> {
    fn dispatch(
        &mut self,
        id: UiId,
        document: &mut UiDocument,
        binding_generation: u64,
        event: InputEvent,
        gamepad: Option<u64>,
    ) -> fret_core::input::InputResponse {
        let response = document.dispatch(event);
        self.drain(id, document, binding_generation, gamepad);
        response
    }

    pub(crate) fn drain(
        &mut self,
        id: UiId,
        document: &mut UiDocument,
        binding_generation: u64,
        gamepad: Option<u64>,
    ) {
        if !crate::fret_plugin::publish_actions(
            id,
            document,
            binding_generation,
            &mut self.actions,
            self.commit_origins.as_deref_mut(),
        ) {
            return;
        }
        for cue in document.drain_cues() {
            #[cfg(feature = "audio")]
            let audio_started = document
                .resources()
                .sounds
                .get(cue.cue().0.as_str())
                .or_else(|| self.sounds.0.get(cue.cue().0.as_str()))
                .is_some_and(|clip| {
                    self.mixer
                        .as_mut()
                        .is_some_and(|mixer| mixer.play_one_shot(clip, &AudioBusId::SFX).is_ok())
                });
            #[cfg(not(feature = "audio"))]
            let audio_started = false;
            if cue.source_kind() == ChangeSource::Gamepad
                && let Some(GamepadRumble::Pulse {
                    gamepad: Some(id),
                    strong,
                    weak,
                    duration,
                }) = gamepad.and_then(|gamepad| haptic_pulse(gamepad, cue.haptic()))
            {
                self.rumble
                    .submit(nara_input::HapticCommand::Play(nara_input::HapticRequest {
                        target: nara_input::HapticTarget::Device(id),
                        source: nara_input::HapticSourceId(1),
                        priority: 20,
                        strong,
                        weak,
                        duration,
                    }));
            }
            self.cues.write(UiCueEvent {
                ui: id,
                cue,
                audio_started,
            });
        }
    }
}

fn route_ui(
    ui: NonSend<Ui>,
    seats: ActiveUiSeats,
    mut input: ResMut<InputFrame>,
    windows: Query<&Window>,
    mut output: Output,
    mut routes: ResMut<ScreenRoutes>,
    authority: (
        Option<Res<BackendWindowHandles>>,
        Option<Res<WindowPresentationRequirement>>,
    ),
) {
    if input.is_resolved() {
        return;
    }
    let mut surfaces = ui.surfaces.borrow_mut();
    let mut detached = ui.detached_routes.borrow_mut();
    routes.continuations.clear();
    routes.order.clear();
    routes.has_world = surfaces
        .values()
        .any(|surface| !surface.world_presented.is_empty());
    for (&id, surface) in surfaces.iter_mut() {
        let binding_generation = surface.binding_generation;
        output.drain(id, &mut surface.document, binding_generation, None);
        let presentation = surface
            .presented
            .filter(|_| matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. }));
        let handles = authority.0.as_deref().filter(|_| authority.1.is_some());
        let owner = presentation
            .map(|frame| frame.window)
            .or(surface.screen_owner)
            .filter(|window| {
                surface.world.visible
                    && handles.is_none_or(|handles| handles.is_surface_target_active(*window))
            })
            .zip(seats.pointer_seat(id));
        if owner != surface.route_owner {
            if let Some((window, _)) = surface.route_owner {
                detached.insert(window);
                output.dispatch(
                    id,
                    &mut surface.document,
                    binding_generation,
                    InputEvent::WindowFocus(false),
                    None,
                );
            }
            surface.route_owner = owner;
            let focused = owner.is_some_and(|(window, _)| {
                windows
                    .iter()
                    .any(|candidate| candidate.id == window && candidate.focused)
            });
            surface
                .routing
                .reset(owner.map_or(seats.single.0, |(_, seat)| seat), focused);
            if focused {
                output.dispatch(
                    id,
                    &mut surface.document,
                    binding_generation,
                    InputEvent::WindowFocus(true),
                    None,
                );
            }
        }
        let Some((window, _)) = owner else { continue };
        routes.order.push(id);
        if let Some((_, receipt)) = presentation
            .zip(surface.screen_receipt)
            .filter(|(frame, r)| {
                r.stamp.frame_index == frame.frame_index
                    && r.binding == binding_generation
                    && r.layout == surface.document.settled_layout_revision()
                    && handles.is_none_or(|handles| {
                        handles
                            .current_presentation(frame.window)
                            .is_some_and(|stamp| {
                                stamp.frame_index == frame.frame_index && r.native == Some(stamp)
                            })
                    })
            })
        {
            surface.routing.begin_batch((window, Some(receipt)));
            if surface
                .routing
                .restore_endpoint(windows.iter().any(|w| w.id == window && w.focused))
            {
                output.dispatch(
                    id,
                    &mut surface.document,
                    binding_generation,
                    InputEvent::WindowFocus(true),
                    None,
                );
            }
        } else {
            surface
                .document
                .inner
                .observation
                .presentation
                .geometry_valid = false;
            surface.routing.invalidate_geometry(window, |event| {
                output.dispatch(id, &mut surface.document, binding_generation, event, None);
            });
        }
    }
    routes
        .order
        .sort_unstable_by_key(|id| std::cmp::Reverse(surfaces[id].overlay_order()));
    // A contact may change the owner of later edges. Resume at the first touch,
    // retaining the original order relative to navigation and world presses.
    input.defer_touch_routing();
    routes.deferred_from = input.edges().len();
    for index in 0..input.edges().len() {
        if navigation_edge(&input.edges()[index].kind)
            || matches!(input.edges()[index].kind, InputEdgeKind::Touch { .. })
        {
            routes.deferred_from = index;
            break;
        }
        if routes.route_edge(&mut surfaces, &mut input, &mut output, index, &mut None) {
            routes.continuations.push(index);
        }
        if routes.has_world
            && !input.is_consumed(index)
            && primary_press(&input.edges()[index].kind)
        {
            routes.deferred_from = index + 1;
            break;
        }
    }
}

fn navigation_edge(kind: &InputEdgeKind) -> bool {
    matches!(
        kind,
        InputEdgeKind::Key { .. }
            | InputEdgeKind::Text(_)
            | InputEdgeKind::Ime(_)
            | InputEdgeKind::Gamepad { .. }
    )
}

fn primary_press(kind: &InputEdgeKind) -> bool {
    matches!(
        kind,
        InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: nara_input::MouseButton::Left,
            phase: ButtonTransitionPhase::Pressed,
            ..
        } | InputEdgeKind::Touch {
            phase: TouchPhase::Started,
            ..
        }
    )
}

fn screen_continuation(kind: &InputEdgeKind) -> Option<(PointerId, bool)> {
    match *kind {
        InputEdgeKind::PointerMoved { pointer, .. } if pointer == InputPointerId::PRIMARY => {
            Some((PointerId::Mouse, false))
        }
        InputEdgeKind::PointerButton {
            pointer,
            phase: ButtonTransitionPhase::Released,
            ..
        } if pointer == InputPointerId::PRIMARY => Some((PointerId::Mouse, true)),
        InputEdgeKind::Touch {
            id,
            phase: TouchPhase::Moved,
            ..
        } => Some((PointerId::Touch(id), false)),
        InputEdgeKind::Touch {
            id,
            phase: TouchPhase::Ended,
            ..
        } => Some((PointerId::Touch(id), true)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_overlays_registers_world_ui_pass_for_manual_world_panels() {
        let ui = Ui::default();
        let mut passes = RenderPassRegistry::default();
        ui.install_overlays(&mut passes).unwrap();
        assert!(passes.overlay_ids().any(|id| id == SCREEN_UI_PASS));
        assert!(
            passes.remove_view_overlay(WORLD_UI_PASS).is_some(),
            "WORLD_UI_PASS must remain registered under wgpu even when world-ui is disabled"
        );
    }
}
