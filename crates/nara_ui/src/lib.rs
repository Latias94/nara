//! Fret documents, game surfaces, input, and asset delivery on the Nara runtime.

#![forbid(unsafe_code)]

#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
pub mod authoring;
#[cfg(feature = "runtime")]
pub mod binding;
#[cfg(feature = "fret-assets")]
mod bundle;
#[cfg(feature = "debug-hud")]
pub mod debug_hud;
#[cfg(feature = "runtime")]
mod document;
#[cfg(feature = "font")]
mod font;
#[cfg(feature = "runtime")]
mod fret_plugin;
#[cfg(feature = "wgpu")]
mod input_route;
#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
mod kit;
#[cfg(feature = "runtime")]
mod mounted_asset;
#[cfg(feature = "wgpu")]
mod native_ui;
#[cfg(feature = "wgpu")]
mod overlay;
#[cfg(feature = "runtime")]
mod surface;
#[cfg(feature = "runtime")]
mod ui_overlay;
#[cfg(feature = "runtime")]
mod world_ui;

#[cfg(all(test, feature = "runtime"))]
#[path = "../tests/support/document.rs"]
pub(crate) mod test_support;

#[cfg(feature = "runtime")]
extern crate self as nara_ui;

#[cfg(feature = "debug-hud")]
pub use debug_hud::UiDebugHudPlugin;
#[cfg(feature = "font")]
pub use font::{FontFace, FontFaceError, FontFaceId, MAX_FONT_CONTAINER_BYTES};
#[cfg(feature = "a11y")]
pub use fret_a11y as a11y;
#[cfg(any(feature = "runtime", feature = "fret-authoring"))]
pub use fret_base as base;
#[cfg(feature = "debug-hud")]
pub use fret_devtools as devtools;
#[cfg(feature = "runtime")]
pub use {
    binding::UiBindable,
    document::UiDocument,
    font::FontFaceLoader,
    fret_core::{self as core, UiAction as FretAction},
    fret_plugin::{UI_PLUGIN_ID, UiPlugin},
    fret_render as render,
    mounted_asset::{UiAssetError, UiDocumentAsset, mount_ui_asset},
    nara_render_core::Extent2d,
    nara_render_data::RenderLayers,
    surface::{
        Ui, UiActionEvent, UiFrameWork, UiId, UiPresentation, UiSafeAreaMode, UiSurfaceMode,
    },
    ui_overlay::UiOverlay,
    world_ui::{WorldUi3d, WorldUiBillboard, WorldUiMount, WorldUiResolution, WorldUiSource},
};
#[cfg(feature = "fret-assets")]
pub use {
    bundle::load_fret_blueprint,
    fret_data::{self as data, UiValue, parse_blueprint},
};
#[cfg(feature = "wgpu")]
pub use {
    input_route::UiNavigationRepeatSettings,
    native_ui::{
        SCREEN_UI_PASS, UiCueEvent, UiInputSeat, UiInputSeats, UiPointerState, UiSounds,
        WORLD_UI_PASS,
    },
    surface::WorldUiPresentation,
};
