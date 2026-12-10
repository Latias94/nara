use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use nara_core::{AssetId, vfs::AssetPath};
use nara_reflect::{ComponentSchema, ComponentValueShape, validate_bitmask_registry_name};
use serde::{Deserialize, Deserializer, de::Error as _};

/// The tooling metadata in `nara.toml`. Game settings are configured in Rust.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[cfg_attr(
    all(
        feature = "workflow",
        any(target_os = "linux", target_os = "macos", windows)
    ),
    derive(serde::Serialize)
)]
#[serde(deny_unknown_fields)]
pub struct ProjectManifest {
    pub project: ProjectInfo,
    #[serde(default)]
    pub paths: ProjectPaths,
    pub window: Option<ProjectWindow>,
    #[serde(default)]
    pub editor: ProjectEditor,
    pub delivery: Option<ProjectDelivery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<ProjectVerify>,
    /// Human-readable names for individual bits, keyed by Schema bitmask registry name.
    #[serde(
        default,
        deserialize_with = "bitmask_tables",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub bitmasks: BTreeMap<String, BitmaskLabels>,
    /// Project-wide settings keyed by plugin ID. Each plugin owns its table's schema.
    #[serde(
        default,
        deserialize_with = "plugin_tables",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub plugins: BTreeMap<String, toml::Table>,
}

/// Labels indexed by bit position in ascending order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmaskLabels(BTreeMap<u8, String>);

impl BitmaskLabels {
    pub fn iter(&self) -> impl Iterator<Item = (u8, &str)> {
        self.0.iter().map(|(&bit, label)| (bit, label.as_str()))
    }
}

impl serde::Serialize for BitmaskLabels {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.iter().map(|(bit, label)| (bit.to_string(), label)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("bitmask registry {registry:?} labels bit {bit}, outside its schema width of {width} bits")]
pub struct BitmaskLabelError {
    pub registry: String,
    pub bit: u8,
    pub width: u8,
}

fn bitmask_tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, BitmaskLabels>, D::Error> {
    let tables = BTreeMap::<String, BTreeMap<String, String>>::deserialize(deserializer)?;
    let mut registries = BTreeMap::new();
    for (registry, labels) in tables {
        validate_bitmask_registry_name(&registry).map_err(|error| {
            D::Error::custom(format!(
                "invalid bitmask registry name {registry:?}: {error}"
            ))
        })?;
        let mut used_labels = BTreeSet::new();
        let mut indexed = BTreeMap::new();
        for (index, label) in labels {
            let bit = index
                .parse::<u8>()
                .ok()
                .filter(|bit| *bit < 64 && bit.to_string() == index)
                .ok_or_else(|| {
                    D::Error::custom(format!(
                        "bitmask {registry:?} index {index:?} must be a decimal bit position in 0..64"
                    ))
                })?;
            if label.trim().is_empty() || label.chars().any(char::is_control) {
                return Err(D::Error::custom(format!(
                    "bitmask {registry:?} index {bit} needs a visible label"
                )));
            }
            if !used_labels.insert(label.trim().to_owned()) {
                return Err(D::Error::custom(format!(
                    "bitmask {registry:?} repeats the label {label:?}"
                )));
            }
            indexed.insert(bit, label);
        }
        registries.insert(registry, BitmaskLabels(indexed));
    }
    Ok(registries)
}

impl ProjectManifest {
    pub fn parse_toml(source: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(source)
    }

    /// Checks the labels against every use of their registry in an admitted schema catalog.
    pub fn validate_bitmasks(&self, schemas: &[ComponentSchema]) -> Result<(), BitmaskLabelError> {
        if !self.bitmasks.is_empty() {
            for field in schemas.iter().flat_map(ComponentSchema::fields) {
                self.validate_bitmask_shape(field.shape())?;
            }
        }
        Ok(())
    }

    /// Looks up the labels for a field and reports labels outside its declared width.
    pub fn bitmask_labels(
        &self,
        registry: &str,
        width: u8,
    ) -> Result<Option<&BitmaskLabels>, BitmaskLabelError> {
        let labels = self.bitmasks.get(registry);
        if let Some(labels) = labels
            && let Some((&bit, _)) = labels.0.range(width..).next()
        {
            return Err(BitmaskLabelError {
                registry: registry.into(),
                bit,
                width,
            });
        }
        Ok(labels)
    }

    fn validate_bitmask_shape(&self, shape: &ComponentValueShape) -> Result<(), BitmaskLabelError> {
        use ComponentValueShape as Shape;

        match shape {
            Shape::Bitmask {
                bits,
                registry: Some(registry),
            } => {
                self.bitmask_labels(registry, *bits)?;
            }
            Shape::Record { members } => {
                for member in members {
                    self.validate_bitmask_shape(&member.shape)?;
                }
            }
            Shape::Enum { variants } => {
                for payload in variants
                    .iter()
                    .filter_map(|variant| variant.payload.as_ref())
                {
                    self.validate_bitmask_shape(payload)?;
                }
            }
            Shape::List { item }
            | Shape::Set { item }
            | Shape::KeyedList { item, .. }
            | Shape::Map { value: item }
            | Shape::Optional { value: item } => {
                self.validate_bitmask_shape(item)?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectInfo {
    #[serde(deserialize_with = "nonempty")]
    pub name: String,
    #[serde(deserialize_with = "nonempty")]
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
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

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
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

/// Defaults for opt-in verification gates in `nara.toml`.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectVerify {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetLimits>,
}

/// Inclusive runtime budget limits. Omitted metrics have no limit in this configuration layer.
#[derive(Debug, Default, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BudgetLimits {
    /// Total measured VRAM, in units of 1,048,576 bytes.
    #[serde(deserialize_with = "optional_budget_float")]
    pub max_vram_mb: Option<f64>,
    /// Maximum buffers plus textures created in any one measured steady-state frame.
    pub max_steady_gpu_allocs: Option<u64>,
    /// Nearest-rank 95th percentile of measured CPU frame durations, in milliseconds.
    #[serde(deserialize_with = "optional_budget_float")]
    pub max_frame_p95_ms: Option<f64>,
    pub max_entities: Option<u64>,
    pub max_resident_assets: Option<u64>,
}

fn optional_budget_float<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    let value = Option::<f64>::deserialize(deserializer)?;
    if value.is_some_and(|value| !value.is_finite() || value < 0.0) {
        return Err(D::Error::custom(
            "expected a finite nonnegative budget limit",
        ));
    }
    Ok(value)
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
    /// A project-relative directory whose contents are copied to the root of the web bundle.
    #[serde(deserialize_with = "web_static_directory")]
    pub web_static_dir: Option<String>,
    /// An optional ES module from `web_static_dir` with `beforeInit` and `afterInit` hooks.
    #[serde(deserialize_with = "web_module")]
    pub web_boot_module: Option<String>,
    /// Portable project-relative files and directories copied at the same paths in host exports.
    /// Use exact-case, whitespace-free paths with forward slashes and list each subtree once.
    /// Web exports use `web_static_dir` for static content.
    #[serde(default, deserialize_with = "desktop_extra_files")]
    pub extra_files: Vec<String>,
}

/// Plugin settings keys are nonempty and contain no whitespace or control characters.
#[must_use]
pub fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn plugin_tables<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, toml::Table>, D::Error> {
    BTreeMap::<String, toml::Value>::deserialize(deserializer)?
        .into_iter()
        .map(|(id, value)| {
            if !is_valid_plugin_id(&id) {
                return Err(D::Error::custom(format!(
                    "invalid plugin ID {id:?}. Use a nonempty key without whitespace or control characters"
                )));
            }
            match value {
                toml::Value::Table(table) => Ok((id, table)),
                other => Err(D::Error::custom(format!(
                    "expected a table for plugin {id:?}, found {}", other.type_str()
                ))),
            }
        })
        .collect()
}

pub(crate) fn is_static_path(path: &str) -> bool {
    AssetPath::new(path).is_ok()
        && !path.split('/').any(|part| part.starts_with('.'))
        && !path.chars().any(char::is_control)
}

pub(crate) fn is_desktop_static_path(path: &str) -> bool {
    is_static_path(path) && !path.chars().any(char::is_whitespace)
}

pub(crate) fn extra_file_key(path: &str) -> String {
    path.to_lowercase().to_uppercase()
}

fn desktop_extra_files<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    let paths = Vec::<String>::deserialize(deserializer)?;
    let mut selected = BTreeMap::new();
    for path in &paths {
        if !is_desktop_static_path(path) {
            return Err(D::Error::custom(format!(
                "extra_files entry {path:?} must be a portable project-relative path without whitespace or dot-prefixed components"
            )));
        }
        if let Some(first) = selected.insert(extra_file_key(path), path) {
            return Err(D::Error::custom(format!(
                "extra_files entries {first:?} and {path:?} are duplicates when ignoring case"
            )));
        }
    }
    let mut directories = BTreeMap::new();
    for (key, path) in &selected {
        for ((separator, _), (original_separator, _)) in
            key.match_indices('/').zip(path.match_indices('/'))
        {
            let prefix = &key[..separator];
            if let Some(ancestor) = selected.get(prefix) {
                return Err(D::Error::custom(format!(
                    "extra_files entries {ancestor:?} and {path:?} overlap when ignoring case"
                )));
            }
            let directory = &path[..original_separator];
            if let Some(first) = directories.insert(prefix, directory)
                && first != directory
            {
                return Err(D::Error::custom(format!(
                    "extra_files directories {first:?} and {directory:?} collide when ignoring case"
                )));
            }
        }
    }
    Ok(paths)
}

fn web_static_directory<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let path = Option::<String>::deserialize(deserializer)?;
    if path.as_deref().is_some_and(|path| !is_static_path(path)) {
        return Err(D::Error::custom(
            "web_static_dir must be a nonempty portable project-relative directory without dot-prefixed components",
        ));
    }
    Ok(path)
}

fn web_module<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let Some(value) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let path = value.strip_prefix("./").unwrap_or(&value);
    if !is_static_path(path) || path.chars().any(char::is_whitespace) || path.contains(['%', '#']) {
        return Err(D::Error::custom(
            "web_boot_module must be a portable relative module path such as './scripts/boot.js'",
        ));
    }
    Ok(Some(format!("./{path}")))
}

fn asset_ids<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<AssetId>, D::Error> {
    Vec::<String>::deserialize(deserializer)?
        .iter()
        .map(|value| value.parse().map_err(D::Error::custom))
        .collect()
}

pub(crate) fn nonempty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    validate_nonempty(value)
}

fn validate_nonempty<E: serde::de::Error>(value: String) -> Result<String, E> {
    if value.trim().is_empty() {
        return Err(E::custom("expected a nonempty string"));
    }
    Ok(value)
}

pub(crate) fn optional_nonempty<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(validate_nonempty)
        .transpose()
}

fn asset_path<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    AssetPath::new(value.as_str()).map_err(D::Error::custom)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = "[project]\nname = 'Fixture'\nversion = '0.1.0'\n";

    #[test]
    fn named_bitmasks_validate_indices_and_have_independent_label_namespaces() {
        let source = format!(
            "{PROJECT}[bitmasks.render_layers]\n63 = 'Actors'\n0 = 'Default'\n[bitmasks.collision_layers]\n31 = 'Actors'\n"
        );
        let manifest = ProjectManifest::parse_toml(&source).unwrap();
        assert_eq!(
            manifest.bitmasks["render_layers"]
                .iter()
                .collect::<Vec<_>>(),
            [(0, "Default"), (63, "Actors")]
        );
        assert_eq!(
            manifest.bitmasks["collision_layers"]
                .iter()
                .collect::<Vec<_>>(),
            [(31, "Actors")]
        );
        assert!(
            ProjectManifest::parse_toml(PROJECT)
                .unwrap()
                .bitmasks
                .is_empty()
        );

        for (table, entries) in [
            ("render_layers", "64 = 'Overflow'"),
            ("render_layers", "-1 = 'Negative'"),
            ("render_layers", "0 = 'Default'\n00 = 'Leading zero'"),
            ("render_layers", "0 = 'Default'\n0 = 'Duplicate bit'"),
            ("render_layers", "0 = 'Default'\n1 = 'Default'"),
            ("render_layers", "0 = ' '"),
        ] {
            assert!(
                ProjectManifest::parse_toml(&format!("{PROJECT}[bitmasks.{table}]\n{entries}\n"))
                    .is_err(),
                "{table}\n{entries}"
            );
        }
    }

    #[test]
    fn bitmask_labels_use_the_width_of_nested_schema_fields() {
        use nara_reflect::{
            ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchemaCatalog,
            ComponentSchemaVersion, ComponentTypeId,
        };

        let registry = "Player flags";
        let source =
            format!("{PROJECT}[bitmasks.'{registry}']\n7 = 'Sprint'\n8 = 'Out of range'\n");
        let manifest = ProjectManifest::parse_toml(&source).unwrap();
        let flags = |bits| {
            ComponentSchemaCatalog::from_components([ComponentSchema::new(
                ComponentTypeId::new("game.Player"),
                "Player",
                ComponentSchemaVersion::ONE,
            )
            .with_fields([ComponentFieldSchema::required(
                ComponentFieldId::new("input"),
                "Input",
                ComponentFieldPath::from_fields(["input"]),
                ComponentValueShape::record([(
                    "flags".into(),
                    ComponentValueShape::bitmask_with_registry(bits, registry),
                )]),
            )])])
            .unwrap()
        };
        manifest.validate_bitmasks(flags(16).components()).unwrap();
        let error = manifest
            .validate_bitmasks(flags(8).components())
            .unwrap_err();
        assert_eq!(
            error,
            BitmaskLabelError {
                registry: registry.into(),
                bit: 8,
                width: 8
            }
        );
        assert!(error.to_string().contains("Player flags"));
        assert!(error.to_string().contains("bit 8"));
        let too_long = "a".repeat(1024);
        assert!(
            ProjectManifest::parse_toml(&format!(
                "{PROJECT}[bitmasks.'{too_long}']\n0 = 'Label'\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn manifest_accepts_only_namespaced_plugin_configuration() {
        let source = format!(
            "{PROJECT}\n[plugins.'vendor.csharp']\nframework = 'net10.0'\nflags = ['debug']\n[plugins.'vendor.csharp'.runtime]\nthreads = true\n"
        );
        let manifest = ProjectManifest::parse_toml(&source).unwrap();
        let plugin = &manifest.plugins["vendor.csharp"];
        assert_eq!(plugin["framework"].as_str(), Some("net10.0"));
        assert_eq!(plugin["runtime"]["threads"].as_bool(), Some(true));
        assert!(
            ProjectManifest::parse_toml(PROJECT)
                .unwrap()
                .plugins
                .is_empty()
        );

        for invalid in [
            format!("typo = true\n{source}"),
            format!("{PROJECT}typo = true\n"),
            format!("{PROJECT}[paths]\nasssets = 'assets'\n"),
            format!("{PROJECT}[editor]\nplai = 'external'\n"),
            format!("{PROJECT}[delivery]\nweb_static_dirs = 'web'\n"),
            format!("{PROJECT}[window]\nwidht = 320\n"),
            format!("{PROJECT}[plugins]\n'vendor.tool' = true\n"),
            format!("{PROJECT}[plugins.'']\n"),
            format!("{PROJECT}[plugins.'vendor tool']\n"),
            format!("{PROJECT}[plugins.\"vendor\\n.tool\"]\n"),
        ] {
            assert!(ProjectManifest::parse_toml(&invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn plugin_entries_require_tables_but_can_contain_datetimes() {
        let source = format!("{PROJECT}[plugins]\n'vendor.tool' = 2026-12-03T08:00:00Z\n");
        let error = ProjectManifest::parse_toml(&source)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(r#"expected a table for plugin "vendor.tool", found datetime"#),
            "{error}"
        );

        let source =
            format!("{PROJECT}[plugins.'vendor.tool']\nreleased_at = 2026-12-03T08:00:00Z\n");
        let manifest = ProjectManifest::parse_toml(&source).unwrap();
        assert!(manifest.plugins["vendor.tool"]["released_at"].is_datetime());
    }

    #[test]
    fn extra_files_require_non_overlapping_portable_paths() {
        for paths in [
            vec![""],
            vec!["../file"],
            vec!["deploy/../file"],
            vec!["deploy//file"],
            vec!["./file"],
            vec!["deploy/.private/file"],
            vec!["/deploy"],
            vec!["deploy/"],
            vec![r"deploy\file"],
            vec!["C:/file"],
            vec!["deploy/bad name"],
            vec!["deploy/bad\u{a0}name"],
            vec!["deploy/bad\u{7f}name"],
            vec!["deploy/NUL.bin"],
            vec!["asset.bin", "asset.bin"],
            vec!["asset.bin", "ASSET.bin"],
            vec!["deploy/lib/file", "DEPLOY", "deploy-extra"],
            vec!["Deploy/a.bin", "deploy/b.bin"],
        ] {
            let mut table = toml::Table::new();
            table.insert("extra_files".into(), toml::Value::try_from(&paths).unwrap());
            let error = toml::from_str::<ProjectDelivery>(&table.to_string()).unwrap_err();
            assert!(
                error.message().starts_with("extra_files "),
                "{paths:?}: {error}"
            );
        }
        let delivery: ProjectDelivery =
            toml::from_str("extra_files = ['deploy/lib', 'deploy/data.bin', 'deploy-extra']")
                .unwrap();
        assert_eq!(
            delivery.extra_files,
            ["deploy/lib", "deploy/data.bin", "deploy-extra"]
        );
    }

    #[cfg(all(
        feature = "workflow",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[test]
    fn window_title_can_round_trip_through_json_as_null() {
        let window = ProjectWindow {
            width: NonZeroU32::new(640),
            ..ProjectWindow::default()
        };
        let json = serde_json::to_value(&window).unwrap();
        assert_eq!(json["title"], serde_json::Value::Null);
        assert_eq!(
            serde_json::from_value::<ProjectWindow>(json).unwrap(),
            window
        );
        assert!(serde_json::from_str::<ProjectWindow>(r#"{"title":" "}"#).is_err());
    }

    #[cfg(all(
        feature = "workflow",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    fn delivery_profiles() -> [ProjectDelivery; 2] {
        [
            ProjectDelivery::default(),
            toml::from_str(
                "scenes = ['f2ccaa32-1010-7000-8000-000000000001']\n\
                 web_features = ['web']\n\
                 web_static_dir = 'public'\n\
                 web_boot_module = 'scripts/start.js'\n\
                 extra_files = ['deploy/guest.dll', 'deploy/runtime']\n",
            )
            .unwrap(),
        ]
    }

    #[cfg(all(
        feature = "workflow",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[test]
    fn delivery_profiles_round_trip_through_json_and_toml() {
        for profile in delivery_profiles() {
            let json = serde_json::to_string(&profile).unwrap();
            assert_eq!(
                serde_json::from_str::<ProjectDelivery>(&json).unwrap(),
                profile
            );
            let toml = toml::to_string(&profile).unwrap();
            assert_eq!(toml::from_str::<ProjectDelivery>(&toml).unwrap(), profile);
        }
    }

    #[cfg(all(
        feature = "delivery",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    #[test]
    fn delivery_profiles_round_trip_through_postcard() {
        use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};

        for profile in delivery_profiles() {
            let bytes = encode_postcard(&profile).unwrap();
            let (decoded, remainder) = decode_postcard_prefix::<ProjectDelivery>(&bytes).unwrap();
            assert_eq!(decoded, profile);
            assert!(remainder.is_empty());
        }
    }
}
