use nara_app::{
    App, CoreStage, FixedPreStep, FrameCleanup, FrameCleanupSet, FrameIngress, FrameIntent,
    FrameIntentSet, Plugin, PluginError,
};
use nara_ecs::{
    Res, ResMut,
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
    RouteVirtualControls,
    /// Projects unclaimed pointer edges through the displayed 3D views.
    QueryWorldPointer,
    /// Offers projected pointer edges to depth-sorted world-space UI.
    RouteWorldUi,
    /// Dispatches scene picks for pointer edges not claimed by UI.
    PickWorld,
    /// Applies device profiles to physical samples in `PreUpdate`, `FrameIntent`, or `FrameCleanup`.
    /// Custom routers must consume edges before this set so claimed samples cannot affect
    /// calibrated stick or button state.
    CalibrateInput,
    /// Resolves gameplay actions after calibration, including in `FrameCleanup` during pause.
    ResolveActions,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct InputPlugin;

pub const INPUT_PLUGIN_ID: nara_app::PluginId = nara_app::PluginId::new("nara.input");
pub const INPUT_PLUGIN_DECLARATION: nara_app::PluginDeclaration =
    nara_app::PluginDeclaration::new(INPUT_PLUGIN_ID, nara_app::PluginCategory::Input)
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable);

impl Plugin for InputPlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        &INPUT_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        #[cfg(feature = "replay")]
        app.on_fixed_commit(crate::fixed::commit_buffer_clear);
        app.init_resource::<crate::HapticsMixer>()?;
        app.add_systems(
            FixedPreStep,
            crate::haptics::fence_tick.before(publish_fixed_actions),
        )?;
        app.add_systems(
            FrameCleanup,
            (crate::haptics::fence_tick, crate::haptics::finish)
                .chain()
                .after(resolve_actions)
                .before(clear_frame),
        )?;
        app.init_resource::<ActionMaps>()?;
        app.init_resource::<ActionBuffer>()?;
        app.init_resource::<InputFrame>()?;
        app.init_resource::<crate::VirtualControls>()?;
        app.init_resource::<crate::InputCausalState>()?;
        app.init_resource::<crate::InputTrace>()?;
        app.init_resource::<crate::trace::InputParents>()?;
        app.init_resource::<crate::InputCorrelationLedger>()?;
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
        app.add_message::<InputEdge>()?;
        app.add_message::<TextInput>()?;
        app.add_message::<ImeEvent>()?;
        app.add_message::<MouseWheel>()?;
        app.add_message::<TouchInput>()?;
        app.add_message::<GamepadInput>()?;
        app.add_message::<GamepadRumble>()?;
        // Route one ordered batch. Normal frames enter through First, exact steps
        // through Prepare. A paused host can defer the final commit until cleanup.
        let arbitration = (
            InputSet::ProjectInput,
            InputSet::CaptureInput,
            InputSet::RouteUi,
            InputSet::RouteVirtualControls,
            InputSet::QueryWorldPointer,
            InputSet::RouteWorldUi,
            InputSet::PickWorld,
        );
        let ingress = || {
            (
                crate::haptics::begin
                    .in_set(InputSet::ProjectInput)
                    .before(project_input),
                apply_input_policy
                    .in_set(InputSet::ProjectInput)
                    .before(project_input),
                project_input.in_set(InputSet::ProjectInput),
                capture_input.in_set(InputSet::CaptureInput),
                crate::virtual_controls::route.in_set(InputSet::RouteVirtualControls),
            )
        };
        app.configure_sets(CoreStage::First, arbitration.chain().after(FrameIngress))?
            .configure_sets(
                FrameIntent,
                arbitration
                    .chain()
                    .in_set(FrameIntentSet::Prepare)
                    .run_if(needs_input_projection),
            )?
            .configure_sets(
                FrameIntent,
                (
                    InputSet::CalibrateInput.after(InputSet::PickWorld),
                    InputSet::ResolveActions,
                )
                    .chain()
                    .in_set(FrameIntentSet::Prepare),
            )?
            .add_systems(CoreStage::First, ingress())?
            .add_systems(FrameIntent, ingress())?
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
                    (crate::trace::summarize, clear_frame)
                        .chain()
                        .after(crate::haptics::finish)
                        .after(InputSet::ResolveActions),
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

fn apply_input_policy(
    pause: Res<nara_app::EffectivePauseState>,
    policy: Res<nara_app::PausePolicy>,
    time: Res<nara_app::RealTime>,
    start: Option<Res<nara_app::FrameExecutionStart>>,
    mut maps: ResMut<ActionMaps>,
) {
    let block = pause.block_input.then_some(policy.mode);
    if !start.is_some_and(|s| s.frame() == time.frame && s.is_historical())
        && maps.input_block != block
    {
        maps.block_live_input(block);
    }
}
