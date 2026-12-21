use std::collections::BTreeMap;

use nara_asset::ImportError;
use nara_nav::{
    DEFAULT_AREA_COSTS, NAV_AREA_COUNT as AREA_COUNT, NavAreaId, NavMeshError, NavQueryError,
    is_valid_nav_cost as valid_cost,
};
use serde::{Deserialize, de::DeserializeOwned};

/// Maximum encoded size of a navigation recipe.
pub const MAX_NAV_RECIPE_SOURCE_BYTES: usize = 4 * 1024 * 1024;

pub(super) const fn recipe_version() -> u16 {
    1
}

pub(super) fn parse_recipe<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ImportError> {
    if bytes.len() > MAX_NAV_RECIPE_SOURCE_BYTES {
        return Err(ImportError::SourceTooLarge {
            actual: bytes.len(),
            limit: MAX_NAV_RECIPE_SOURCE_BYTES,
        });
    }
    ron::Options::default()
        .with_recursion_limit(32)
        .from_bytes(bytes)
        .map_err(ImportError::adapter)
}

pub(super) fn validate_version(version: u16) -> Result<(), ImportError> {
    if version != recipe_version() {
        return Err(ImportError::adapter(format!(
            "unsupported navigation recipe version {version}"
        )));
    }
    Ok(())
}

pub(super) fn decode_area_costs(
    recipe: BTreeMap<u8, f32>,
) -> Result<[f32; AREA_COUNT], ImportError> {
    let mut area_costs = DEFAULT_AREA_COSTS;
    for (area, cost) in recipe {
        let slot = area_costs
            .get_mut(usize::from(area))
            .ok_or_else(|| ImportError::adapter(NavQueryError::InvalidArea(NavAreaId(area))))?;
        if !valid_cost(cost) {
            return Err(ImportError::adapter(NavMeshError::InvalidAreaCost(
                NavAreaId(area),
            )));
        }
        *slot = cost;
    }
    Ok(area_costs)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "[f32; N]: Deserialize<'de>"))]
pub(super) struct OffMeshLinkSource<const N: usize> {
    pub(super) start: [f32; N],
    pub(super) end: [f32; N],
    #[serde(default)]
    pub(super) bidirectional: bool,
    #[serde(default = "default_link_cost")]
    pub(super) cost_multiplier: f32,
    #[serde(default)]
    pub(super) area: u8,
    #[serde(default)]
    pub(super) tag: u32,
    #[serde(default = "default_link_snap_distance")]
    pub(super) max_snap_distance: f32,
}

fn default_link_cost() -> f32 {
    1.0
}

fn default_link_snap_distance() -> f32 {
    0.5
}
