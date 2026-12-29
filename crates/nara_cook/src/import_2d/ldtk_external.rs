use super::{
    Budget, Import2dError, ImportedLdtkProject, Invalid, LdtkLayer, LdtkLevel, LdtkLevelNeighbour,
    MAX_CELLS, MAX_ELEMENTS, MAX_SOURCE_BYTES,
    ldtk::{Project, finish_project},
    resolve_image_path,
};
use serde::{Deserialize, de::DeserializeSeed};
use std::collections::BTreeSet;

// A project stub owns placement. Some exporters repeat it in the external file,
// while others only supply the level identity and layer instances there.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LevelSource {
    identifier: Option<String>,
    iid: Option<String>,
    px_wid: Option<u32>,
    px_hei: Option<u32>,
    world_x: Option<i32>,
    world_y: Option<i32>,
    world_depth: Option<i32>,
    #[serde(rename = "__neighbours")]
    neighbours: Option<Vec<LdtkLevelNeighbour>>,
    external_rel_path: Option<String>,
    layer_instances: Option<Vec<LdtkLayer>>,
}

struct ProjectBudget {
    bytes: usize,
    elements: usize,
}
impl ProjectBudget {
    fn parse<'de, T: Deserialize<'de>>(&mut self, bytes: &'de [u8]) -> Result<T, Import2dError> {
        self.bytes = self
            .bytes
            .checked_sub(bytes.len())
            .ok_or(Import2dError::SourceTooLarge)?;
        let mut parser = serde_json::Deserializer::from_slice(bytes);
        Budget {
            remaining: &mut self.elements,
            limit: MAX_CELLS,
            depth: 0,
        }
        .deserialize(&mut parser)?;
        parser.end()?;
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// Resolves project-relative level files once each, sharing one JSON budget.
/// External levels must contain concrete layers, so redirects cannot recurse.
pub fn import_ldtk_project_with_externals(
    bytes: &[u8],
    resolve_external: &mut dyn FnMut(&str) -> Result<Vec<u8>, Import2dError>,
) -> Result<ImportedLdtkProject, Import2dError> {
    parse_scoped("", bytes, resolve_external)
}

pub(super) fn parse_scoped(
    entry: &str,
    bytes: &[u8],
    resolve_external: &mut dyn FnMut(&str) -> Result<Vec<u8>, Import2dError>,
) -> Result<ImportedLdtkProject, Import2dError> {
    let mut budget = ProjectBudget {
        bytes: MAX_SOURCE_BYTES,
        elements: MAX_ELEMENTS,
    };
    let project: Project = budget.parse(bytes)?;
    let mut seen = BTreeSet::new();
    let mut levels = Vec::new();
    for mut level in project.levels {
        if level.layer_instances.is_none() {
            let path = level
                .external_rel_path
                .as_deref()
                .ok_or(Invalid("missing LDtk layerInstances or externalRelPath"))?;
            let path = resolve_image_path(entry, path)
                .map_err(|_| Invalid("invalid LDtk external path"))?
                .to_string();
            if !seen.insert(path.clone()) {
                return Err(Invalid("duplicate external LDtk level path"));
            }
            let file: LevelSource = budget.parse(&resolve_external(&path)?)?;
            if level.iid.is_none() || file.iid != level.iid {
                return Err(Invalid("external LDtk level iid mismatch"));
            }
            if file.layer_instances.is_none() {
                return Err(Invalid("cyclic or incomplete external LDtk level"));
            }
            if level.px_wid.zip(file.px_wid).is_some_and(|(a, b)| a != b)
                || level.px_hei.zip(file.px_hei).is_some_and(|(a, b)| a != b)
            {
                return Err(Invalid("external LDtk level size mismatch"));
            }
            level.identifier = level.identifier.or(file.identifier);
            level.px_wid = level.px_wid.or(file.px_wid);
            level.px_hei = level.px_hei.or(file.px_hei);
            level.world_x = level.world_x.or(file.world_x);
            level.world_y = level.world_y.or(file.world_y);
            level.world_depth = level.world_depth.or(file.world_depth);
            level.neighbours = level.neighbours.or(file.neighbours);
            level.layer_instances = file.layer_instances;
            level.external_rel_path = Some(path);
        }
        levels.push(LdtkLevel {
            identifier: level
                .identifier
                .ok_or(Invalid("missing LDtk level identifier"))?,
            iid: level.iid,
            px_wid: level.px_wid.ok_or(Invalid("missing LDtk level width"))?,
            px_hei: level.px_hei.ok_or(Invalid("missing LDtk level height"))?,
            world_x: level.world_x.unwrap_or_default(),
            world_y: level.world_y.unwrap_or_default(),
            world_depth: level.world_depth.unwrap_or_default(),
            neighbours: level.neighbours.unwrap_or_default(),
            external_rel_path: level.external_rel_path,
            layers: level
                .layer_instances
                .ok_or(Invalid("missing LDtk layers"))?,
        });
    }
    finish_project(project.defs, levels)
}
