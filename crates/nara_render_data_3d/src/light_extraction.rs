//! Layer-filtered light snapshots and clustered light bounds.
use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    sync::{Mutex, PoisonError},
};

use bytemuck::{Pod, Zeroable};

use crate::atmosphere3d::{DayNightMoonLight, DayNightSunLight};
use crate::{AreaLight3d, LightCookie3d};
use nara_asset::image::ImageAsset;
#[cfg(test)]
use nara_asset::image::ImageFormat;
use nara_core::{Color, Diagnostic, DiagnosticSeverity, Vec3, Vec4};
use nara_ecs::{Entity, EntityRef, Resource, World, bevy_ecs::entity::EntityHashSet};
use nara_render_data::{CameraPresentationPoses, RenderLayers};
use nara_scene::{
    EntityIdentity, SceneMember,
    spatial::{GlobalTransform, InheritedVisibility},
};

use crate::{ShadowBias3d, ShadowConfig3d};
use nara_scene::components::{AmbientLight, DirectionalLight, PointLight, SpotLight};

use crate::local_shadows::LocalShadowLight;
use nara_ecs::CachedQuery;

/// Ten 16-byte shader lanes. Local position and range use world units,
/// cone cutoffs are cosines, the shadow half-angle is in radians, and RGB
/// radiance is linear. Atlas indices are one-based and cookie rectangles use pixels.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct LightData {
    position_range: [f32; 4],
    pub direction_outer: [f32; 4],
    pub radiance: [f32; 3],
    kind: u32,
    inner: f32,
    // One-based atlas tile index. Point lights use six consecutive tiles.
    pub shadow_base: u32,
    shadow_outer_angle: f32,
    cookie_layer: u32,
    pub shadow_filter: [f32; 4], // XYZ shadow settings, W cookie intensity.
    projector_right: [f32; 4],
    projector_up: [f32; 4],
    cookie_rect: [u32; 4],
    cookie_uv: [f32; 4],
    shadowmask_key: [u32; 4],
}

const _: () = assert!(size_of::<LightData>() == 10 * 16);

impl LightData {
    const DIRECTIONAL: u32 = 0;
    const POINT: u32 = 1;
    const SPOT: u32 = 2;
    const AREA: u32 = 3;

    pub fn relative_to(mut self, origin: Vec3) -> Self {
        let position = Vec4::from_array(self.position_range);
        let offset = position.truncate().as_dvec3() - origin.as_dvec3();
        if self.kind != Self::DIRECTIONAL {
            self.position_range = offset.as_vec3().extend(position.w).to_array();
        } else if self.projector_right[3] > 0.0 {
            let phase = |axis| {
                let axis = Vec4::from_array(axis);
                (-offset.dot(axis.truncate().as_dvec3()) * f64::from(axis.w)).rem_euclid(1.0) as f32
            };
            self.position_range = [
                phase(self.projector_right),
                phase(self.projector_up),
                0.0,
                0.0,
            ];
        }
        self
    }

    pub fn sphere(&self) -> (Vec3, f32) {
        let sphere = Vec4::from_array(self.position_range);
        let position = sphere.truncate();
        let range = sphere.w;
        if self.kind == Self::AREA {
            return (position, self.projector_up[3]);
        }
        if self.kind != Self::SPOT {
            return (position, range);
        }

        // A spherical sector's smallest enclosing sphere either touches its tip and rim
        // or is centered on the rim plane. At a hemisphere the center is the light itself.
        let direction = Vec4::from_array(self.direction_outer);
        let cosine = direction.w.max(0.0);
        let angle = self.shadow_outer_angle;
        let (offset, radius) = if angle <= FRAC_PI_4 {
            let radius = range / (2.0 * cosine);
            (radius, radius)
        } else {
            (range * cosine, range * angle.sin())
        };
        let center = position + direction.truncate() * offset;
        if center.is_finite() {
            (center, radius)
        } else {
            (position, range)
        }
    }

    pub fn local_shadow(&self) -> LocalShadowLight {
        let [x, y, z, range] = self.position_range;
        let [dx, dy, dz, _] = self.direction_outer;
        LocalShadowLight {
            position: Vec3::new(x, y, z),
            range,
            spot: (self.kind == Self::SPOT)
                .then(|| (Vec3::new(dx, dy, dz), self.shadow_outer_angle)),
        }
    }

    pub fn shadow_importance(&self, eye: Vec3) -> f64 {
        let light = self.local_shadow();
        let distance_squared = eye.as_dvec3().distance_squared(light.position.as_dvec3());
        let range_squared = f64::from(light.range).powi(2);
        let peak_radiance = Vec3::from_array(self.radiance).max_element();
        f64::from(peak_radiance) * range_squared / (distance_squared + range_squared)
    }
}

#[derive(Default)]
pub struct SceneLights {
    ambient_query: CachedQuery<(EntityRef<'static>, &'static AmbientLight)>,
    directional_query: CachedQuery<LightQuery<DirectionalLight>>,
    point_query: CachedQuery<LightQuery<PointLight>>,
    spot_query: CachedQuery<LightQuery<SpotLight>>,
    area_query: CachedQuery<LightQuery<AreaLight3d>>,
    ambient: Vec<(Entity, RenderLayers, Vec3)>,
    directional: Vec<CapturedLight>,
    local: Vec<CapturedLight>,
}

#[derive(Default, Resource)]
pub struct CookieWarnings(Mutex<EntityHashSet>);

impl CookieWarnings {
    fn resolve<'a>(
        entity: Entity,
        cookie: &'a LightCookie3d,
        world: &'a World,
        warned: Option<&CookieWarnings>,
        report: &impl Fn(&Diagnostic),
    ) -> Option<&'a ImageAsset> {
        let image = cookie.resolve_candidate(world)?;
        if crate::lighting3d::is_cookie_image(image) {
            return Some(image);
        }
        if crate::lighting3d::is_cookie_image_format(image) {
            return None;
        }
        if warned.is_none_or(|warnings| {
            warnings
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(entity)
        }) {
            report(&Diagnostic {
                severity: DiagnosticSeverity::Warning,
                code: Some("render3d.light_cookie.image_format".into()),
                message: format!(
                    "LightCookie3d on {entity:?} requires an RGBA8 color image, received {:?} with flags {:?}",
                    image.format(),
                    image.flags(),
                ),
                location: None,
            });
        }
        None
    }
}

struct CapturedLight {
    entity: Entity,
    layers: RenderLayers,
    shadows: bool,
    data: LightData,
    cookie: Option<ImageAsset>,
}

impl CapturedLight {
    fn with_cookie(
        mut self,
        entity: &EntityRef<'_>,
        transform: &GlobalTransform,
        world: &World,
        warnings: Option<&CookieWarnings>,
        report: &impl Fn(&Diagnostic),
    ) -> Self {
        let Some(cookie) = entity.get::<LightCookie3d>() else {
            return self;
        };
        let Some(image) = CookieWarnings::resolve(entity.id(), cookie, world, warnings, report)
        else {
            return self;
        };
        let Some([right, up, forward]) = LightCookie3d::projector_axes(transform) else {
            return self;
        };
        let [scale_x, scale_y] = match self.data.kind {
            LightData::DIRECTIONAL => {
                let position = transform.translation();
                let Some(inverse) = cookie
                    .directional_tile_inverse()
                    .filter(|_| position.is_finite())
                else {
                    return self;
                };
                self.data.position_range = position.extend(0.0).to_array();
                inverse.to_array()
            }
            LightData::SPOT => {
                let (sine, cosine) = self.data.shadow_outer_angle.sin_cos();
                [0.5 * cosine.max(0.0) / sine.max(1.0e-6), 0.0]
            }
            _ => {
                self.data.direction_outer = forward.extend(0.0).to_array();
                [0.0; 2]
            }
        };
        self.cookie = Some(image.clone());
        self.data.projector_right = right.extend(scale_x).to_array();
        self.data.projector_up = up.extend(scale_y).to_array();
        self.data.shadow_filter[3] = cookie.intensity;
        self.data.cookie_uv = [
            cookie.uv_scale.x,
            cookie.uv_scale.y,
            cookie.uv_offset.x,
            cookie.uv_offset.y,
        ];
        self
    }
}

type LightQuery<L> = (EntityRef<'static>, &'static L, &'static GlobalTransform);

impl SceneLights {
    pub fn capture(
        &mut self,
        world: &World,
        config: ShadowConfig3d,
        report: impl Fn(&Diagnostic),
        shadowmask_key: impl Fn(Option<nara_scene::SceneInstanceId>, nara_core::EntityUuid) -> [u32; 4],
    ) {
        let warned = world.get_resource::<CookieWarnings>();
        let presentation = world.get_resource::<CameraPresentationPoses>();
        let resolve = |entity, global: &GlobalTransform| {
            GlobalTransform::from_affine(
                presentation.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
            )
        };
        if let Some(warnings) = warned {
            let mut entities = warnings.0.lock().unwrap_or_else(PoisonError::into_inner);
            entities.retain(|&entity| world.get::<LightCookie3d>(entity).is_some());
        }
        let light_shadowmask_key = |entity: &EntityRef<'_>| {
            entity.get::<EntityIdentity>().map_or([0; 4], |identity| {
                let instance = entity.get::<SceneMember>().map(|member| member.0);
                shadowmask_key(instance, identity.0)
            })
        };
        self.ambient.clear();
        self.directional.clear();
        self.local.clear();
        for (entity, light) in self.ambient_query.iter(world) {
            if visible(&entity)
                && let Some(radiance) = radiance(light.color, light.intensity)
            {
                self.ambient.push((entity.id(), layers(&entity), radiance));
            }
        }
        let capture =
            |entity: &EntityRef<'_>, transform: &GlobalTransform, shadows, mut data: LightData| {
                data.shadowmask_key = light_shadowmask_key(entity);
                data.shadow_filter = shadow_filter(entity, config);
                CapturedLight {
                    entity: entity.id(),
                    layers: layers(entity),
                    shadows,
                    data,
                    cookie: None,
                }
                .with_cookie(entity, transform, world, warned, &report)
            };
        for (entity, light, transform) in self.directional_query.iter(world) {
            let transform = if entity.contains::<DayNightSunLight>()
                || entity.contains::<DayNightMoonLight>()
            {
                *transform
            } else {
                resolve(entity.id(), transform)
            };
            if visible(&entity)
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(direction) = direction(&transform)
            {
                self.directional.push(capture(
                    &entity,
                    &transform,
                    light.shadows_enabled,
                    LightData {
                        direction_outer: direction.extend(0.0).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::DIRECTIONAL,
                        ..LightData::zeroed()
                    },
                ));
            }
        }
        self.directional
            .sort_unstable_by_key(|light| light.entity.to_bits());
        for (entity, light, transform) in self.point_query.iter(world) {
            let transform = resolve(entity.id(), transform);
            let position = transform.translation();
            if visible(&entity)
                && position.is_finite()
                && valid_range(light.range)
                && let Some(radiance) = radiance(light.color, light.intensity)
            {
                self.local.push(capture(
                    &entity,
                    &transform,
                    light.shadows_enabled,
                    LightData {
                        position_range: position.extend(light.range).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::POINT,
                        ..LightData::zeroed()
                    },
                ));
            }
        }
        for (entity, light, transform) in self.spot_query.iter(world) {
            let transform = resolve(entity.id(), transform);
            let position = transform.translation();
            if visible(&entity)
                && position.is_finite()
                && valid_range(light.range)
                && (0.0..=light.outer_angle).contains(&light.inner_angle)
                && (0.0..=FRAC_PI_2).contains(&light.outer_angle)
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(direction) = direction(&transform)
            {
                self.local.push(capture(
                    &entity,
                    &transform,
                    light.shadows_enabled,
                    LightData {
                        position_range: position.extend(light.range).to_array(),
                        direction_outer: direction.extend(light.outer_angle.cos()).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::SPOT,
                        inner: light.inner_angle.cos(),
                        shadow_outer_angle: light.outer_angle,
                        ..LightData::zeroed()
                    },
                ));
            }
        }
        for (entity, light, transform) in self.area_query.iter(world) {
            let transform = resolve(entity.id(), transform);
            if light.visible
                && visible(&entity)
                && Vec3::new(light.color.r, light.color.g, light.color.b).is_finite()
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(rect) = light.world_rect(&transform)
            {
                self.local.push(CapturedLight {
                    entity: entity.id(),
                    layers: entity
                        .get::<RenderLayers>()
                        .copied()
                        .unwrap_or(light.layers),
                    shadows: false,
                    data: LightData {
                        shadowmask_key: light_shadowmask_key(&entity),
                        position_range: rect.center.extend(light.range).to_array(),
                        direction_outer: rect
                            .normal
                            .extend(if light.two_sided { 1.0 } else { 0.0 })
                            .to_array(),
                        radiance: radiance
                            .min(Vec3::splat(nara_core::MAX_HALF_FLOAT))
                            .to_array(),
                        kind: LightData::AREA,
                        projector_right: rect.right.extend(rect.quarter_area).to_array(),
                        projector_up: rect.up.extend(rect.cluster_radius).to_array(),
                        ..LightData::zeroed()
                    },
                    cookie: None,
                });
            }
        }
        self.local
            .sort_unstable_by_key(|light| (light.entity.to_bits(), light.data.kind));
        self.ambient
            .sort_unstable_by_key(|(entity, _, _)| entity.to_bits());
    }

    pub fn for_layers(&self, layers: RenderLayers) -> ViewLights {
        let mut view = ViewLights::EMPTY;
        for &(_, light_layers, radiance) in &self.ambient {
            if layers.intersects(light_layers) {
                view.ambient = (view.ambient + radiance).min(Vec3::splat(f32::MAX));
            }
        }
        for light in &self.directional {
            if layers.intersects(light.layers) {
                if light.shadows {
                    view.sun_entity.get_or_insert(light.entity);
                    view.sun_shadow.get_or_insert(view.data.len());
                }
                view.push(light);
            }
        }
        view.directional_count = view.data.len();
        for light in &self.local {
            if layers.intersects(light.layers) {
                if light.shadows {
                    view.local_shadow_candidates
                        .push((view.data.len(), light.entity));
                }
                view.push(light);
            }
        }
        view
    }
}

/// Layer-filtered lights. Directional lights precede local lights in `data()`.
pub struct ViewLights {
    ambient: Vec3,
    directional_count: usize,
    sun_entity: Option<Entity>,
    sun_shadow: Option<usize>,
    data: Vec<LightData>,
    local_shadow_candidates: Vec<(usize, Entity)>,
    cookies: Vec<(usize, Entity, ImageAsset)>,
}

impl ViewLights {
    pub const EMPTY: Self = Self {
        ambient: Vec3::ZERO,
        directional_count: 0,
        sun_shadow: None,
        sun_entity: None,
        data: Vec::new(),
        local_shadow_candidates: Vec::new(),
        cookies: Vec::new(),
    };

    pub fn ambient(&self) -> Vec3 {
        self.ambient
    }

    pub fn directional_count(&self) -> usize {
        self.directional_count
    }

    pub fn sun_entity(&self) -> Option<Entity> {
        self.sun_entity
    }

    pub fn sun_shadow(&self) -> Option<usize> {
        self.sun_shadow
    }

    pub fn data(&self) -> &[LightData] {
        &self.data
    }

    /// Pairs of indices into `data()` and their owning entities.
    pub fn local_shadow_candidates(&self) -> &[(usize, Entity)] {
        &self.local_shadow_candidates
    }

    fn push(&mut self, light: &CapturedLight) {
        if let Some(image) = &light.cookie {
            self.cookies
                .push((self.data.len(), light.entity, image.clone()));
        }
        self.data.push(light.data);
    }

    pub fn apply_cookies(
        &self,
        data: &mut [LightData],
        region: impl Fn(nara_asset::image::ImageContentHash) -> Option<crate::CookieAtlasRegion>,
    ) {
        for (index, _, image) in &self.cookies {
            let Some(light) = data.get_mut(*index) else {
                continue;
            };
            if let Some(region) = region(image.content_hash()) {
                light.cookie_rect = region.rect;
                light.cookie_layer = region.layer.saturating_add(1);
            } else {
                light.shadow_filter[3] = 0.0;
            }
        }
    }

    pub fn visible_cookies(
        &self,
        sees: impl Fn(Vec3, f32) -> bool,
    ) -> impl Iterator<Item = (Entity, &ImageAsset)> {
        self.cookies
            .iter()
            .filter_map(move |(index, entity, image)| {
                let (center, radius) = self.data.get(*index)?.sphere();
                (*index < self.directional_count || sees(center, radius))
                    .then_some((*entity, image))
            })
    }

    pub fn sun_direction(&self) -> Vec3 {
        if self.directional_count == 0 {
            Vec3::ZERO
        } else {
            -Vec4::from_array(self.data[0].direction_outer).truncate()
        }
    }
}

pub fn visible(entity: &EntityRef<'_>) -> bool {
    entity
        .get::<InheritedVisibility>()
        .is_none_or(|visibility| visibility.get())
}

pub fn layers(entity: &EntityRef<'_>) -> RenderLayers {
    entity.get::<RenderLayers>().copied().unwrap_or_default()
}

fn shadow_filter(entity: &EntityRef<'_>, config: ShadowConfig3d) -> [f32; 4] {
    entity
        .get::<ShadowBias3d>()
        .copied()
        .unwrap_or_default()
        .filter(config)
}

fn direction(transform: &GlobalTransform) -> Option<Vec3> {
    transform
        .affine()
        .transform_vector3(Vec3::NEG_Z)
        .try_normalize()
}

fn valid_range(range: f32) -> bool {
    range.is_finite() && range > 0.0
}

fn radiance(color: Color, intensity: f32) -> Option<Vec3> {
    if !intensity.is_finite() || intensity <= 0.0 {
        return None;
    }
    let radiance = crate::sanitize::finite_rgb(Vec3::new(color.r, color.g, color.b)) * intensity;
    (radiance.is_finite() && radiance.max_element() > 0.0).then_some(radiance)
}

#[cfg(test)]
#[path = "../tests/unit/light_extraction.rs"]
mod tests;

#[cfg(test)]
mod hdr_cookie_guard_tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, ImageExtent, f32_to_f16};
    use std::sync::Mutex;

    #[test]
    fn light_cookie_rejects_rgba16f_hdr_images_with_warning() {
        let mut pixels = Vec::with_capacity(8);
        for lane in [8.0_f32, 4.0, 2.0, 1.0] {
            pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
        }
        let hdr = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let mut world = World::new();
        world.spawn((
            DirectionalLight::default(),
            LightCookie3d::from_image(hdr),
            GlobalTransform::IDENTITY,
        ));
        let diagnostics = Mutex::new(Vec::new());
        let mut lights = SceneLights::default();
        lights.capture(
            &world,
            ShadowConfig3d::default(),
            |diag| diagnostics.lock().unwrap().push(diag.clone()),
            |_, _| [0; 4],
        );
        let view = lights.for_layers(RenderLayers::DEFAULT);
        assert_eq!(view.visible_cookies(|_, _| true).count(), 0);
        let warned = diagnostics.into_inner().unwrap();
        assert_eq!(warned.len(), 1);
        assert_eq!(
            warned[0].code.as_deref(),
            Some("render3d.light_cookie.image_format")
        );
        assert!(warned[0].message.contains("Rgba16Float"));
    }

    #[test]
    fn non_resident_normal_map_cookie_still_emits_format_warning() {
        use nara_asset::image::{
            ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };
        use std::sync::Arc;

        struct NoopProvider;
        impl ImageMipProvider for NoopProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        let extent = ImageExtent::new(16, 16);
        let mip_count = extent.mip_level_count();
        let tail_base_mip = 2;
        let mut tail = Vec::new();
        for level in tail_base_mip..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            tail.resize(tail.len() + ext.pixel_count() as usize * 4, 128);
        }
        let normal_map = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::NORMAL_MAP,
                mip_count,
                tail_base_mip,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    ImageFlags::NORMAL_MAP,
                    mip_count,
                    [7; 32],
                    b"normal-cookie",
                ),
                tail,
                Arc::new(NoopProvider),
            )
            .unwrap(),
        );
        let mut world = World::new();
        world.spawn((
            DirectionalLight::default(),
            LightCookie3d::from_image(normal_map),
            GlobalTransform::IDENTITY,
        ));
        let diagnostics = Mutex::new(Vec::new());
        let mut lights = SceneLights::default();
        lights.capture(
            &world,
            ShadowConfig3d::default(),
            |diag| diagnostics.lock().unwrap().push(diag.clone()),
            |_, _| [0; 4],
        );
        let warned = diagnostics.into_inner().unwrap();
        assert_eq!(warned.len(), 1);
        assert_eq!(
            warned[0].code.as_deref(),
            Some("render3d.light_cookie.image_format")
        );
    }
}
