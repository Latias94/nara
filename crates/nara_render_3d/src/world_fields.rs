//! Neutral submission-scoped world field keys and coordinate metadata shared across
//! `nara_world_3d` producers and downstream `nara_vfx_3d` / `nara_gi_3d` / `nara_render_3d`
//! consumers without introducing reverse crate dependencies.

use nara_render_core::gpu::GraphResourceKey;
use nara_render_data::RenderLayers;

/// Submission-scoped world field texture keys produced in [`crate::RenderFeature3dStage::PreVisibility`].
pub struct WorldFieldShared;

impl WorldFieldShared {
    /// Cascaded world-space surface accumulation `D2Array` (`Rgba16Float` or `Rgba8Unorm`):
    /// channels encode `[snow, wetness, litter, frost]`, each in `[0, 1]`.
    pub const ACCUMULATION: GraphResourceKey =
        GraphResourceKey::new("nara.world_3d", "surface_accumulation");

    /// World-space terrain height & surface normal `D2` (`Rgba16Float`):
    /// channels encode `[height_m_relative_to_origin_y, normal_x, normal_z, valid_mask]`.
    pub const TERRAIN_HEIGHT: GraphResourceKey =
        GraphResourceKey::new("nara.world_3d", "terrain_height");

    /// World-space hydrology & winter ice `D2` (`Rgba16Float`):
    /// channels encode `[water_surface_y_relative_to_origin_y, flow_vx, flow_vz, ice_thickness]`.
    /// Dry (non-water) texels store [`Self::HYDROLOGY_DRY_HEIGHT`]; valid water surface heights
    /// are clamped to `[Self::HYDROLOGY_MIN_VALID_HEIGHT, 65504.0]`.
    pub const HYDROLOGY: GraphResourceKey =
        GraphResourceKey::new("nara.world_3d", "hydrology_field");

    /// Sentinel stored in channel 0 (`water_surface_y`) of [`Self::HYDROLOGY`] for dry texels.
    pub const HYDROLOGY_DRY_HEIGHT: f32 = -nara_core::MAX_HALF_FLOAT;

    /// Lowest valid channel-0 height for wet texels in [`Self::HYDROLOGY`].
    pub const HYDROLOGY_MIN_VALID_HEIGHT: f32 = -65472.0;

    /// Fraction of `ice_thickness` rising above mean water surface (shared by water, buoyancy, and VFX).
    pub const ICE_FREEBOARD_RATIO: f32 = 0.1;

    // Water-2A
    /// Wave-coupled 4-depth logarithmic underwater caustics `D2` (`Rgba16Float`):
    /// channels encode focusing intensity at depth slices `[0.75, 2.25, 6.75, 20.25] m`
    /// anchored to a world-snapped periodic tile.
    pub const WATER_CAUSTICS: GraphResourceKey =
        GraphResourceKey::new("nara.world_3d", "water_caustics");
}

/// World-space horizontal bounds mapping XZ positions into `[0, 1]^2` UV coordinates for a
/// neutral world field texture, with `f64` origins for floating-origin precision.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldFieldBounds3d {
    /// World-space minimum corner `(min_x, min_z)` in meters.
    pub min_xz: [f64; 2],
    /// Positive horizontal span `(size_x, size_z)` in meters.
    pub extent_xz: [f32; 2],
    /// Reference Y origin in meters subtracted from stored world heights.
    pub height_origin_y: f64,
}

impl WorldFieldBounds3d {
    /// Converts absolute bounds to camera-relative `[rel_min_x, rel_min_z, inv_size_x, inv_size_z]`
    /// for GPU shaders whose positions are relative to `camera_origin`.
    #[must_use]
    pub fn camera_relative_uv_params(self, camera_origin: [f64; 3]) -> [f32; 4] {
        let rel_min_x = (self.min_xz[0] - camera_origin[0]) as f32;
        let rel_min_z = (self.min_xz[1] - camera_origin[2]) as f32;
        let inv_x = if self.extent_xz[0] > 0.0 {
            self.extent_xz[0].recip()
        } else {
            0.0
        };
        let inv_z = if self.extent_xz[1] > 0.0 {
            self.extent_xz[1].recip()
        } else {
            0.0
        };
        [rel_min_x, rel_min_z, inv_x, inv_z]
    }

    /// Relative Y offset `(height_origin_y - camera_origin_y)` added to sampled heights.
    #[must_use]
    pub fn camera_relative_height_offset(self, camera_origin: [f64; 3]) -> f32 {
        (self.height_origin_y - camera_origin[1]) as f32
    }
}

/// Published in [`crate::ViewMetadata`] for [`WorldFieldShared::ACCUMULATION`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldAccumulationFieldMetadata {
    /// Active cascade bounds ordered from finest (layer 0) to coarsest.
    pub cascades: [WorldFieldBounds3d; 3],
    pub cascade_count: u32,
    /// Render layers covered by this published field.
    pub render_layers: RenderLayers,
}

/// Published in [`crate::ViewMetadata`] for [`WorldFieldShared::TERRAIN_HEIGHT`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldTerrainHeightFieldMetadata {
    pub bounds: WorldFieldBounds3d,
    /// Render layers of the terrain represented by this field.
    pub render_layers: RenderLayers,
}

/// Published in [`crate::ViewMetadata`] for [`WorldFieldShared::HYDROLOGY`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldHydrologyFieldMetadata {
    pub bounds: WorldFieldBounds3d,
    /// Render layers of the water/river sources represented by this field.
    pub render_layers: RenderLayers,
}

// Water-2A
/// Published in [`crate::ViewMetadata`] when [`WorldFieldShared::WATER_CAUSTICS`] is active for a view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterCausticsMetadata3d {
    /// Owning `Water3d` entity whose wave field produced this caustics map.
    pub water_entity: nara_ecs::Entity,
    /// World-snapped periodic horizontal tile bounds and reference water surface Y.
    pub bounds: WorldFieldBounds3d,
    /// Four logarithmic sample depths in meters (default `[0.75, 2.25, 6.75, 20.25]`).
    pub slice_depths: [f32; 4],
    /// Global caustic projection strength multiplier.
    pub strength: f32,
    /// Volumetric caustic godray modulation strength in underwater froxel lighting.
    pub shaft_strength: f32,
    /// Chromatic dispersion scale (`1.0` on Desktop/BalancedUma, `0.0` on CompactTbdr).
    pub dispersion_scale: f32,
    /// Refracted downward light travel direction inside water (`refract(light_dir, +Y, 0.75)`).
    pub refracted_light_dir: [f32; 3],
    /// Travel direction of the source directional light that generated these caustics.
    pub light_direction: [f32; 3],
    /// Tile resolution in texels (`256` on Desktop/BalancedUma, `128` on CompactTbdr).
    pub resolution: u32,
}

/// Owned FFT ocean wave source published by `WaterFeature3d` in `FeatureHook::Compute`
/// on `ViewBlackboard` for `WaterCausticsFeature3d` without cross-module coupling.
#[derive(Clone)]
pub struct ActiveWaterCausticSource3d {
    pub entity: nara_ecs::Entity,
    pub water: nara_render_data_3d::Water3d,
    pub world_from_local: nara_core::Affine3A,
    pub local_from_world: nara_core::Affine3A,
    pub origin_exempt: bool,
    pub elapsed: f64,
    pub time: f32,
    pub spectrum: Option<nara_render_data_3d::OceanSpectrumConfig>,
    pub displacement: Option<wgpu::TextureView>,
    pub normal: Option<wgpu::TextureView>,
    pub ocean_allocation_id: Option<nara_render_core::gpu::GpuAllocationId>,
}

/// Stable identity of the contributing sources, independent of camera iteration order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorldFieldScope(u64);

impl WorldFieldScope {
    pub fn new(sources: impl IntoIterator<Item = nara_ecs::Entity>, layers: RenderLayers) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut ids: Vec<_> = sources.into_iter().collect();
        ids.sort_unstable();
        let mut hash = DefaultHasher::new();
        ids.hash(&mut hash);
        layers.bits().hash(&mut hash);
        Self(hash.finish())
    }

    /// Distinguishes the anchor and field origin domains for a shared field's history.
    #[must_use]
    pub fn with_origin_domains(self, anchor_exempt: bool, field_exempt: bool) -> Self {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

        Self(BuildHasherDefault::<DefaultHasher>::new().hash_one((
            self,
            anchor_exempt,
            field_exempt,
        )))
    }

    pub fn key(self, field: GraphResourceKey) -> GraphResourceKey {
        field.scoped(std::num::NonZeroU64::new(self.0).unwrap_or(std::num::NonZeroU64::MIN))
    }
}
