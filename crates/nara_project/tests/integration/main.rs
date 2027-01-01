#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(feature = "baozi-importer")]
mod baked_scene_workflow;
#[cfg(feature = "baozi-importer")]
mod baozi_inspection;
#[cfg(feature = "delivery")]
mod cook_spatial;
#[cfg(feature = "workflow")]
mod dev_session;
#[cfg(feature = "delivery")]
mod external_tools;
#[cfg(feature = "workflow")]
mod generated_play;
#[cfg(feature = "workflow")]
mod inspection;
#[cfg(feature = "workflow")]
mod project_tools;
#[cfg(feature = "workflow")]
mod spatial_inspection;
#[cfg(feature = "workflow")]
mod starter;
#[cfg(feature = "workflow")]
#[path = "../support/stub.rs"]
mod stub;
#[cfg(feature = "replay")]
mod verify_budget;

#[cfg(feature = "delivery")]
mod model_placement;
