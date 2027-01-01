use std::error::Error;

#[cfg(not(target_arch = "wasm32"))]
use nara::ui::core::{NodeId, UiTree};
use nara::{
    app::FrameIntent,
    asset::AssetProductRef,
    core::Mat4,
    ecs::{
        NonSendMut, With,
        bevy_ecs::message::{MessageCursor, Messages},
        schedule::IntoScheduleConfigs,
    },
    input::{ActionContext, ActionId, ActionState, InputSeatId, InputSet, VirtualActionPulse},
    prelude::*,
    ui::{
        FocusKey, FretAction, MenuFocusCoordinator, MenuFocusError, MenuFocusScope, MenuScopeId,
        Ui, UiActionEvent, UiId, UiSurfaceMode, UiValue, mount_ui_asset,
    },
    window::WindowId,
};

use crate::simulation::{PAUSE, Phase, Pulse, RESTART, RESUME, Run, TERMINAL, command_context};

use super::{TERMINAL_POSITION, TERMINAL_SIZE};

pub(crate) const VAULT_UI: &str = "0193f300-657f-7000-8000-000000000007";
pub(crate) const TERMINAL_BUTTON: &str = "activate-terminal";
pub(crate) const TERMINAL_ACTION: &str = "vault.activate-terminal";

#[derive(Resource)]
pub(crate) struct VaultUi {
    pub(crate) hud: Option<UiId>,
    pub(crate) terminal: UiId,
    last_status: Option<Status>,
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

pub(crate) fn mount_hud(world: &mut World, target: RenderTarget) -> Result<UiId, Box<dyn Error>> {
    let reference = AssetProductRef::primary(VAULT_UI.parse()?);
    Ok(mount_ui_asset(
        world,
        reference,
        "VaultHud",
        UiSurfaceMode::ScreenOverlay { target },
    )?)
}

pub(crate) fn install(app: &mut App, target: RenderTarget) -> Result<(), Box<dyn Error>> {
    let world = app.world_mut()?;
    let reference = AssetProductRef::primary(VAULT_UI.parse()?);
    let hud = target
        .window_id(None)
        .map(|_| mount_hud(world, target))
        .transpose()?;
    let terminal = mount_ui_asset(world, reference, "GateTerminal", terminal_surface())?;
    if let Some(id) = hud
        && let Some(mut doc) = world.non_send_mut::<Ui>().document_mut(id)
    {
        // Keep touches on the mission title out of the world, leaving the rest of the HUD transparent.
        doc.set_control_input_handler(|tree, data, controls, root, event| {
            use nara::ui::core::{InputEvent, PointerId};
            if let InputEvent::PointerDown {
                id: PointerId::Touch(_),
                point,
                ..
            } = event
                && tree.find_by_key(root, "run-menu").is_none()
                && let Some(plate) = tree
                    .find_by_key(root, "hud")
                    .and_then(|hud| tree.children(hud).first().copied())
                    .and_then(|panel| tree.children(panel).first().copied())
                && tree
                    .visual_bounds(plate)
                    .is_some_and(|bounds| bounds.contains(point[0], point[1]))
            {
                return nara::ui::core::InputResponse::default().with(|r| {
                    r.consumed = true;
                    r.target = Some(plate);
                });
            }
            controls.dispatch(tree, data, root, event, Default::default())
        });
    }
    world.insert_resource(VaultUi {
        hud,
        terminal,
        last_status: None,
    });
    install_systems(app)
}

pub(super) fn install_systems(app: &mut App) -> Result<(), Box<dyn Error>> {
    app.init_resource::<MenuEvents>()?
        .init_resource::<touch::Layout>()?
        // FrameIntent needs current menus for input. Update publishes changes from fixed ticks.
        .add_systems(Update, (update_status, route_menu_actions).chain())?
        .add_systems(
            First,
            (touch::layout, sync_focus, route_cancel)
                .chain()
                .after(InputSet::CaptureInput)
                .before(InputSet::RouteUi),
        )?
        .add_systems(
            FrameIntent,
            (update_status, touch::layout, sync_focus, route_cancel)
                .chain()
                .after(InputSet::CaptureInput)
                .before(InputSet::RouteUi)
                .in_set(nara::app::FrameIntentSet::Prepare),
        )?
        .add_systems(FrameIntent, route_menu_actions.in_set(InputSet::PickWorld))?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Status {
    hud: Option<UiId>,
    terminal: UiId,
    phase: Phase,
    paused: bool,
    pulse_in_flight: bool,
}

fn update_status(
    run: Res<Run>,
    pulses: Query<(), With<Pulse>>,
    mut surfaces: ResMut<VaultUi>,
    mut ui: NonSendMut<Ui>,
) {
    let status = Status {
        hud: surfaces.hud,
        terminal: surfaces.terminal,
        phase: run.phase,
        paused: run.paused,
        pulse_in_flight: !pulses.is_empty(),
    };
    if surfaces.last_status == Some(status) {
        return;
    }
    surfaces.last_status = Some(status);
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

const TERMINAL_SCOPE: MenuScopeId = MenuScopeId(1);
const OVERLAY_SCOPE: MenuScopeId = MenuScopeId(2);

pub(crate) fn sync_focus(
    run: Res<Run>,
    surfaces: Res<VaultUi>,
    mut menu: MenuFocusCoordinator,
) -> nara::ecs::bevy_ecs::error::Result {
    let window = WindowId::PRIMARY;
    let seat = InputSeatId::PRIMARY;
    let overlay = !run.simulation_active();
    if !overlay {
        menu.close(OVERLAY_SCOPE);
    }
    // Pausing disables the Fret button. Reopen it only when the new layout
    // accepts focus, as restoring a disabled bookmark leaves a focusless scope.
    if overlay || run.phase != Phase::ChargeGate {
        menu.close(TERMINAL_SCOPE);
    }
    let (id, surface, item, priority) = if overlay {
        let Some(hud) = surfaces.hud else {
            return Ok(());
        };
        (
            OVERLAY_SCOPE,
            hud,
            if run.paused { "resume" } else { "restart" },
            300,
        )
    } else if run.phase == Phase::ChargeGate {
        (TERMINAL_SCOPE, surfaces.terminal, TERMINAL_BUTTON, 200)
    } else {
        return Ok(());
    };
    if menu
        .active(window, seat)
        .is_some_and(|scope| scope.id == id || !matches!(scope.id, TERMINAL_SCOPE | OVERLAY_SCOPE))
    {
        return Ok(());
    }
    let scope = MenuFocusScope {
        id,
        surface,
        window,
        seat,
        priority,
        context: ActionContext::navigation(),
        modal: overlay,
        initial_focus: FocusKey {
            scope: "vault".into(),
            item: item.into(),
        },
        return_focus: None,
    };
    match menu.open(scope) {
        // Conditional Fret nodes become focusable after the next document preparation.
        Ok(()) | Err(MenuFocusError::InvalidFocus) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

// Both schedules can see the same retained messages. Share one cursor.
#[derive(Resource, Default)]
struct MenuEvents(MessageCursor<UiActionEvent>);

fn route_menu_actions(
    run: Res<Run>,
    surfaces: Res<VaultUi>,
    mut cursor: ResMut<MenuEvents>,
    actions: Res<Messages<UiActionEvent>>,
    mut action_state: ResMut<ActionState>,
) {
    for event in cursor.0.read(&actions) {
        if !matches!(event.action, FretAction::Trigger { .. }) {
            continue;
        }
        let action = match event.name.as_deref() {
            Some(TERMINAL_ACTION)
                if event.ui == surfaces.terminal
                    && run.phase == Phase::ChargeGate
                    && !run.paused =>
            {
                TERMINAL
            }
            Some("vault.resume") if Some(event.ui) == surfaces.hud && run.paused => RESUME,
            Some("vault.restart") if Some(event.ui) == surfaces.hud && !run.simulation_active() => {
                RESTART
            }
            _ => continue,
        };
        if let Ok(action_id) = ActionId::new(action) {
            action_state.pulse(
                VirtualActionPulse::new(InputSeatId::PRIMARY, action_id)
                    .with_context(command_context()),
            );
        }
    }
}

pub(crate) mod touch;

// Claim Cancel before Fret consumes it. A resume pulse is idempotent even
// if the HUD also emits its resume action before the next fixed tick.
fn route_cancel(
    run: Res<Run>,
    mut frame: ResMut<nara::input::InputFrame>,
    mut state: ResMut<ActionState>,
) {
    use nara::input::{InputConsumptionOwner, NavigationAction, NavigationSample};
    if frame.is_resolved() || run.phase == Phase::Won {
        return;
    }
    for i in 0..frame.edges().len() {
        if frame.edges()[i].seat == InputSeatId::PRIMARY
            && frame.edges()[i].window == nara::input::InputWindowId::PRIMARY
            && !frame.is_consumed(i)
            && frame.navigation_sample(i)
                == Some(NavigationSample::Button(NavigationAction::Cancel))
        {
            frame.consume_by(i, InputConsumptionOwner::Ui);
            state.pulse(
                VirtualActionPulse::new(
                    InputSeatId::PRIMARY,
                    ActionId::new(if run.paused { RESUME } else { PAUSE }).unwrap(),
                )
                .with_context(command_context()),
            );
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
