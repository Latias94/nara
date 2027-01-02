use nara_asset::{
    AssetProductRef,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind},
};
use nara_cook::{
    delivery::*, process::ProjectTrust, project::ProjectCheckError, schema::SCHEMA_CACHE_PATH,
};
use nara_core::{AssetId, ProjectWorkspaceLayout};
use nara_manifest::BitmaskLabelError;
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneDocument, prefab::PrefabError},
    cooked::CookedScene,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

include!("../../fixtures/delivery.rs");

mod admission;
mod animation;
mod builtin_links;
mod cooked_content;
mod custom_importers;
mod export;
mod fret;
mod image_links;
mod nav;
mod prefabs;
mod roots;
mod wesl;
