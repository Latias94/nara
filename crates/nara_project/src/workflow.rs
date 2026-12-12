//! Project creation, data checks, Schema discovery, and standalone delivery.

pub mod inspect;
#[cfg(feature = "replay")]
pub mod mcp;
#[cfg(feature = "replay")]
pub mod replay;
#[cfg(feature = "replay")]
pub mod shot;
mod starter;
#[cfg(feature = "replay")]
pub mod verify;

use nara_cook::project::read_manifest_config;
pub use nara_cook::{
    check::{CheckOptions, check_project, check_project_with_options},
    diagnostics,
    process::ProjectTrust,
    project::{
        CargoPackage, GAME_BINARY, ProjectCheckError, asset_scan_options, read_project_manifest,
        read_project_paths,
    },
    schema::{
        SCHEMA_BINARY, SCHEMA_CACHE_PATH, SchemaCacheError, builtin_subsystem_schemas,
        read_schema_cache, refresh_schema, refresh_schema_interruptible,
    },
};
#[cfg(feature = "delivery")]
pub use nara_cook::{delivery, preview, preview::project_preview_importers};
pub use starter::{
    DESKTOP_FEATURE, StarterError, StarterTemplate, create_project, create_project_with_template,
};

#[cfg(test)]
mod tests;
