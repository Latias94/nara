//! Declarative, data-only editor extensions. The shell owns presentation and dispatch.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::EditorRegistry;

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
        let extension = extension.trim_start_matches('.');
        self.extensions.is_empty()
            || self.extensions.iter().any(|candidate| {
                candidate
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(extension)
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditorExtensionBundle {
    pub menu_items: Vec<EditorMenuExtension>,
    pub validation_commands: Vec<EditorValidationCommand>,
    pub asset_actions: Vec<EditorAssetAction>,
    pub panels: Vec<EditorPanelDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditorExtensionCommand {
    pub extension_id: EditorExtensionId,
    pub command_id: EditorExtensionId,
}

#[derive(Clone)]
enum Descriptor {
    Menu(EditorMenuExtension),
    Validation(EditorValidationCommand),
    Asset(EditorAssetAction),
    Panel(EditorPanelDescriptor),
}

#[derive(Clone, Default)]
pub(crate) struct Extensions(BTreeMap<EditorExtensionId, Descriptor>);

impl Extensions {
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
        let std::collections::btree_map::Entry::Vacant(entry) = self.0.entry(id.clone()) else {
            return Err(EditorExtensionError::DuplicateId(id.clone()));
        };
        entry.insert(value);
        Ok(())
    }
}

impl EditorRegistry {
    /// Registers the entire bundle atomically in a shared ID namespace.
    pub fn register_extensions(
        &mut self,
        bundle: EditorExtensionBundle,
    ) -> Result<(), EditorExtensionError> {
        let mut next = self.extensions.clone();
        for value in bundle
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
            next.insert(value)?;
        }
        self.extensions = next;
        Ok(())
    }

    pub fn register_menu_item(
        &mut self,
        item: EditorMenuExtension,
    ) -> Result<(), EditorExtensionError> {
        self.extensions.insert(Descriptor::Menu(item))
    }

    pub fn register_validation_command(
        &mut self,
        command: EditorValidationCommand,
    ) -> Result<(), EditorExtensionError> {
        self.extensions.insert(Descriptor::Validation(command))
    }

    pub fn register_asset_action(
        &mut self,
        action: EditorAssetAction,
    ) -> Result<(), EditorExtensionError> {
        self.extensions.insert(Descriptor::Asset(action))
    }

    pub fn register_panel(
        &mut self,
        panel: EditorPanelDescriptor,
    ) -> Result<(), EditorExtensionError> {
        self.extensions.insert(Descriptor::Panel(panel))
    }

    pub fn menu_items(&self) -> impl Iterator<Item = &EditorMenuExtension> {
        self.extensions.0.values().filter_map(|value| match value {
            Descriptor::Menu(item) => Some(item),
            _ => None,
        })
    }

    pub fn validation_commands(&self) -> impl Iterator<Item = &EditorValidationCommand> {
        self.extensions.0.values().filter_map(|value| match value {
            Descriptor::Validation(item) => Some(item),
            _ => None,
        })
    }

    pub fn asset_actions(&self) -> impl Iterator<Item = &EditorAssetAction> {
        self.extensions.0.values().filter_map(|value| match value {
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
        self.extensions.0.values().filter_map(|value| match value {
            Descriptor::Panel(item) => Some(item),
            _ => None,
        })
    }
}
