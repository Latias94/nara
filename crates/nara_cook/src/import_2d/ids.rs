//! Identity checks shared by source validation and lowering of caller-edited maps.
//! Preview permits absent layer IDs. Scene lowering requires them for stable keys.
use super::{Import2dError, LdtkEntity, LdtkLayer, LdtkLevel};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct TiledIds {
    layers: BTreeSet<u32>,
    objects: BTreeSet<u32>,
}

impl TiledIds {
    pub(super) fn layer(&mut self, id: u32, name: &str) -> Result<(), Import2dError> {
        if id == 0 {
            return Err(Import2dError::InvalidLayerId {
                format: "Tiled",
                layer: name.to_owned(),
                reason: "layer id must be non-zero",
            });
        }
        if !self.layers.insert(id) {
            return Err(Import2dError::DuplicateLayerId {
                format: "Tiled",
                id: id.to_string(),
                layer: name.to_owned(),
            });
        }
        Ok(())
    }

    pub(super) fn object(&mut self, id: u32, name: &str) -> Result<(), Import2dError> {
        if id == 0 {
            return Err(Import2dError::InvalidObjectId {
                format: "Tiled",
                layer: name.to_owned(),
                reason: "object id must be non-zero",
            });
        }
        if !self.objects.insert(id) {
            return Err(Import2dError::DuplicateObjectId {
                format: "Tiled",
                id: id.to_string(),
                layer: name.to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct LdtkIds<'a> {
    levels: BTreeSet<&'a str>,
    layers: BTreeSet<&'a str>,
    entities: BTreeSet<&'a str>,
}

impl<'a> LdtkIds<'a> {
    pub(super) fn level(&mut self, level: &'a LdtkLevel) -> Result<(), Import2dError> {
        if let Some(iid) = level.iid.as_deref() {
            if iid.trim().is_empty() {
                return Err(Import2dError::InvalidLayerId {
                    format: "LDtk",
                    layer: level.identifier.clone(),
                    reason: "level iid must be non-empty",
                });
            }
            if !self.levels.insert(iid) {
                return Err(Import2dError::DuplicateLayerId {
                    format: "LDtk",
                    id: iid.to_owned(),
                    layer: level.identifier.clone(),
                });
            }
        }
        Ok(())
    }

    pub(super) fn layer(
        &mut self,
        iid: &'a str,
        level: &LdtkLevel,
        layer: &LdtkLayer,
    ) -> Result<(), Import2dError> {
        if iid.trim().is_empty() {
            return Err(Import2dError::InvalidLayerId {
                format: "LDtk",
                layer: format!("{}/{}", level.identifier, layer.identifier),
                reason: "layer iid must be non-empty",
            });
        }
        if !self.layers.insert(iid) {
            return Err(Import2dError::DuplicateLayerId {
                format: "LDtk",
                id: iid.to_owned(),
                layer: format!("{}/{}", level.identifier, layer.identifier),
            });
        }
        Ok(())
    }

    pub(super) fn entity(
        &mut self,
        entity: &'a LdtkEntity,
        level: &LdtkLevel,
        layer: &LdtkLayer,
    ) -> Result<(), Import2dError> {
        let Some(iid) = entity.iid.as_deref() else {
            return Ok(());
        };
        if iid.trim().is_empty() {
            return Err(Import2dError::InvalidObjectId {
                format: "LDtk",
                layer: format!("{}/{}", level.identifier, layer.identifier),
                reason: "entity iid must be non-empty",
            });
        }
        if !self.entities.insert(iid) {
            return Err(Import2dError::DuplicateObjectId {
                format: "LDtk",
                id: iid.to_owned(),
                layer: format!("{}/{}", level.identifier, layer.identifier),
            });
        }
        Ok(())
    }
}
