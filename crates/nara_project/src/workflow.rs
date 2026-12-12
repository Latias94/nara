//! Project creation, data checks, Schema discovery, and standalone delivery.

mod check;
#[cfg(feature = "delivery")]
pub mod delivery;
pub mod diagnostics;
pub mod inspect;
#[cfg(feature = "delivery")]
pub mod preview;
#[cfg(feature = "delivery")]
pub use inspect::bake_lighting;
#[cfg(feature = "replay")]
pub mod mcp;
#[cfg(feature = "replay")]
pub mod replay;
mod schema;
#[cfg(feature = "replay")]
pub mod shot;
mod starter;
mod tabular;
#[cfg(feature = "replay")]
pub mod verify;

pub use crate::play::ProjectTrust;
use check::read_manifest_config;
pub use check::{
    CargoPackage, CheckOptions, ProjectCheckError, asset_scan_options, check_project,
    check_project_with_options, read_project_manifest, read_project_paths,
};
#[cfg(feature = "delivery")]
pub use preview::{project_preview_importers, project_scene_schemas};
pub use schema::{
    SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, builtin_subsystem_schemas,
    read_schema_cache, refresh_schema, refresh_schema_interruptible,
};
pub use starter::{
    DESKTOP_FEATURE, GAME_BINARY, StarterError, StarterTemplate, create_project,
    create_project_with_template,
};

#[cfg(test)]
mod tests;
