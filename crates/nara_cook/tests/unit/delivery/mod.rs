use std::{
    process::ExitStatus,
    time::{Duration, UNIX_EPOCH},
};

use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind};
use nara_audio::AudioClipSource;
use nara_reflect::{
    ComponentCapability, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    Schema,
};
use nara_scene::{
    authoring::{SceneComponent, SceneDocument},
    cooked::CookedScene,
};

use crate::schema::{SCHEMA_CACHE_PATH, finish_refresh};

use super::*;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;

#[cfg(feature = "web-export")]
mod targets;
mod wesl;

mod admission;
mod animation;
mod cooked_content;
mod custom_importers;
mod export;

include!("../../fixtures/delivery.rs");
