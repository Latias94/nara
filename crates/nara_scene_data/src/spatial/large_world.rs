use nara_core::{Aabb3d, AssetId, Vec3};
use nara_ecs::{Component, Resource};

use super::Transform;

/// Tracks this entity's propagated translation when choosing the local world origin.
/// If several anchors exist, the lowest entity UUID takes precedence. Anchors without a UUID
/// follow in entity order.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[require(Transform)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        id = "nara.FloatingOrigin3d",
        version = 1,
        group = "Large World",
        default,
        authoring_initial
    )
)]
pub struct FloatingOrigin3d;

#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct FloatingOriginSettings3d {
    pub rebase_threshold: f32,
    /// Zero disables quantization. Positive values snap the shift to the nearest grid point.
    pub grid_snap: f32,
    pub enabled: bool,
    pub axis_mask: [bool; 3],
}

impl Default for FloatingOriginSettings3d {
    fn default() -> Self {
        Self {
            rebase_threshold: 1024.0,
            grid_snap: 0.0,
            enabled: true,
            axis_mask: [true; 3],
        }
    }
}

#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct WorldOriginOffset3d {
    pub accumulated_offset: [f64; 3],
    pub generation: u64,
    pub last_delta: Vec3,
}

impl WorldOriginOffset3d {
    #[must_use]
    pub fn local_to_world_f64(self, local: Vec3) -> [f64; 3] {
        let local = local.to_array();
        std::array::from_fn(|i| f64::from(local[i]) + self.accumulated_offset[i])
    }

    #[must_use]
    pub fn world_f64_to_local(self, world: [f64; 3]) -> Vec3 {
        Vec3::from_array(std::array::from_fn(|i| {
            (world[i] - self.accumulated_offset[i]) as f32
        }))
    }
}

/// Stable 3D world-partition region identity pairing a scene asset with its 3D integer grid cell.
///
/// Uses explicit `x`/`y`/`z` coordinates so it derives deterministic `Ord`, `Hash`, `SchemaValue`,
/// and `serde` without requiring fixed-array schema codecs or `glam/serde`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RegionId {
    pub scene: AssetId,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl RegionId {
    #[must_use]
    pub const fn new(scene: AssetId, coord: [i32; 3]) -> Self {
        Self {
            scene,
            x: coord[0],
            y: coord[1],
            z: coord[2],
        }
    }

    #[must_use]
    pub const fn from_ivec3(scene: AssetId, coord: nara_core::IVec3) -> Self {
        Self {
            scene,
            x: coord.x,
            y: coord.y,
            z: coord.z,
        }
    }

    #[must_use]
    pub const fn coord(self) -> [i32; 3] {
        [self.x, self.y, self.z]
    }

    #[must_use]
    pub const fn ivec3(self) -> nara_core::IVec3 {
        nara_core::IVec3::new(self.x, self.y, self.z)
    }
}

/// Immutable home identity for a persistent world-partition entity across chunk unload/reload,
/// save/load, and cross-region ownership migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PersistentPlacementId {
    pub home_region: RegionId,
    pub entity: nara_core::EntityUuid,
}

impl PersistentPlacementId {
    #[must_use]
    pub const fn new(home_region: RegionId, entity: nara_core::EntityUuid) -> Self {
        Self {
            home_region,
            entity,
        }
    }
}

/// A closed box in absolute partition coordinates, independent of the current world origin.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
pub struct WorldPartitionBounds3d {
    min: WorldPoint3d,
    max: WorldPoint3d,
}

/// Double-precision absolute 3D world point that derives both `SchemaValue` and `serde`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WorldPoint3d {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl WorldPoint3d {
    #[must_use]
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    #[must_use]
    pub const fn from_array(coords: [f64; 3]) -> Self {
        Self {
            x: coords[0],
            y: coords[1],
            z: coords[2],
        }
    }

    #[must_use]
    pub const fn to_array(self) -> [f64; 3] {
        [self.x, self.y, self.z]
    }

    #[must_use]
    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && self.z.is_finite()
    }
}

impl From<[f64; 3]> for WorldPoint3d {
    fn from(coords: [f64; 3]) -> Self {
        Self::from_array(coords)
    }
}

impl From<WorldPoint3d> for [f64; 3] {
    fn from(point: WorldPoint3d) -> Self {
        point.to_array()
    }
}

impl WorldPartitionBounds3d {
    /// Returns `None` if either endpoint is nonfinite or inverted on any axis.
    #[must_use]
    pub fn new(min: [f64; 3], max: [f64; 3]) -> Option<Self> {
        let bounds = Self {
            min: min.into(),
            max: max.into(),
        };
        bounds.is_valid().then_some(bounds)
    }

    #[must_use]
    pub const fn min(self) -> [f64; 3] {
        self.min.to_array()
    }

    #[must_use]
    pub const fn max(self) -> [f64; 3] {
        self.max.to_array()
    }

    fn is_valid(self) -> bool {
        self.min()
            .into_iter()
            .zip(self.max())
            .all(|(min, max)| min.is_finite() && max.is_finite() && min <= max)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldPartitionCell {
    pub coord: [i32; 3],
    pub scene: AssetId,
    /// Optional distant representation in the same absolute cell.
    pub hlod_scene: Option<AssetId>,
    /// Absolute bounds. Omit to use the cube at `coord * cell_size`.
    pub bounds: Option<WorldPartitionBounds3d>,
    pub priority: i32,
}

/// Controls additive streaming of scenes authored in absolute world coordinates.
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct WorldPartitionGrid {
    pub cell_size: f32,
    pub load_radius: f32,
    pub unload_radius: f32,
    pub max_concurrent_preloads: usize,
    pub max_activations_per_frame: usize,
    pub cells: Vec<WorldPartitionCell>,
}

impl Default for WorldPartitionGrid {
    fn default() -> Self {
        Self {
            cell_size: 256.0,
            load_radius: 256.0,
            unload_radius: 384.0,
            max_concurrent_preloads: 4,
            max_activations_per_frame: 1,
            cells: Vec::new(),
        }
    }
}

impl WorldPartitionGrid {
    #[must_use]
    pub fn has_valid_distances(&self) -> bool {
        self.cell_size.is_finite()
            && self.cell_size > 0.0
            && self.load_radius.is_finite()
            && self.load_radius >= 0.0
            && self.unload_radius.is_finite()
            && self.unload_radius > self.load_radius
    }
}

/// A loader of nearby cells and trigger for streaming volumes.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[require(Transform)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        id = "nara.StreamingSource3d",
        version = 1,
        group = "Large World",
        default,
        authoring_initial
    )
)]
pub struct StreamingSource3d {
    /// Replaces the grid's load radius and retains its load-to-unload margin.
    pub radius_override: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
pub enum StreamingVolumeShape3d {
    #[cfg_attr(feature = "schema", schema(discriminant = 0))]
    Sphere { radius: f32 },
    #[cfg_attr(feature = "schema", schema(discriminant = 1))]
    Box { bounds: Aabb3d },
}

impl StreamingVolumeShape3d {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match *self {
            Self::Sphere { radius } => radius.is_finite() && radius >= 0.0,
            Self::Box { bounds } => Aabb3d::new(bounds.min(), bounds.max()).is_some(),
        }
    }
}

/// Pins scenes while a streaming source occupies the shape in this entity's local frame.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(Transform)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        id = "nara.StreamingVolume3d",
        validate = Self::validate,
        version = 1,
        group = "Large World",
        default,
        authoring_initial
    )
)]
pub struct StreamingVolume3d {
    pub shape: StreamingVolumeShape3d,
    /// Additional local distance a source must travel before releasing this volume.
    #[cfg_attr(feature = "schema", schema(range(min_inclusive = 0.0)))]
    pub exit_margin: f32,
    #[cfg_attr(feature = "schema", schema(asset_demand = deferred))]
    pub scenes: Vec<AssetId>,
}

#[cfg(feature = "schema")]
impl StreamingVolume3d {
    fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if !self.exit_margin.is_finite() || self.exit_margin < 0.0 || !self.shape.is_valid() {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "shape",
                "a finite volume and non-negative radius and exit margin",
            ));
        }
        Ok(())
    }
}

impl Default for StreamingVolume3d {
    fn default() -> Self {
        Self {
            shape: StreamingVolumeShape3d::Sphere { radius: 64.0 },
            exit_margin: 8.0,
            scenes: Vec::new(),
        }
    }
}

/// Authored grid configuration. A live instance supplies the partition configuration for a world.
#[derive(Component, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::Schema), schema(
    id = "nara.WorldPartitionGrid", version = 1, group = "Large World", default, authoring_initial,
    validate = Self::validate_schema
))]
pub struct WorldPartitionGridSource {
    pub cell_size: f32,
    pub load_radius: f32,
    pub unload_radius: f32,
    pub max_concurrent_preloads: u32,
    pub max_activations_per_frame: u32,
    pub cells: Vec<WorldPartitionCellSource>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
pub struct WorldPartitionCellSource {
    pub coord: nara_core::IVec3,
    #[cfg_attr(feature = "schema", schema(asset_demand = deferred))]
    pub scene: AssetId,
    #[cfg_attr(feature = "schema", schema(default, asset_demand = deferred))]
    pub hlod_scene: Option<AssetId>,
    pub bounds: Option<WorldPartitionBounds3d>,
    pub priority: i32,
}

impl Default for WorldPartitionGridSource {
    fn default() -> Self {
        let grid = WorldPartitionGrid::default();
        Self {
            cell_size: grid.cell_size,
            load_radius: grid.load_radius,
            unload_radius: grid.unload_radius,
            max_concurrent_preloads: grid.max_concurrent_preloads as u32,
            max_activations_per_frame: grid.max_activations_per_frame as u32,
            cells: Vec::new(),
        }
    }
}

impl From<&WorldPartitionGridSource> for WorldPartitionGrid {
    fn from(source: &WorldPartitionGridSource) -> Self {
        Self {
            cell_size: source.cell_size,
            load_radius: source.load_radius,
            unload_radius: source.unload_radius,
            max_concurrent_preloads: source.max_concurrent_preloads as usize,
            max_activations_per_frame: source.max_activations_per_frame as usize,
            cells: source
                .cells
                .iter()
                .map(|cell| WorldPartitionCell {
                    coord: cell.coord.to_array(),
                    scene: cell.scene,
                    hlod_scene: cell.hlod_scene,
                    bounds: cell.bounds,
                    priority: cell.priority,
                })
                .collect(),
        }
    }
}

#[cfg(feature = "schema")]
impl WorldPartitionGridSource {
    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if !WorldPartitionGrid::from(self).has_valid_distances() {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "unload_radius",
                "finite radii with 0 <= load_radius < unload_radius and a positive cell_size",
            ));
        }
        if self
            .cells
            .iter()
            .any(|cell| cell.bounds.is_some_and(|bounds| !bounds.is_valid()))
        {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "cells",
                "finite and ordered absolute bounds",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod region_id_tests {
    use super::*;

    #[test]
    fn region_id_and_persistent_placement_preserve_3d_coords_and_order() {
        let a = AssetId::try_from_bytes([1; 16]).unwrap();
        let r0 = RegionId::new(a, [0, 0, -1]);
        let r1 = RegionId::new(a, [0, 0, 0]);
        let r2 = RegionId::from_ivec3(a, nara_core::IVec3::new(0, 0, 1));
        assert!(r0 < r1 && r1 < r2);
        assert_eq!(r2.coord(), [0, 0, 1]);
        assert_eq!(r2.ivec3(), nara_core::IVec3::new(0, 0, 1));

        let entity = nara_core::EntityUuid::try_from_bytes([2; 16]).unwrap();
        let placement = PersistentPlacementId::new(r1, entity);
        assert_eq!(placement.home_region, r1);
        assert_eq!(placement.entity, entity);

        #[cfg(feature = "schema")]
        {
            let encoded = nara_reflect::SchemaValue::encode(&placement).unwrap();
            let decoded: PersistentPlacementId =
                nara_reflect::SchemaValue::decode((&encoded).into(), "placement").unwrap();
            assert_eq!(decoded, placement);
        }
    }
}
