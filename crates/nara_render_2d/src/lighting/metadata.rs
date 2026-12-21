#[cfg(any(feature = "wgpu", test))]
use nara_asset::AssetResolver;
#[cfg(any(feature = "wgpu", test))]
use nara_render_core::image::ImageAsset;

use super::{
    Color, Entity, ExtractedDirectionalLight2d, GlobalTransform, LightInfluence2d,
    LightOccluderOptions2d, LightTransmittance2d, LightingRaster2d, LightingSnap2d, LocalLight,
    SelfShadow2d, Vec3, World, nonnegative_rgb,
};
#[cfg(any(feature = "wgpu", test))]
use super::{LightMaskChannel2d, LocalLightOptics2d, Vec2};

#[derive(Debug, Clone, Copy)]
pub(crate) struct LightMetadata2d {
    pub(crate) entity: Entity,
    pub(crate) influence: LightInfluence2d,
}

impl LightMetadata2d {
    pub(super) fn capture(world: &World, entity: Entity) -> Self {
        let mut influence = world
            .get::<LightInfluence2d>(entity)
            .copied()
            .unwrap_or_default();
        influence.z_range = influence
            .z_range
            .filter(|z| z.min.is_finite() && z.max.is_finite() && z.min <= z.max);
        influence.mix_weight = bounded(influence.mix_weight, 0.0, 1.0, 1.0);
        Self { entity, influence }
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(super) fn requires_receiver(self) -> bool {
        self.influence.z_range.is_some() || self.influence.mask_channel != LightMaskChannel2d::None
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SelectedLocalLight2d {
    pub(crate) light: LocalLight,
    pub(crate) metadata: LightMetadata2d,
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) uses_shadow_field: bool,
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) optics: LocalLightOptics2d,
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) cookie_basis: [f32; 4],
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) cookie: Option<ImageAsset>,
}

impl SelectedLocalLight2d {
    pub(super) fn capture(
        world: &World,
        metadata: LightMetadata2d,
        light: LocalLight,
        transform: &GlobalTransform,
    ) -> Self {
        #[cfg(not(any(feature = "wgpu", test)))]
        let _ = (world, transform);
        #[cfg(any(feature = "wgpu", test))]
        let (optics, cookie, cookie_basis) = {
            let mut optics = world
                .get::<LocalLightOptics2d>(metadata.entity)
                .cloned()
                .unwrap_or_default();
            optics.height = nonnegative_height(optics.height);
            optics.falloff_exponent = bounded(optics.falloff_exponent, 0.25, 16.0, 2.0);
            if !optics.cookie_uv_scale.is_finite() || optics.cookie_uv_scale.cmpeq(Vec2::ZERO).any()
            {
                optics.cookie_uv_scale = Vec2::ONE;
            }
            if !optics.cookie_uv_offset.is_finite() {
                optics.cookie_uv_offset = Vec2::ZERO;
            }
            let mapping = optics.cookie.as_ref().and_then(|_| {
                let basis = crate::projected_affine(transform)?.matrix2;
                let (mut x, mut y) = (basis.x_axis.as_dvec2(), basis.y_axis.as_dvec2());
                if matches!(light, LocalLight::Spot(_)) {
                    let direction = world
                        .get::<super::SpotLight2d>(metadata.entity)?
                        .direction
                        .as_dvec2()
                        .try_normalize()?;
                    (x, y) = (
                        x * direction.x + y * direction.y,
                        y * direction.x - x * direction.y,
                    );
                }
                let x = x.try_normalize()?;
                let y = y.try_normalize()?;
                let area = x.perp_dot(y);
                let rows = [
                    (y.y / area) as f32,
                    (-y.x / area) as f32,
                    (x.y / area) as f32,
                    (-x.x / area) as f32,
                ];
                rows.into_iter().all(f32::is_finite).then_some(rows)
            });
            let cookie = mapping.and_then(|_| {
                AssetResolver::<ImageAsset>::resolve(world, optics.cookie.as_ref())
                    .value
                    .cloned()
            });
            (optics, cookie, mapping.unwrap_or([1.0, 0.0, 0.0, -1.0]))
        };

        Self {
            light,
            metadata,
            #[cfg(any(feature = "wgpu", test))]
            uses_shadow_field: false,
            #[cfg(any(feature = "wgpu", test))]
            optics,
            #[cfg(any(feature = "wgpu", test))]
            cookie_basis,
            #[cfg(any(feature = "wgpu", test))]
            cookie,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SelectedDirectionalLight2d {
    pub(crate) light: ExtractedDirectionalLight2d,
    pub(crate) metadata: LightMetadata2d,
    #[cfg(any(feature = "wgpu", test))]
    pub(crate) uses_shadow_field: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct CasterMetadata2d {
    pub(crate) owner: Option<Entity>,
    pub(crate) options: LightOccluderOptions2d,
    pub(crate) transmittance: LightTransmittance2d,
}

impl CasterMetadata2d {
    pub(super) fn capture(world: &World, entity: Entity) -> Self {
        let mut options = world
            .get::<LightOccluderOptions2d>(entity)
            .copied()
            .unwrap_or_default();
        if !(0.0 < options.trim_scale && options.trim_scale <= 1.0) {
            options.trim_scale = 1.0;
        }
        options.top = nonnegative_height(options.top);
        let mut transmittance = world
            .get::<LightTransmittance2d>(entity)
            .copied()
            .unwrap_or_default();
        transmittance.opacity = bounded(transmittance.opacity, 0.0, 1.0, 1.0);
        let tint = nonnegative_rgb(transmittance.tint)
            .unwrap_or(Vec3::ZERO)
            .min(Vec3::ONE);
        transmittance.tint = Color::rgb(tint.x, tint.y, tint.z);
        if !transmittance.reference_thickness.is_finite()
            || transmittance.reference_thickness <= 0.0
        {
            transmittance.reference_thickness = 1.0;
        }
        Self {
            owner: Some(entity),
            options,
            transmittance,
        }
    }

    pub(crate) fn transmission(self) -> Vec3 {
        let tint = self.transmittance.tint;
        let tint = Vec3::new(tint.r, tint.g, tint.b);
        Vec3::ONE.lerp(tint, self.transmittance.opacity)
    }

    pub(crate) fn requires_owner(self) -> bool {
        self.options.self_shadow == SelfShadow2d::ExcludeOwner && self.owner.is_some()
    }

    pub(crate) fn requires_geometry(self) -> bool {
        self.requires_owner() || self.options.top.is_some() || self.transmission() != Vec3::ZERO
    }
}

/// Bevy's packed index cannot be zero. Keep every bit of the index and generation for equality.
#[cfg(feature = "wgpu")]
pub(crate) fn owner_words(owner: Option<Entity>) -> [u32; 2] {
    let bits = owner.map_or(0, Entity::to_bits);
    [bits as u32, (bits >> 32) as u32]
}

pub(super) fn camera_raster(world: &World, camera: Entity) -> LightingRaster2d {
    let mut raster = world
        .get::<LightingRaster2d>(camera)
        .copied()
        .unwrap_or_default();
    if let LightingSnap2d::WorldTexel { size, origin } = raster.snap
        && (!size.is_finite() || size <= 0.0 || !origin.is_finite())
    {
        raster.snap = LightingSnap2d::Continuous;
    }
    raster
}

fn nonnegative_height(height: Option<f32>) -> Option<f32> {
    height.filter(|height| height.is_finite() && *height >= 0.0)
}

fn bounded(value: f32, min: f32, max: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        default
    }
}
