//! Headless Nara authoring and delivery on Windows, macOS, and Linux.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod asset_ops;
#[cfg(feature = "ai")]
use krisix_cook as _;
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
#[cfg(feature = "3d")]
pub mod graphs;
mod heightfield;
pub mod import_2d;
#[cfg(feature = "delivery")]
pub mod preview;
pub mod process;
pub mod project;
pub mod schema;
pub mod source;
#[cfg(feature = "delivery")]
pub mod spatial_migration;
pub mod sprite_atlas;
#[cfg(feature = "delivery")]
pub mod sprite_tools;
mod tabular;
#[cfg(feature = "test-fixtures")]
pub mod test_fixtures;
pub mod tool_cache;
#[cfg(windows)]
mod windows_command_line;
