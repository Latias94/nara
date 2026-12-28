//! Seat-local menu transactions. Use MenuFocusCoordinator as a main-thread system parameter.
mod coordinator;
mod restoration;
use crate::UiId;
pub use coordinator::MenuFocusCoordinator;
pub(crate) use coordinator::MenuScopes;
use nara_input::{ActionContext, InputSeatId};
use nara_window::WindowId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MenuScopeId(pub u64);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusKey {
    pub scope: String,
    pub item: String,
}
#[derive(Clone, Debug)]
pub struct MenuFocusScope {
    pub id: MenuScopeId,
    pub window: WindowId,
    pub seat: InputSeatId,
    pub surface: UiId,
    pub context: ActionContext,
    pub priority: i32,
    pub initial_focus: FocusKey,
    pub return_focus: Option<FocusKey>,
    pub modal: bool,
}
#[derive(Debug, thiserror::Error)]
pub enum MenuFocusError {
    #[error("menu scope is already open")]
    Duplicate,
    #[error("surface is not mounted")]
    MissingSurface,
    #[error("initial focus is missing or ineligible")]
    InvalidFocus,
    #[error("modal context cannot block gameplay")]
    InvalidModal,
    #[error(transparent)]
    Context(#[from] nara_input::ActionMapError),
}
pub(crate) fn install(app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
    use nara_ecs::IntoScheduleConfigs;
    use nara_input::InputSet;
    let cleanup = || {
        coordinator::cleanup
            .after(crate::ui_overlay::sync_overlays)
            .after(InputSet::CaptureInput)
            .before(InputSet::RouteUi)
    };
    app.init_resource::<MenuScopes>()?
        .init_resource::<crate::UiCausalState>()?
        .add_systems(
            nara_app::FrameCleanup,
            crate::causality::publish
                .after(coordinator::cleanup)
                .before(nara_app::FrameCleanupSet::AdvanceMessages),
        )?
        .add_systems(nara_app::CoreStage::First, cleanup())?
        .add_systems(
            nara_app::FrameIntent,
            cleanup().in_set(nara_app::FrameIntentSet::Prepare),
        )?
        .add_systems(
            nara_app::FrameCleanup,
            coordinator::cleanup
                .after(nara_app::FrameCleanupSet::Prepare)
                .before(nara_app::FrameCleanupSet::AdvanceMessages),
        )?;
    Ok(())
}
#[cfg(test)]
#[path = "../../tests/unit/game_focus.rs"]
mod game_focus;
#[cfg(test)]
#[path = "../../tests/unit/touch_ownership.rs"]
mod touch_ownership;
