//! Code-first game UI, Taffy layout, and Parley/Swash text.

#[cfg(feature = "wgpu")]
pub mod hud;
pub mod kernel;
pub mod text;

#[cfg(feature = "runtime")]
mod components;
#[cfg(feature = "runtime")]
mod interaction;
#[cfg(feature = "runtime")]
mod plugin;
#[cfg(feature = "runtime")]
mod primary_surface_metrics;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
mod text_input;
#[cfg(feature = "runtime")]
mod widgets;

pub use kernel::{
    UiActionId, UiAlign, UiBorder, UiBrush, UiColor, UiColorRole, UiCornerRadii, UiDimension,
    UiEdges, UiFlexDirection, UiFlexWrap, UiImageId, UiImageRegion, UiJustify, UiLayer,
    UiNineSlice, UiOverflow, UiPositionMode, UiPresentationReceipt, UiSafeAreaInsets,
    UiSemanticRole, UiSize, UiStyle, UiStyleError, UiSurfaceContentTransform,
    UiSurfaceContentTransformError, UiSurfaceId, UiTextAlignment, UiTextOverflow, UiThemePalette,
};
pub use text::{FontFace, FontFaceError};

#[cfg(feature = "runtime")]
pub use components::{
    UiButton, UiButtonVisuals, UiImeCaret, UiNode, UiRoot, UiRuntimeKey, UiSemantics, UiText,
    UiTheme, UiVisual,
};
#[cfg(feature = "runtime")]
pub use interaction::{
    UiActionEvent, UiActivationSource, is_focus_action_button, is_focus_action_key,
};
#[cfg(feature = "runtime")]
pub use plugin::{FontFaceLoader, UI_PLUGIN_DECLARATION, UI_PLUGIN_ID, UiPlugin, plugin};
#[cfg(feature = "runtime")]
pub use primary_surface_metrics::UiPrimarySurfaceMetrics;
#[cfg(feature = "runtime")]
pub use runtime::set_ui_fallback_fonts;
#[cfg(feature = "runtime")]
pub use runtime::{
    UiAdapterDiagnostics, UiAdapterError, UiSurfaceAvailability, UiSurfaceEndpoint,
    UiSurfaceRetirement, UiSurfaceSlot, UiSurfaceSlotError, UiSurfaceSlotSnapshot,
    UiSurfaceSuspension, UiSurfaceSuspensionReason, active_ui_surface_slots, install_ui_surface,
    latest_presented_ui_frame, restore_ui_surface, retire_ui_surface, suspend_ui_surface,
    ui_candidate_frame, ui_candidate_frames, ui_surface_focus_mode, ui_surface_slot_snapshots,
    update_ui_surface_slot,
};
#[cfg(feature = "runtime")]
pub use text_input::UiTextInput;
#[cfg(feature = "runtime")]
pub use widgets::{
    UiBackAction, UiFocusMode, UiOptionPicker, UiProgressBar, UiScrollAxis, UiScrollView, UiSlider,
    UiToggle, UiWidgetEvent,
};

/// Font and publication data for presenters of compiled frames.
#[cfg(feature = "runtime")]
pub mod presentation {
    pub use crate::runtime::{
        UiCursorHint, UiWindowInput, clear_presented_ui_frame, publish_presented_frame,
        ui_font_face, ui_font_faces, ui_surface_window_input, withdraw_presented_ui_frame,
    };
}

/// Components and styling for game HUDs.
#[cfg(feature = "runtime")]
pub mod prelude {
    pub use crate::{
        UiActionEvent, UiActionId, UiActivationSource, UiAlign, UiBackAction, UiBorder, UiBrush,
        UiButton, UiButtonVisuals, UiColor, UiColorRole, UiCornerRadii, UiDimension, UiEdges,
        UiFlexDirection, UiFlexWrap, UiFocusMode, UiImageId, UiImageRegion, UiJustify, UiLayer,
        UiNineSlice, UiNode, UiOptionPicker, UiOverflow, UiPlugin, UiPositionMode, UiProgressBar,
        UiRoot, UiRuntimeKey, UiScrollAxis, UiScrollView, UiSemanticRole, UiSemantics, UiSlider,
        UiStyle, UiText, UiTextAlignment, UiTextInput, UiTextOverflow, UiTheme, UiThemePalette,
        UiToggle, UiVisual, UiWidgetEvent,
    };
}

/// Immutable layout and paint data for presenters.
pub mod advanced {
    pub use crate::kernel::{UiFrame, UiKey, UiPaintPrimitive};
    #[cfg(feature = "runtime")]
    pub use crate::{
        UiAdapterDiagnostics, UiAdapterError, UiPresentationReceipt, UiPrimarySurfaceMetrics,
        UiSurfaceAvailability, UiSurfaceEndpoint, UiSurfaceId, UiSurfaceSlot,
        UiSurfaceSlotSnapshot, active_ui_surface_slots, latest_presented_ui_frame,
        ui_candidate_frame, ui_candidate_frames,
    };
}
