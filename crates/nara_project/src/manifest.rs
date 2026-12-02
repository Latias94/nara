use std::num::NonZeroU32;

use nara_core::{AssetId, vfs::AssetPath};
use serde::{Deserialize, Deserializer, de::Error as _};

/// The tooling metadata in `nara.toml`. Game settings are configured in Rust.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    pub project: ProjectInfo,
    #[serde(default)]
    pub paths: ProjectPaths,
    pub window: Option<ProjectWindow>,
    #[serde(default)]
    pub editor: ProjectEditor,
    pub delivery: Option<ProjectDelivery>,
}

impl ProjectManifest {
    pub fn parse_toml(source: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(source)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInfo {
    #[serde(deserialize_with = "nonempty")]
    pub name: String,
    #[serde(deserialize_with = "nonempty")]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPaths {
    /// Portable path relative to the project directory. Defaults to `assets`.
    #[serde(deserialize_with = "asset_path")]
    pub assets: String,
}

impl Default for ProjectPaths {
    fn default() -> Self {
        Self {
            assets: "assets".into(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectWindow {
    #[serde(default, deserialize_with = "optional_nonempty")]
    pub title: Option<String>,
    pub width: Option<NonZeroU32>,
    pub height: Option<NonZeroU32>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectEditor {
    pub play: EditorPlayMode,
}

/// How the editor launches the project's default game binary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditorPlayMode {
    /// Supervise an ordinary game process with its usual startup.
    #[default]
    External,
    /// Pass `--editor-play PATH` and use the editor's control protocol.
    Snapshot,
}

/// Stable asset roots and additional Cargo features for standalone export.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(
    all(
        feature = "workflow",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    derive(serde::Serialize)
)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectDelivery {
    /// Entry scene IDs from the corresponding `.scene.ron.meta` files.
    #[serde(deserialize_with = "asset_ids")]
    pub scenes: Vec<AssetId>,
    /// Additional asset IDs to cook even when no scene refers to them.
    #[serde(deserialize_with = "asset_ids")]
    pub assets: Vec<AssetId>,
    /// Features added to the game binary's required features with Cargo defaults disabled.
    pub features: Vec<String>,
    /// Replaces `features` when exporting for the web. The binary's required features still apply.
    pub web_features: Option<Vec<String>>,
}

fn asset_ids<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<AssetId>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|value| value.parse().map_err(D::Error::custom))
        .collect()
}

pub(crate) fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(D::Error::custom("expected a nonempty string"));
    }
    Ok(value)
}

pub(crate) fn optional_nonempty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    nonempty(deserializer).map(Some)
}

fn asset_path<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    AssetPath::new(value.as_str()).map_err(D::Error::custom)?;
    Ok(value)
}
