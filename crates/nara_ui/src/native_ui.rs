use std::collections::BTreeMap;

use fret_core::{ChangeSource, InputEvent, PointerId, UiAction, input::UiCue};
use nara_app::{App, CoreStage::First, FrameIntent, PluginError};
use nara_audio::{AudioBusId, AudioClip, AudioMixer};
use nara_ecs::{
    DetectChangesMut, IntoScheduleConfigs, NonSend, Query, Res, ResMut, Resource, SystemParam,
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
    Window, WindowCursorHint, WindowImeClient, WindowImeState,
    backend::{BackendWindowHandles, WindowPresentationRequirement},
};

use crate::{
    Ui, UiDocument, UiId, UiSurfaceMode,
    fret_plugin::setup_error,
    input_route::haptic_pulse,
    overlay::{FretOverlay, OverlayKind},
    surface::UiActionEvent,
};

mod world;

pub const SCREEN_UI_PASS: PassId = PassId("fret.ui.screen");
pub const WORLD_UI_PASS: PassId = PassId("fret.ui.world");

/// Chooses the game input seat that owns the mounted UI.
#[derive(Debug, Default, Clone, Copy, Resource)]
pub struct UiInputSeat(pub InputSeatId);

/// HUD hits which may belong to a pointer already captured by a world document.
#[derive(Default, Resource)]
struct UncapturedScreenEdges(Vec<usize>);

/// Ready audio clips bound to authored Fret cue names.
#[derive(Default, Resource)]
pub struct UiSounds(BTreeMap<String, AudioClip>);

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
    app.init_resource::<UiInputSeat>()?
        .init_resource::<UiSounds>()?
        .init_resource::<UncapturedScreenEdges>()?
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
        Ok(())
    }
}

impl UiDocument {
    pub(crate) fn blur_world_input(&mut self) {
        self.dispatch(InputEvent::WindowFocus(false));
        // Fret retains the focused node across native window deactivation.
        self.set_focus(None);
    }
}

#[derive(SystemParam)]
struct Output<'w> {
    actions: MessageWriter<'w, UiActionEvent>,
    cues: MessageWriter<'w, UiCueEvent>,
    rumble: MessageWriter<'w, GamepadRumble>,
    sounds: Res<'w, UiSounds>,
    mixer: Option<ResMut<'w, AudioMixer>>,
}

impl Output<'_> {
    fn dispatch(
        &mut self,
        id: UiId,
        document: &mut UiDocument,
        event: InputEvent,
        gamepad: Option<u64>,
    ) -> fret_core::input::InputResponse {
        let response = document.dispatch(event);
        self.drain(id, document, gamepad);
        response
    }

    fn drain(&mut self, id: UiId, document: &mut UiDocument, gamepad: Option<u64>) {
        for action in document.drain_actions() {
            let name = match &action {
                UiAction::Trigger { action, .. } => {
                    document.data().action_interner().resolve(*action)
                }
                UiAction::SetPath { path, .. } => document
                    .data()
                    .resolve_path(document.data().row_source_path(*path)),
                _ => None,
            }
            .map(str::to_owned);
            self.actions.write(UiActionEvent {
                ui: id,
                action,
                name,
            });
        }
        for cue in document.drain_cues() {
            let sound = document
                .resources()
                .sounds
                .get(cue.cue.0.as_str())
                .or_else(|| self.sounds.0.get(cue.cue.0.as_str()));
            let audio_started = sound.is_some_and(|clip| {
                self.mixer
                    .as_mut()
                    .is_some_and(|mixer| mixer.play_one_shot(clip, &AudioBusId::SFX).is_ok())
            });
            if cue.source_kind == ChangeSource::Gamepad
                && let Some(command) = gamepad.and_then(|gamepad| haptic_pulse(gamepad, cue.haptic))
            {
                self.rumble.write(command);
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
    seat: Res<UiInputSeat>,
    mut input: ResMut<InputFrame>,
    mut windows: Query<(
        &Window,
        &mut WindowCursorHint,
        &mut WindowImeState,
        &mut WindowImeClient,
    )>,
    mut output: Output,
    mut uncaptured: ResMut<UncapturedScreenEdges>,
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
    uncaptured.0.clear();
    let has_world = surfaces
        .values()
        .any(|surface| !surface.world_presented.is_empty());
    for (&id, surface) in surfaces.iter_mut().rev() {
        output.drain(id, &mut surface.document, None);
        let presentation = surface
            .presented
            .filter(|_| matches!(surface.mode, UiSurfaceMode::ScreenOverlay { .. }));
        let handles = authority.0.as_deref().filter(|_| authority.1.is_some());
        let owner = presentation
            .map(|frame| frame.window)
            .or(surface.screen_owner)
            .filter(|window| {
                handles.is_none_or(|handles| handles.is_surface_target_active(*window))
            })
            .map(|window| (window, seat.0));
        if owner != surface.route_owner {
            if let Some((window, _)) = surface.route_owner {
                detached.insert(window);
                output.dispatch(
                    id,
                    &mut surface.document,
                    InputEvent::WindowFocus(false),
                    None,
                );
            }
            surface.route_owner = owner;
            let focused = owner.is_some_and(|(window, _)| {
                windows
                    .iter()
                    .any(|(candidate, ..)| candidate.id == window && candidate.focused)
            });
            surface.routing.reset(seat.0, focused);
            if focused {
                output.dispatch(
                    id,
                    &mut surface.document,
                    InputEvent::WindowFocus(true),
                    None,
                );
            }
        }
        if let Some(frame) = presentation.filter(|frame| {
            handles.is_none_or(|handles| {
                handles
                    .current_presentation(frame.window)
                    .is_some_and(|stamp| stamp.frame_index == frame.frame_index)
            })
        }) {
            surface
                .routing
                .begin_batch((frame.window, frame.frame_index));
        } else if let Some((window, _)) = owner {
            surface.routing.invalidate_geometry(window, |event| {
                output.dispatch(id, &mut surface.document, event, None);
            });
        }
    }
    for index in 0..input.edges().len() {
        let mut claimed = input.is_consumed(index);
        let continuation = screen_continuation(&input.edges()[index].kind).filter(|_| has_world);
        for (&id, surface) in surfaces.iter_mut().rev() {
            if surface.route_owner.is_none() {
                continue;
            }
            let edge = &input.edges()[index];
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
            if surface
                .routing
                .route_edge(edge, claimed, capture, |event, gamepad| {
                    let response = output.dispatch(id, &mut surface.document, event, gamepad);
                    (
                        response,
                        surface.document.tree().cursor_icon(PointerId::Mouse),
                    )
                })
                && !claimed
            {
                claimed = true;
                if let Some((pointer, release)) = incidental
                    && !surface.document.captures_pointer(pointer)
                {
                    uncaptured.0.push(index);
                    // Picking needs the release ray before world UI settles the capture.
                    if release {
                        continue;
                    }
                }
                input.consume(index);
            }
        }
    }
    for (window, mut hint, mut ime, mut client) in &mut windows {
        let mut cursor = WindowCursorHint::Inherit;
        let mut previous = WindowCursorHint::Inherit;
        let mut changed = false;
        let mut owns_ime = false;
        let mut text_client = None;
        for surface in surfaces.values_mut().rev() {
            if surface
                .route_owner
                .is_none_or(|(window_id, _)| window_id != window.id)
            {
                continue;
            }
            owns_ime = true;
            if text_client.is_none() {
                text_client = crate::overlay::ime_state(surface);
            }
            if let Some(value) = surface.routing.take_cursor() {
                changed = true;
                if cursor == WindowCursorHint::Inherit {
                    cursor = value;
                }
            }
            if previous == WindowCursorHint::Inherit {
                previous = surface.routing.cursor();
            }
        }
        if owns_ime || detached.contains(&window.id) {
            let (intent, owner) = text_client.unwrap_or_default();
            ime.set_if_neq(intent);
            client.set_if_neq(owner);
        }
        if detached.contains(&window.id) {
            hint.set_if_neq(previous);
        } else if changed {
            hint.set_if_neq(cursor);
        }
    }
    detached.clear();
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
