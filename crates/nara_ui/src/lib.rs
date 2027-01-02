//! Fret documents, game surfaces, input, and asset delivery on the Nara runtime.
//!
//! `runtime` mounts verified `.fretb` and cooked UI assets without `fret-compiler` or
//! `fret-syntax`. Nara's `full-2d` and `full-3d` use this runtime. `fret-source`
//! (`nara/ui-source`, included in `dev-2d` and `dev-3d`) enables source preview,
//! and `fret-authoring` (`nara/ui-authoring`) adds Cook importers. Embedded images bind
//! their declared externs and actions by default. Cooked assets include binding and resource
//! metadata for `mount_ui_asset`. Enable `audio` to decode cue clips and play them with
//! `wgpu`. Cue validation, input events, and gamepad haptics work independently of playback.

#![forbid(unsafe_code)]

#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
pub mod authoring;
#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
pub use authoring::compile_fret_project_blueprint;
#[cfg(feature = "runtime")]
pub mod binding;
#[cfg(feature = "runtime")]
pub mod collection;
#[cfg(feature = "runtime")]
pub use collection::*;
#[cfg(feature = "runtime")]
pub mod prompt;
#[cfg(feature = "runtime")]
pub use prompt::*;
#[cfg(feature = "runtime")]
pub mod dialogue;
#[cfg(feature = "runtime")]
pub use dialogue::*;
#[cfg(feature = "runtime")]
pub mod tooltip_stack;
#[cfg(feature = "runtime")]
pub use tooltip_stack::*;
#[cfg(feature = "runtime")]
pub mod vertical_text;
#[cfg(feature = "runtime")]
pub use vertical_text::*;
#[cfg(feature = "runtime")]
mod causality;
#[cfg(feature = "runtime")]
pub use causality::*;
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
mod mount;
#[cfg(feature = "runtime")]
mod mounted_asset;
#[cfg(feature = "wgpu")]
mod native_ui;
#[cfg(feature = "runtime")]
pub mod navigation;
#[cfg(feature = "runtime")]
pub use navigation::*;
#[cfg(feature = "wgpu")]
mod overlay;
#[cfg(any(test, feature = "fret-source", feature = "fret-authoring"))]
mod source_text;
#[cfg(feature = "runtime")]
mod surface;
#[cfg(feature = "runtime")]
mod text_settings;
#[cfg(feature = "runtime")]
pub use text_settings::*;
#[cfg(feature = "ui-inspect")]
pub mod ui_inspect;
#[cfg(feature = "ui-inspect")]
pub use ui_inspect::{
    dispatch_synthetic_click, dispatch_synthetic_key, inspect_all_surfaces, inspect_surface,
    observe_ui_summary, ui_hit_test,
};
#[cfg(feature = "runtime")]
mod ui_overlay;
#[cfg(feature = "runtime")]
mod world_hud;
#[cfg(feature = "runtime")]
pub use document::{UiLanguageProfile, UiLocaleError, UiTextDirection};
#[cfg(feature = "runtime")]
pub use world_hud::{
    FloatingText, ProjectedWorldHud, ProjectedWorldHudItem, WorldBar, WorldHudContent,
    WorldHudOverlayConfig, WorldHudOverlayMode, WorldHudSyncSet, WorldLabel,
};
#[cfg(feature = "world-ui")]
mod world_ui;

#[cfg(all(
    test,
    feature = "runtime",
    any(feature = "fret-source", feature = "fret-authoring")
))]
#[path = "../tests/support/document.rs"]
pub(crate) mod test_support;

#[cfg(all(test, feature = "runtime"))]
fn test_bundle(bytes: &[u8]) -> document::BundleProgram {
    document::BundleProgram {
        image: fret_data::runtime::FretBundle::from_fretb(bytes, &Default::default()).unwrap(),
        bindings: Default::default(),
        internal_row_entries: Default::default(),
    }
}

#[cfg(feature = "runtime")]
extern crate self as nara_ui;

#[cfg(feature = "debug-hud")]
pub use debug_hud::{DebugHudConfig, DebugHudModifiers, DebugHudShortcut, UiDebugHudPlugin};
#[cfg(feature = "font")]
pub use font::{
    FontFace, FontFaceError, FontFaceId, MAX_FONT_CONTAINER_BYTES, build_font_atlas_2d,
};
#[cfg(feature = "a11y")]
pub use fret_a11y as a11y;
#[cfg(feature = "a11y")]
mod accessibility;
#[cfg(feature = "a11y")]
pub use accessibility::UiAccessibilityUpdates;
#[cfg(any(feature = "runtime", feature = "fret-authoring"))]
pub use fret_base as base;
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
pub use fret_data::parse_blueprint;
/// Compiles a self-contained `@fret(1)` source document into a verified `.fretb` image.
///
/// Enable `fret-source` on the build dependency to compile embedded UI from `build.rs`.
#[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
pub fn compile_fretb(source: &str) -> Result<Vec<u8>, fret_data::BlueprintError> {
    let source = source_text::normalize(source);
    let module = parse_blueprint(&source)?.compile(fret_base::CONTROL_TAGS)?;
    module.fretb_bytes().map(<[u8]>::to_vec).ok_or_else(|| {
        fret_data::BlueprintError::new(Default::default(), "compiler did not emit a Fret image")
    })
}
#[cfg(feature = "debug-hud")]
pub use fret_devtools as devtools;
#[cfg(feature = "world-ui")]
pub use nara_render_data_3d::RenderData3dPlugin;
#[cfg(all(feature = "wgpu", feature = "audio"))]
pub use native_ui::UiSounds;
#[cfg(feature = "world-ui")]
pub use world_ui::{WorldUi3d, WorldUiBillboard, WorldUiMount, WorldUiResolution, WorldUiSource};
#[cfg(feature = "runtime")]
pub use {
    binding::{
        UiBindable, UiBindingDiagnostic, UiBindingDiagnostics, UiBindingIssue, UiDataSource,
        UiFromValue, UiProjectionRejection,
    },
    document::UiDocument,
    font::FontFaceLoader,
    fret_core::{self as core, UiAction as FretAction, text::CjkLocale},
    fret_plugin::{UI_PLUGIN_ID, UiPlugin},
    fret_render as render,
    mount::{UiBinding, UiMount},
    mounted_asset::{UiAssetError, UiDocumentAsset, mount_ui_asset},
    nara_render_core::Extent2d,
    nara_render_data::RenderLayers,
    surface::{
        Ui, UiActionEvent, UiFrameWork, UiId, UiPresentation, UiSafeAreaMode, UiSurfaceMode,
    },
    ui_overlay::{UiExtractSet, UiOverlay, UiOverlayError, UiOverlayStatus},
};
#[cfg(feature = "fret-assets")]
pub use {
    bundle::load_fret_bundle,
    fret_data::{self as data, UiValue, runtime::FretBundle},
    nara_asset::fret::FretHostBindings,
};
#[cfg(feature = "wgpu")]
pub use {
    input_route::UiNavigationRepeatSettings,
    native_ui::{
        SCREEN_UI_PASS, UiCueEvent, UiInputSeat, UiInputSeats, UiPointerState, UiSeatFocusState,
        WORLD_UI_PASS,
    },
    overlay::{
        UiGlyphPrewarmBudget, UiGlyphPrewarmPlanTelemetry, UiGlyphPrewarmPriority,
        UiGlyphPrewarmQueue, UiGlyphPrewarmReport, UiGlyphPrewarmStatus, UiGlyphWarmupPlan,
    },
    surface::WorldUiPresentation,
};

/// Common runtime UI, data binding, and world HUD types.
pub mod prelude {
    #[cfg(feature = "runtime")]
    pub use crate::{
        FloatingText, FontFace, FretAction, FretHostBindings, GlossaryLinkSpan, GlossaryParsedText,
        GlossarySegment, ProjectedWorldHud, ProjectedWorldHudItem, TooltipEvalContext,
        TooltipFrame, TooltipGlossaryCatalog, TooltipGlossaryEntry, TooltipPlacementConfig,
        TooltipPlacementResult, TooltipPlacementSide, TooltipRect, TooltipSpawnOutcome,
        TooltipStackConfig, TooltipStackState, TooltipStatField, TooltipStatTone, Ui,
        UiActionEvent, UiBinding, UiDocument, UiDocumentAsset, UiId, UiMount, UiOverlay,
        UiOverlayError, UiOverlayStatus, UiPlugin, UiSafeAreaMode, UiSurfaceMode, UiValue,
        VerticalGlyphSlot, VerticalPunctuationMode, VerticalTextLayout, VerticalTextStyle,
        VerticalUiNode, WorldBar, WorldHudContent, WorldHudOverlayConfig, WorldHudOverlayMode,
        WorldHudSyncSet, WorldLabel,
        binding::{
            UiBindable, UiBindingAppExt, UiBindingResult, UiCommitError, UiEditPhase, UiFromValue,
            UiLivePreviewMode, UiTransactionOutcome, cancel_all_live_edits,
        },
        extract_glossary_links, mount_ui_asset, solve_tooltip_rect,
    };
}
