use std::error::Error;

#[cfg(not(target_arch = "wasm32"))]
use nara::ui::core::{NodeId, UiTree};
use nara::{
    core::Mat4,
    ecs::{
        Local, NonSendMut, With,
        bevy_ecs::message::{MessageReader, MessageWriter},
    },
    input::{ButtonTransitionPhase, InputEdge, InputEdgeKind},
    prelude::*,
    ui::{
        FretAction, Ui, UiActionEvent, UiDocument, UiId, UiSurfaceMode, UiValue, parse_blueprint,
    },
};

use crate::simulation::{Phase, Pulse, Run};

use super::{TERMINAL_POSITION, TERMINAL_SIZE};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const TERMINAL_BUTTON: &str = "activate-terminal";
pub(crate) const TERMINAL_ACTION: &str = "vault.activate-terminal";

#[derive(Resource)]
pub(crate) struct VaultUi {
    pub(crate) hud: Option<UiId>,
    pub(crate) terminal: UiId,
}

pub(crate) fn terminal_surface() -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform: Mat4::from_translation(TERMINAL_POSITION),
        size_meters: TERMINAL_SIZE,
        resolution: Extent2d {
            width: 320,
            height: 160,
        },
        double_sided: false,
        depth_test: true,
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn authored_node(tree: &UiTree, root: NodeId, key: &str) -> Option<NodeId> {
    if tree.key(root) == Some(key) {
        return Some(root);
    }
    tree.children(root)
        .iter()
        .find_map(|&child| authored_node(tree, child, key))
}

pub(super) fn install(app: &mut App, target: RenderTarget) -> Result<(), Box<dyn Error>> {
    let blueprint = parse_blueprint(include_str!("vault.fret"))?;
    let hud = target
        .window_id(None)
        .map(|_| UiDocument::new(blueprint.clone(), "VaultHud"))
        .transpose()?;
    let terminal = UiDocument::new(blueprint, "GateTerminal")?;

    let world = app.world_mut()?;
    let mut ui = world
        .get_non_send_mut::<Ui>()
        .ok_or("install the UI plugin before the Relay Vault presentation")?;
    let hud = hud.map(|document| ui.mount(document, UiSurfaceMode::ScreenOverlay { target }));
    let terminal = ui.mount(terminal, terminal_surface());
    world.insert_resource(VaultUi { hud, terminal });
    app.add_systems(Update, (update_status, route_menu_actions))?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Status {
    phase: Phase,
    paused: bool,
    pulse_in_flight: bool,
}

fn update_status(
    run: Res<Run>,
    pulses: Query<(), With<Pulse>>,
    surfaces: Res<VaultUi>,
    mut ui: NonSendMut<Ui>,
    mut last: Local<Option<Status>>,
) {
    let status = Status {
        phase: run.phase,
        paused: run.paused,
        pulse_in_flight: !pulses.is_empty(),
    };
    if *last == Some(status) {
        return;
    }
    *last = Some(status);
    let phase = match status.phase {
        Phase::FindCell => "locked",
        Phase::ChargeGate => "charge",
        Phase::Escape => "open",
        Phase::Won => "won",
    };
    for id in std::iter::once(surfaces.terminal).chain(surfaces.hud) {
        let Some(mut document) = ui.document_mut(id) else {
            continue;
        };
        let data = document.data_mut();
        for (path, value) in [
            ("vault.phase", UiValue::Str(phase.into())),
            ("vault.paused", UiValue::Bool(status.paused)),
            (
                "vault.pulse_in_flight",
                UiValue::Bool(status.pulse_in_flight),
            ),
        ] {
            let path = data.path(path);
            let _ = data.set(path, value);
        }
    }
}

fn route_menu_actions(
    run: Res<Run>,
    fixed: Res<FixedTime>,
    surfaces: Res<VaultUi>,
    mut actions: MessageReader<UiActionEvent>,
    mut input: MessageWriter<InputEdge>,
    mut pressed: Local<Option<(KeyCode, u64)>>,
) {
    let tick = fixed.tick();
    if let Some((key, started)) = *pressed
        && tick != started
    {
        input.write(InputEdge::primary(InputEdgeKind::Key {
            key,
            phase: ButtonTransitionPhase::Released,
        }));
        *pressed = None;
    }
    for event in actions.read() {
        if pressed.is_some() || !matches!(event.action, FretAction::Trigger { .. }) {
            continue;
        }
        let key = match event.name.as_deref() {
            Some(TERMINAL_ACTION)
                if event.ui == surfaces.terminal
                    && run.phase == Phase::ChargeGate
                    && !run.paused =>
            {
                KeyCode::KeyF
            }
            Some("vault.resume") if Some(event.ui) == surfaces.hud && run.paused => KeyCode::Escape,
            Some("vault.restart")
                if Some(event.ui) == surfaces.hud && (run.paused || run.phase == Phase::Won) =>
            {
                KeyCode::KeyR
            }
            _ => continue,
        };
        // Keep the synthetic key held across frames that do not advance the simulation.
        input.write(InputEdge::primary(InputEdgeKind::Key {
            key,
            phase: ButtonTransitionPhase::Pressed,
        }));
        *pressed = Some((key, tick));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
