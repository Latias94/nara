//! Declarative, data-only editor extensions. The shell owns presentation and dispatch.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct EditorExtensionId(String);

impl Serialize for EditorExtensionId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl EditorExtensionId {
    pub fn new(id: impl Into<String>) -> Result<Self, EditorExtensionError> {
        let id: String = id.into();
        Self::try_from(id)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for EditorExtensionId {
    type Error = EditorExtensionError;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        let valid = id.contains('.')
            && id.split('.').all(|part| {
                part.as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && part
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            });
        if !valid {
            return Err(EditorExtensionError::InvalidId(id));
        }
        Ok(Self(id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditorExtensionError {
    #[error("invalid dotted editor extension ID {0:?}")]
    InvalidId(String),
    #[error("duplicate editor extension ID {0:?}")]
    DuplicateId(EditorExtensionId),
    #[error("empty editor menu path or label for {0:?}")]
    InvalidMenu(EditorExtensionId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorMenuExtension {
    pub id: EditorExtensionId,
    pub menu_path: String,
    pub label: String,
    pub shortcut: Option<String>,
    pub command_id: EditorExtensionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorValidationCommand {
    pub id: EditorExtensionId,
    pub label: String,
    pub description: String,
    pub command_id: EditorExtensionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorAssetAction {
    pub id: EditorExtensionId,
    pub label: String,
    /// Case-insensitive suffixes, with or without the leading dot. Empty matches all assets.
    pub extensions: Vec<String>,
    pub command_id: EditorExtensionId,
}

impl EditorAssetAction {
    pub fn matches_extension(&self, extension: &str) -> bool {
        let filename = extension.rsplit('/').next().unwrap_or_default();
        self.extensions.is_empty()
            || self.extensions.iter().any(|candidate| {
                let suffix = candidate.trim_start_matches('.');
                let start = filename.len().saturating_sub(suffix.len());
                !suffix.is_empty()
                    && (start == 0 || filename.as_bytes()[start - 1] == b'.')
                    && filename
                        .get(start..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditorPanelDock {
    Left,
    Right,
    Bottom,
    Center,
    Floating,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorPanelDescriptor {
    pub id: EditorExtensionId,
    pub title: String,
    pub blueprint_asset: Option<String>,
    pub default_dock: EditorPanelDock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolHealth {
    Healthy,
    UntrustedCacheOnly,
    Degraded,
    Unavailable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CachedToolDescriptorSummary {
    pub total: u32,
    pub enabled: u32,
    pub invalid: u32,
    pub untrusted_cache: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectToolStatusSnapshot {
    pub cached_tools: CachedToolDescriptorSummary,
    pub active_tool: Option<EditorExtensionId>,
    pub active_health: Option<ToolHealth>,
    pub diagnostic: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl ProjectToolStatusSnapshot {
    /// Inspect the cache using the project name from nara.toml as the discovery identity.
    /// Even a trusted cache grants no execution rights or active worker.
    pub fn read_cache(
        root: &std::path::Path,
        project_name: &str,
        trust: nara_project::workflow::ProjectTrust,
    ) -> Self {
        use nara_project::workflow::{ProjectTrust, project_tools::ToolDescriptorCache};

        let report = match ToolDescriptorCache::read(root, project_name) {
            Ok(report) => report,
            Err(error) => {
                return Self {
                    cached_tools: CachedToolDescriptorSummary {
                        invalid: 1,
                        ..Default::default()
                    },
                    active_health: Some(ToolHealth::Degraded),
                    diagnostic: Some(error.to_string().chars().take(160).collect()),
                    ..Default::default()
                };
            }
        };
        // Discovery validates the item budget before returning the manifest.
        let total = report
            .manifest
            .map_or(0, |manifest| manifest.tools.len() as u32);
        let untrusted_cache = report.from_cache && trust == ProjectTrust::Untrusted;
        let health = if total == 0 {
            ToolHealth::Unavailable
        } else if untrusted_cache {
            ToolHealth::UntrustedCacheOnly
        } else {
            ToolHealth::Healthy
        };
        Self {
            cached_tools: CachedToolDescriptorSummary {
                total,
                untrusted_cache,
                ..Default::default()
            },
            active_health: Some(health),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditorExtensionBundle {
    pub menu_items: Vec<EditorMenuExtension>,
    pub validation_commands: Vec<EditorValidationCommand>,
    pub asset_actions: Vec<EditorAssetAction>,
    pub panels: Vec<EditorPanelDescriptor>,
}

#[derive(Clone)]
enum Descriptor {
    Menu(EditorMenuExtension),
    Validation(EditorValidationCommand),
    Asset(EditorAssetAction),
    Panel(EditorPanelDescriptor),
}

#[derive(Clone, Default)]
pub struct ExtensionCatalog {
    descriptors: BTreeMap<EditorExtensionId, Descriptor>,
    pub(crate) inspector_fields: BTreeMap<EditorExtensionId, crate::InspectorFieldExtension>,
    inspector_revision: u64,
    pub(crate) commands: BTreeMap<EditorExtensionId, crate::ExtensionCommandBinding>,
}

impl ExtensionCatalog {
    fn insert(&mut self, value: Descriptor) -> Result<(), EditorExtensionError> {
        let id = match &value {
            Descriptor::Menu(item) => {
                if item.menu_path.trim().is_empty() || item.label.trim().is_empty() {
                    return Err(EditorExtensionError::InvalidMenu(item.id.clone()));
                }
                &item.id
            }
            Descriptor::Validation(item) => &item.id,
            Descriptor::Asset(item) => &item.id,
            Descriptor::Panel(item) => &item.id,
        };
        let std::collections::btree_map::Entry::Vacant(entry) = self.descriptors.entry(id.clone())
        else {
            return Err(EditorExtensionError::DuplicateId(id.clone()));
        };
        entry.insert(value);
        Ok(())
    }
}

impl ExtensionCatalog {
    pub(crate) fn insert_bundle(
        &mut self,
        bundle: EditorExtensionBundle,
    ) -> Result<(), EditorExtensionError> {
        for descriptor in bundle
            .menu_items
            .into_iter()
            .map(Descriptor::Menu)
            .chain(
                bundle
                    .validation_commands
                    .into_iter()
                    .map(Descriptor::Validation),
            )
            .chain(bundle.asset_actions.into_iter().map(Descriptor::Asset))
            .chain(bundle.panels.into_iter().map(Descriptor::Panel))
        {
            self.insert(descriptor)?;
        }
        Ok(())
    }

    /// Changes when an installation can affect the Inspector, independently of document edits.
    pub fn inspector_revision(&self) -> u64 {
        self.inspector_revision
    }

    pub(crate) fn replace_owner(&mut self, prefix: &str, staged: Self) {
        self.remove_owner(prefix);
        self.descriptors.extend(staged.descriptors);
        self.commands.extend(staged.commands);
        if !staged.inspector_fields.is_empty() {
            self.inspector_fields.extend(staged.inspector_fields);
            self.inspector_revision += 1;
        }
    }

    pub(crate) fn remove_owner(&mut self, prefix: &str) {
        let before = self.inspector_fields.len();
        self.inspector_fields
            .retain(|id, _| !id.as_str().starts_with(prefix));
        if before != self.inspector_fields.len() {
            self.inspector_revision += 1;
        }
        self.descriptors
            .retain(|id, _| !id.as_str().starts_with(prefix));
        self.commands
            .retain(|id, _| !id.as_str().starts_with(prefix));
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = &EditorExtensionId> {
        self.descriptors.keys()
    }

    pub(crate) fn target(&self, id: &EditorExtensionId) -> Option<&EditorExtensionId> {
        match self.descriptors.get(id)? {
            Descriptor::Menu(item) => Some(&item.command_id),
            Descriptor::Validation(item) => Some(&item.command_id),
            Descriptor::Asset(item) => Some(&item.command_id),
            Descriptor::Panel(_) => None,
        }
    }

    pub fn menu_items(&self) -> impl Iterator<Item = &EditorMenuExtension> {
        self.descriptors.values().filter_map(|value| match value {
            Descriptor::Menu(item) => Some(item),
            _ => None,
        })
    }

    pub fn validation_commands(&self) -> impl Iterator<Item = &EditorValidationCommand> {
        self.descriptors.values().filter_map(|value| match value {
            Descriptor::Validation(item) => Some(item),
            _ => None,
        })
    }

    pub fn asset_actions(&self) -> impl Iterator<Item = &EditorAssetAction> {
        self.descriptors.values().filter_map(|value| match value {
            Descriptor::Asset(item) => Some(item),
            _ => None,
        })
    }

    pub fn asset_actions_for<'a>(
        &'a self,
        extension: &'a str,
    ) -> impl Iterator<Item = &'a EditorAssetAction> {
        self.asset_actions()
            .filter(move |action| action.matches_extension(extension))
    }

    pub fn panels(&self) -> impl Iterator<Item = &EditorPanelDescriptor> {
        self.descriptors.values().filter_map(|value| match value {
            Descriptor::Panel(item) => Some(item),
            _ => None,
        })
    }
}
