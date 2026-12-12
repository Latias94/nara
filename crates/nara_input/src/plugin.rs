use nara_app::{
    App, CoreStage, FixedPreStep, FrameCleanup, FrameCleanupSet, FrameIngress, FrameIntent,
    FrameIntentSet, Plugin, PluginError,
};
use nara_ecs::{
    Res, ResMut,
    bevy_ecs::message::Messages,
    schedule::{IntoScheduleConfigs, SystemSet},
};

use crate::{
    ActionBuffer, ActionMaps, ActionState, ActiveInputDevice, ButtonInput, DeviceCalibrations,
    FixedActionState, GamepadInput, GamepadRumble, ImeEvent, InputCapture, InputEdge, InputFrame,
    KeyCode, MouseButton, MouseWheel, PointerState, TextInput, TouchInput,
    actions::resolve_actions,
    calibration::pipeline::{CalibratedInput, calibrate_input},
    capture::capture_input,
    fixed::publish_fixed_actions,
    physical::{PhysicalInput, project_input},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum InputSet {
    /// Reads queued ingress during `First`; producers may run before this set.
    ProjectInput,
    /// Handles scoped rebinding and publishes projected device messages before UI routing.
    CaptureInput,
    /// Routes `InputFrame` before gameplay resolution. Exact steps route in `FrameIntent`.
    RouteUi,
    /// Projects unclaimed pointer edges through the displayed 3D views.
    QueryWorldPointer,
    /// Offers projected pointer edges to depth-sorted world-space UI.
    RouteWorldUi,
    /// Dispatches scene picks for pointer edges not claimed by UI.
    PickWorld,
    /// Applies device profiles to physical samples. Custom routers must consume edges before
    /// this set so claimed samples cannot affect calibrated stick or button state.
    CalibrateInput,
    /// Resolves gameplay actions in `PreUpdate` or during `FrameIntent` for exact steps.
    ResolveActions,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct InputPlugin;

pub const INPUT_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.input");
pub const INPUT_PLUGIN_DECLARATION: nara_app::PluginDeclaration =
    nara_app::PluginDeclaration::new(INPUT_PLUGIN_ID, nara_app::PluginCategory::Input);

impl Plugin for InputPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        &INPUT_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<ActionMaps>()?;
        app.init_resource::<ActionBuffer>()?;
        app.init_resource::<InputFrame>()?;
        app.init_resource::<InputCapture>()?;
        app.init_resource::<ActiveInputDevice>()?;
        app.init_resource::<PhysicalInput>()?;
        app.init_resource::<DeviceCalibrations>()?;
        app.init_resource::<CalibratedInput>()?;
        app.init_resource::<ActionState>()?;
        app.init_resource::<FixedActionState>()?;
        app.init_resource::<ButtonInput<KeyCode>>()?;
        app.init_resource::<ButtonInput<MouseButton>>()?;
        app.init_resource::<PointerState>()?;
        app.init_resource::<Messages<InputEdge>>()?;
        app.add_message::<TextInput>()?;
        app.add_message::<ImeEvent>()?;
        app.add_message::<MouseWheel>()?;
        app.add_message::<TouchInput>()?;
        app.add_message::<GamepadInput>()?;
        app.add_message::<GamepadRumble>()?;
        app.configure_sets(
            CoreStage::First,
            (
                InputSet::ProjectInput.after(FrameIngress),
                InputSet::CaptureInput,
                InputSet::RouteUi,
                InputSet::QueryWorldPointer,
                InputSet::RouteWorldUi,
                InputSet::PickWorld,
            )
                .chain(),
        )?
        .configure_sets(
            FrameIntent,
            (
                InputSet::ProjectInput,
                InputSet::CaptureInput,
                InputSet::RouteUi,
                InputSet::QueryWorldPointer,
                InputSet::RouteWorldUi,
                InputSet::PickWorld,
                InputSet::CalibrateInput,
                InputSet::ResolveActions,
            )
                .chain()
                .in_set(FrameIntentSet::Prepare),
        )?
        .add_systems(
            CoreStage::First,
            (
                project_input.in_set(InputSet::ProjectInput),
                capture_input.in_set(InputSet::CaptureInput),
            ),
        )?
        .configure_sets(
            CoreStage::PreUpdate,
            (InputSet::CalibrateInput, InputSet::ResolveActions).chain(),
        )?
        .add_systems(
            CoreStage::PreUpdate,
            (
                calibrate_input.in_set(InputSet::CalibrateInput),
                resolve_actions.in_set(InputSet::ResolveActions),
            ),
        )?
        .add_systems(
            FrameIntent,
            (
                project_input
                    .in_set(InputSet::ProjectInput)
                    .run_if(needs_input_projection),
                capture_input.in_set(InputSet::CaptureInput),
                calibrate_input.in_set(InputSet::CalibrateInput),
                resolve_actions.in_set(InputSet::ResolveActions),
            ),
        )?
        .add_systems(FixedPreStep, publish_fixed_actions)?
        .configure_sets(
            FrameCleanup,
            (InputSet::CalibrateInput, InputSet::ResolveActions)
                .chain()
                .in_set(FrameCleanupSet::Prepare),
        )?
        .add_systems(
            FrameCleanup,
            (
                calibrate_input.in_set(InputSet::CalibrateInput),
                resolve_actions.in_set(InputSet::ResolveActions),
                clear_frame.after(InputSet::ResolveActions),
            )
                .in_set(FrameCleanupSet::Prepare),
        )?;
        Ok(())
    }
}

pub(crate) fn needs_input_projection(frame: Res<InputFrame>) -> bool {
    !frame.projected
}

pub(crate) fn clear_frame(
    mut frame: ResMut<InputFrame>,
    mut calibrated: ResMut<CalibratedInput>,
    mut actions: ResMut<ActionState>,
    mut keyboard: ResMut<ButtonInput<KeyCode>>,
    mut mouse: ResMut<ButtonInput<MouseButton>>,
    mut pointers: ResMut<PointerState>,
) {
    frame.clear();
    calibrated.clear_frame();
    actions.clear_edges();
    keyboard.clear_transitions();
    mouse.clear_transitions();
    pointers.clear_deltas();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{ActionMapBuilder, ButtonTransitionPhase, InputEdgeKind};

    #[test]
    fn calibrated_edges_are_available_between_calibration_and_resolution() {
        let mut app = App::new();
        app.add_plugins(InputPlugin).unwrap();
        let mut map = ActionMapBuilder::gameplay();
        map.bind_key("jump", KeyCode::Space).unwrap();
        app.insert_resource(ActionMaps::new(map.build().unwrap()))
            .unwrap();
        app.add_systems(
            CoreStage::PreUpdate,
            (|input: Res<CalibratedInput>, actions: Res<ActionState>| {
                assert_eq!(input.edges.len(), 1);
                assert!(!actions.pressed("jump"));
            })
            .after(InputSet::CalibrateInput)
            .before(InputSet::ResolveActions),
        )
        .unwrap();
        app.world_mut()
            .unwrap()
            .write_message(InputEdge::primary(InputEdgeKind::Key {
                key: KeyCode::Space,
                phase: ButtonTransitionPhase::Pressed,
            }))
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().resource::<ActionState>().pressed("jump"));
    }
}
