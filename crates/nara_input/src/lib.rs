//! Raw physical input, per-device calibration, and gameplay action mapping.

mod action_types;
mod actions;
mod active_device;
mod axis;
mod binding;
mod buffer;
mod calibration;
mod capture;
#[cfg(test)]
mod context_tests;
mod control;
mod definition;
mod devices;
mod events;
mod fixed;
mod gamepad;
mod haptics;
pub use haptics::*;
mod keys;
#[cfg(all(
    feature = "gamepad",
    any(
        windows,
        target_os = "linux",
        target_os = "macos",
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
mod native_gamepad;
mod navigation;
mod prompt;
mod trace;
pub use actions::evaluation::*;
pub use navigation::*;
pub use prompt::*;
pub use trace::*;
mod overrides;
mod physical;
mod plugin;
mod relative;
#[cfg(feature = "replay")]
pub mod replay;
mod rumble;
mod settings;
mod state;
mod telemetry;
mod trigger;
mod virtual_controls;
pub use telemetry::*;
pub use virtual_controls::*;

/// Identifier used by both static bindings and dynamic context layers.
pub use action_types::ActionContext as InputContextId;
pub use action_types::{
    ActionContext, ActionId, ActionIdError, ActionPhase, ActionValue, BindingId, InputBinding,
    MouseAxis,
};
pub use actions::{ActionEdge, ActionSeat, ActionState, VirtualActionPulse};
pub use active_device::{ActiveInputDevice, InputDeviceKind};
pub use axis::{AxisDeadZone, AxisValue, AxisValueError, RadialDeadZone};
pub use binding::{ActionBinding, ActionTransform, ActionValueKind, Axis2dBinding, AxisDirection};
pub use buffer::{ActionBuffer, ActionBufferSnapshot};
pub use calibration::pipeline::CalibratedInput;
pub use calibration::{
    CalibrationError, DeadZoneShape, DeviceCalibrationKey, DeviceCalibrationProfile,
    DeviceCalibrations, PointerCalibration, StickCalibration, StickCalibrationSession,
    TriggerCalibration,
};
pub use capture::{CaptureDevices, CapturePolicy, InputCapture, InputCaptureResult};
pub use definition::ActionMapLimits as InputLimits;
pub use definition::{
    ActionContextDefinition, ActionMapBindings, ActionMapBuilder, ActionMapCompileCost,
    ActionMapDefinition, ActionMapError, ActionMapLimitKind, ActionMapLimits, MAX_ACTION_BINDINGS,
    MAX_ACTION_CONTEXTS, MAX_ACTION_IDENTIFIER_BYTES, MAX_BINDINGS_PER_INPUT, RebindPolicy,
};
pub use devices::{
    ImeEvent, ImeEventKind, MouseWheel, MouseWheelUnit, TextInput, TouchInput, TouchPhase,
};
pub use events::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputFrame, InputPointerId, InputSeatId,
    InputWindowEvent, InputWindowId, KeyboardContext, MouseButton,
};
pub use fixed::{
    FixedActionState, FixedBufferReset, FixedInputError, FixedInputOverride, MAX_FIXED_EDGES,
    MAX_FIXED_HELD_ACTIONS, PendingInputLimitExceeded, RecordedActionProgress, RecordedActions,
    RecordedActionsError, RecordedHeldAction, predict_next_tick_input,
};
pub use gamepad::{GamepadAxis, GamepadButton, GamepadInput, GamepadInputKind, GamepadLayout};
pub use keys::KeyCode;
#[cfg(all(
    feature = "gamepad",
    any(
        windows,
        target_os = "linux",
        target_os = "macos",
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub use native_gamepad::{
    GAMEPAD_PLUGIN_ID, GamepadAssignmentError, GamepadDevice, GamepadDeviceToken, GamepadDevices,
    GamepadPlugin, GamepadRoute,
};
pub use overrides::{
    BindingOverride, InputSettingsRecovery, OverrideRejection, RebindOverrideRecovery,
    RebindOverrides, RejectedInputSetting,
};
pub use physical::{ButtonInput, ButtonTransition, PointerState};
pub use plugin::{INPUT_PLUGIN_DECLARATION, INPUT_PLUGIN_ID, InputPlugin, InputSet};
pub use rumble::{GamepadRumble, MAX_GAMEPAD_RUMBLE_DURATION};
pub use settings::*;
pub use state::{
    ActionMap, ActionMapInstallError, ActionMaps, InputCancellationBarrier, InputContextLayer,
    InputContextStack, InputContextToken, MAX_SEAT_ACTION_MAPS, ModalPolicy,
};
pub use trigger::{ActionTrigger, PausePolicy};

/// Actions, physical controls, and the systems and events used by games.
pub mod prelude {
    pub use crate::HapticCapability;
    pub use crate::haptics::*;
    #[cfg(feature = "replay")]
    pub use crate::replay::{FixedInputReplay, FixedInputReplayPlugin, ReplayError, ReplayLog};
    pub use crate::settings::*;
    pub use crate::virtual_controls::*;
    pub use crate::{
        ActionBinding, ActionBuffer, ActionContext, ActionContextDefinition, ActionEdge, ActionId,
        ActionIdError, ActionMap, ActionMapBuilder, ActionMapDefinition, ActionMapError,
        ActionMapInstallError, ActionMapLimits, ActionMaps, ActionPhase, ActionSeat, ActionState,
        ActionTransform, ActionTrigger, ActionValue, ActionValueKind, ActiveInputDevice,
        Axis2dBinding, AxisDeadZone, AxisDirection, AxisValue, BindingId, BindingOverride,
        ButtonInput, ButtonTransition, ButtonTransitionPhase, CalibratedInput, CalibrationError,
        DeadZoneShape, DeviceCalibrationKey, DeviceCalibrationProfile, DeviceCalibrations,
        FixedActionState, FixedBufferReset, GamepadAxis, GamepadButton, GamepadInput,
        GamepadInputKind, GamepadLayout, GamepadRumble, ImeEvent, ImeEventKind, InputBinding,
        InputCapture, InputCaptureResult, InputContextId, InputContextLayer, InputContextStack,
        InputContextToken, InputDeviceKind, InputEdge, InputEdgeKind, InputFrame, InputPlugin,
        InputPointerId, InputSeatId, InputSet, InputWindowEvent, InputWindowId, KeyCode,
        KeyboardContext, ModalPolicy, MouseAxis, MouseButton, MouseWheel, MouseWheelUnit,
        PausePolicy, PointerCalibration, PointerState, RadialDeadZone, RebindOverrides,
        RebindPolicy, StickCalibration, StickCalibrationSession, TextInput, TouchInput, TouchPhase,
        TriggerCalibration, VirtualActionPulse,
    };
    pub use crate::{
        BindingCandidate, BindingEvaluator, BindingPurpose, BindingQuery, BindingRevision,
        CaptureDevices, CapturePolicy, ConfirmConvention, EffectiveBinding,
        InputCancellationBarrier, InputCausalState, InputConsumptionOwner, InputCorrelationLedger,
        InputSettingsRecovery, InputTrace, InputTraceRecord, InputTraceStage, NavigationAction,
        NavigationSample, OverrideRejection, PromptAlternative, PromptDevice, PromptFamily,
        PromptPart, PromptResolver, RejectedInputSetting, ResolvedPrompt,
    };
    #[cfg(all(
        feature = "gamepad",
        any(
            windows,
            target_os = "linux",
            target_os = "macos",
            all(target_arch = "wasm32", target_os = "unknown")
        )
    ))]
    pub use crate::{GamepadDevice, GamepadDevices, GamepadPlugin, GamepadRoute};
}
