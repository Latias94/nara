//! Headless Nara authoring and delivery on Windows, macOS, and Linux.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(all(not(target_family = "wasm"), feature = "ai"))]
pub mod ai;
#[cfg(any(feature = "ai", feature = "delivery"))]
const AI_BUNDLE_MAX_BYTES: usize = 16 * 1024 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod asset_ops;
pub mod baked_scene;
pub mod cargo;
pub mod check;
#[cfg(feature = "delivery")]
pub mod delivery;
#[cfg(feature = "delivery")]
pub use delivery::{
    DeliveryImporters, ProductContract, ProductContractError, ProductContractRegistry,
    ProductContractTarget, ProductPayloadValidator, ProductValidationOutcome,
};
pub mod diagnostics;
#[cfg(feature = "delivery")]
pub mod external_importer;
#[cfg(feature = "delivery")]
#[path = "delivery/assets/font_corpus.rs"]
pub mod font_corpus;
#[cfg(feature = "delivery")]
#[path = "delivery/assets/font_subset.rs"]
pub mod font_subset;
#[cfg(feature = "3d")]
pub mod graphs;
#[cfg(feature = "3d")]
pub mod gridmap_3d;
mod heightfield;
pub mod import_2d;
#[cfg(feature = "spine2d")]
mod import_spine2d;
#[cfg(feature = "delivery")]
pub mod preview;
pub mod process;
pub mod project;
pub mod schema;
pub mod source;
pub mod sprite_atlas;
#[cfg(feature = "delivery")]
pub mod sprite_tools;
mod tabular;
#[cfg(feature = "test-fixtures")]
pub mod test_fixtures;
pub mod tool_cache;
#[cfg(windows)]
mod windows_command_line;

/// Whether source material shaders can be compiled for preview in this build.
pub const HAS_SHADER_3D_IMPORTERS: bool = cfg!(feature = "3d");

/// The standalone viewport can preview baked materials without the delivery toolchain.
/// Source shaders require the native 3D importers supplied by the editor host.
pub fn preview_shader_importers(
    importer: &str,
) -> Result<nara_asset::ImporterRegistry, nara_asset::ImportError> {
    #[cfg(feature = "3d")]
    {
        let registry = delivery::default_importers()?;
        if registry.get(importer).is_none() {
            return Err(nara_asset::ImportError::UnknownImporter(importer.into()));
        }
        Ok(registry)
    }
    #[cfg(not(feature = "3d"))]
    {
        Err(nara_asset::ImportError::UnknownImporter(importer.into()))
    }
}
