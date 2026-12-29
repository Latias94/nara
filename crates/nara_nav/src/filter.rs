use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::asset::MAX_LINKS_PER_FACE;

/// Number of navigation areas addressable by a mask.
pub const AREA_COUNT: usize = u64::BITS as usize;
/// Default traversal multiplier for each navigation area.
pub const DEFAULT_AREA_COSTS: [f32; AREA_COUNT] = [1.0; AREA_COUNT];

/// Whether a traversal cost is finite and positive.
pub fn valid_cost(cost: f32) -> bool {
    cost.is_finite() && cost > 0.0
}

/// An authored or runtime area label in `0..64`. Unlabeled triangles use area zero.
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

/// Traversable areas and overrides for the mesh's cooked distance multipliers.
#[derive(Clone, Debug, PartialEq)]
pub struct NavQueryFilter {
    pub area_mask: NavAreaMask,
    pub(crate) overrides: [Option<f32>; AREA_COUNT],
}

impl Default for NavQueryFilter {
    fn default() -> Self {
        Self {
            area_mask: NavAreaMask::ALL,
            overrides: [None; AREA_COUNT],
        }
    }
}

impl NavQueryFilter {
    #[cfg(feature = "rollback")]
    pub(crate) fn write_digest(
        &self,
        digest: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        digest.push_u64(self.area_mask.0);
        for cost in self.overrides {
            crate::rollback::optional(digest, cost, nara_input::replay::CanonicalDigest::push_f32)?;
        }
        Ok(())
    }

    pub fn set_area_cost(&mut self, area: NavAreaId, cost: f32) -> Result<(), NavQueryError> {
        let slot = self
            .overrides
            .get_mut(usize::from(area.0))
            .ok_or(NavQueryError::InvalidArea(area))?;
        if !valid_cost(cost) {
            return Err(NavQueryError::InvalidCost);
        }
        *slot = Some(cost);
        Ok(())
    }

    /// Returns the explicit override, or one for an area without an override. During a query,
    /// areas without an override use the cooked value.
    #[must_use]
    pub fn area_cost(&self, area: NavAreaId) -> Option<f32> {
        self.overrides
            .get(usize::from(area.0))
            .map(|cost| cost.unwrap_or(1.0))
    }

    pub(crate) fn hodox(
        &self,
        profile: hodox::identity::AgentProfile,
    ) -> hodox::filter::NavQueryFilter {
        let mut filter = hodox::filter::NavQueryFilter::new(
            profile,
            hodox::filter::NavAreaMask(self.area_mask.0),
        );
        for (i, value) in self.overrides.iter().enumerate() {
            if let Some(cost) = value {
                filter.set_area_cost(
                    hodox::filter::NavAreaId::new(i as u8).unwrap(),
                    f64::from(*cost),
                );
            }
        }
        filter
    }
}

#[cfg(feature = "3d")]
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

#[cfg(feature = "3d")]
impl OffMeshLink3d {
    pub(crate) fn validate(self) -> Result<(), NavQueryError> {
        if !NavAreaMask::ALL.contains(self.area) {
            return Err(NavQueryError::InvalidArea(self.area));
        }
        if !valid_cost(self.cost_multiplier) {
            return Err(NavQueryError::InvalidCost);
        }
        Ok(())
    }
}

/// Admission policy for both directions of an off-mesh link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OffMeshLinkPolicy {
    #[default]
    Open,
    /// Refuse new routes and entries while allowing committed crossings to land.
    DrainOnly,
    /// Interrupt crossings using the same safe retreat as a removed link.
    Closed,
}

impl OffMeshLinkPolicy {
    pub(crate) fn permits(self, active: bool) -> bool {
        self == Self::Open || (self == Self::DrainOnly && active)
    }
}

/// Process-local handle to a link. IDs are unique across queries and mesh replacements.
/// Within a query they sort by registration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OffMeshLinkId(u64);

impl OffMeshLinkId {
    pub(crate) fn allocate() -> Result<Self, NavQueryError> {
        static NEXT_LINK_ID: AtomicU64 = AtomicU64::new(0);
        NEXT_LINK_ID
            .try_update(Relaxed, Relaxed, |next| next.checked_add(1))
            .map(Self)
            .map_err(|_| NavQueryError::LinkLimit)
    }
}

/// A rejected runtime edit to a navigation query.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum NavQueryError {
    #[error("invalid remaining gangplank dwell interval")]
    InvalidDwell,
    #[error("no navigation mesh is installed")]
    NoMesh,
    #[error("navigation triangle {0} does not exist")]
    InvalidTriangle(u32),
    #[error("navigation area {0:?} must be within 0..64")]
    InvalidArea(NavAreaId),
    #[error("navigation bounds must be finite and ordered")]
    InvalidBounds,
    #[error("navigation area transaction failed: {0:?}")]
    AreaEdit(hodox::TransactionError),
    #[error("navigation cost multipliers must be finite and positive")]
    InvalidCost,
    #[error("both navigation link endpoints must be finite and within snap distance of the mesh")]
    InvalidLinkEndpoints,
    #[error("off-mesh progress must be finite and within 0..=1")]
    InvalidLinkProgress,
    #[error("the saved position disagrees with the directed link and progress")]
    InvalidLinkPosition,
    #[error("no unique off-mesh link matches the saved direction, tag and area")]
    UnmatchedLink,
    #[error("the off-mesh link is unavailable under the current policy or filter")]
    LinkUnavailable,
    #[error("the off-mesh link duplicates a resolved crossing")]
    DuplicateLink,
    #[error(
        "navigation triangle {0} supports at most {MAX_LINKS_PER_FACE} incident off-mesh links"
    )]
    LinkDegree(u32),
    #[error("navigation link identifiers are exhausted")]
    LinkLimit,
}

/// Reachability on the selected navigation mesh.
#[derive(Clone, Debug, PartialEq)]
pub enum NavReachability<P> {
    /// A complete path to the projected destination.
    Reachable(P),
    /// The path to the closest reachable point to the requested destination.
    Partial(P),
    /// A mesh is installed, but no walkable start or route is available for the input.
    Unreachable,
    /// No mesh is installed or the search lacks conclusive evidence.
    Unknown,
}

impl<P> NavReachability<P> {
    pub(crate) fn from_search(search: crate::runtime::Search<(P, bool)>) -> Self {
        match search {
            Ok((path, false)) => Self::Reachable(path),
            Ok((path, true)) => Self::Partial(path),
            Err(hodox::SearchOutcome::Unreachable) => Self::Unreachable,
            Err(_) => Self::Unknown,
        }
    }
}
