const AREA_COUNT: usize = u64::BITS as usize;

/// A runtime area label in `0..64`. Cooked triangles start in area zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NavAreaId(pub u8);

/// A bit for each admitted [`NavAreaId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavAreaMask(pub u64);

impl NavAreaMask {
    pub const ALL: Self = Self(u64::MAX);
    pub const NONE: Self = Self(0);

    #[must_use]
    pub fn from_area(area: NavAreaId) -> Self {
        Self(1_u64.checked_shl(u32::from(area.0)).unwrap_or(0))
    }

    #[must_use]
    pub fn contains(self, area: NavAreaId) -> bool {
        self.0 & Self::from_area(area).0 != 0
    }
}

impl Default for NavAreaMask {
    fn default() -> Self {
        Self::ALL
    }
}

impl std::ops::BitOr for NavAreaMask {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Traversable areas and positive, finite distance multipliers. All areas cost one by default.
#[derive(Clone, Debug, PartialEq)]
pub struct NavQueryFilter {
    pub area_mask: NavAreaMask,
    area_costs: [f32; AREA_COUNT],
}

impl Default for NavQueryFilter {
    fn default() -> Self {
        Self {
            area_mask: NavAreaMask::ALL,
            area_costs: [1.0; AREA_COUNT],
        }
    }
}

impl NavQueryFilter {
    pub fn set_area_cost(&mut self, area: NavAreaId, cost: f32) -> Result<(), NavQueryError> {
        let slot = self
            .area_costs
            .get_mut(usize::from(area.0))
            .ok_or(NavQueryError::InvalidArea(area))?;
        if !cost.is_finite() || cost <= 0.0 {
            return Err(NavQueryError::InvalidCost);
        }
        *slot = cost;
        Ok(())
    }

    #[must_use]
    pub fn area_cost(&self, area: NavAreaId) -> Option<f32> {
        self.area_costs.get(usize::from(area.0)).copied()
    }

    pub(super) fn cost(&self, area: NavAreaId) -> f64 {
        f64::from(self.area_costs[usize::from(area.0)])
    }

    pub(super) fn minimum_cost(&self) -> f64 {
        f64::from(
            self.area_costs
                .iter()
                .enumerate()
                .filter(|(index, _)| self.area_mask.contains(NavAreaId(*index as u8)))
                .map(|(_, &cost)| cost)
                .fold(f32::INFINITY, f32::min),
        )
    }
}

/// A world-space crossing between two mesh locations, for example a jump or ladder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffMeshLink3d {
    pub start: nara_core::Vec3,
    pub end: nara_core::Vec3,
    pub bidirectional: bool,
    /// A positive, finite factor applied to the crossing distance in addition to the area cost.
    pub cost_multiplier: f32,
    pub area: NavAreaId,
    /// A game-defined identifier reported in the path's link metadata.
    pub tag: u32,
}

/// Handle to a link registered on the current navigation query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OffMeshLinkId(pub(super) u64);

/// A rejected runtime edit to a navigation query.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum NavQueryError {
    #[error("no navigation mesh is installed")]
    NoMesh,
    #[error("navigation triangle {0} does not exist")]
    InvalidTriangle(u32),
    #[error("navigation area {0:?} must be within 0..64")]
    InvalidArea(NavAreaId),
    #[error("navigation cost multipliers must be finite and positive")]
    InvalidCost,
    #[error("both navigation link endpoints must be finite and within snap distance of the mesh")]
    InvalidLinkEndpoints,
    #[error("navigation link identifiers are exhausted")]
    LinkLimit,
}
