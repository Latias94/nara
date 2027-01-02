//! Logical slot namespaces. The slash is part of a hashed key, never a path separator.
use std::{fmt, str::FromStr};

use crate::{SaveError, SaveSlotKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaveSlotClass {
    Manual,
    QuickSave,
    BattleAutosave,
    CampaignIronman,
}

impl SaveSlotClass {
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::QuickSave => "quick",
            Self::BattleAutosave => "battle_auto",
            Self::CampaignIronman => "ironman",
        }
    }

    pub(crate) fn split(key: &str) -> Option<(Self, &str)> {
        let (prefix, name) = key.split_once('/')?;
        let class = [
            Self::Manual,
            Self::QuickSave,
            Self::BattleAutosave,
            Self::CampaignIronman,
        ]
        .into_iter()
        .find(|class| class.prefix() == prefix)?;
        Some((class, name))
    }
}

/// A class and a single portable name. Use [Self::key] for backend calls or
/// [Self::as_str] for the blocking store and manager APIs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopedSlotId {
    class: SaveSlotClass,
    key: SaveSlotKey,
}

impl ScopedSlotId {
    pub fn new(class: SaveSlotClass, name: &str) -> Result<Self, SaveError> {
        SaveSlotKey::validate_component(name)?;
        Ok(Self {
            class,
            key: SaveSlotKey(format!("{}/{name}", class.prefix())),
        })
    }

    pub fn class(&self) -> SaveSlotClass {
        self.class
    }
    pub fn name(&self) -> &str {
        &self.as_str()[self.class.prefix().len() + 1..]
    }
    pub fn key(&self) -> &SaveSlotKey {
        &self.key
    }
    pub fn as_str(&self) -> &str {
        self.key.as_str()
    }
}

impl FromStr for ScopedSlotId {
    type Err = SaveError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (class, name) =
            SaveSlotClass::split(value).ok_or_else(|| SaveError::InvalidSlot(value.into()))?;
        Self::new(class, name)
    }
}

impl fmt::Display for ScopedSlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ScopedSlotId> for SaveSlotKey {
    fn from(id: ScopedSlotId) -> Self {
        id.key
    }
}

/// Filter an existing catalog in input order without admitting unscoped keys.
pub fn list_by_class<'a>(
    slots: impl IntoIterator<Item = &'a ScopedSlotId>,
    class: SaveSlotClass,
) -> impl Iterator<Item = &'a ScopedSlotId> {
    slots.into_iter().filter(move |slot| slot.class == class)
}
