use std::{
    collections::{HashMap, hash_map::Entry},
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
};

use bytemuck::{Pod, Zeroable};
use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_asset::{
    Assets,
    image::{ImageAsset, ImageFlags, ImageFormat},
};
use nara_core::{Color, Diagnostic, DiagnosticSeverity, Vec3, Vec4};
use nara_ecs::{
    Entity, EntityRef, World,
    bevy_ecs::{entity::EntityHashSet, world::WorldId},
};
use nara_render_data::{AreaLight3d, LightCookie3d, RenderLayers, resolve_image_product};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{AmbientLight, DirectionalLight, PointLight, ShadowBias3d, ShadowConfig3d, SpotLight};

use super::{CachedQuery, lightmap::LightmapCache, local_shadows::LocalShadowLight};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct LightData {
    position_range: [f32; 4],
    pub(super) direction_outer: [f32; 4],
    pub(super) radiance: [f32; 3],
    kind: u32,
    inner: f32,
    // One-based atlas tile index. Point lights use six consecutive tiles.
    pub(super) shadow_base: u32,
    shadow_outer_angle: f32,
    cookie_layer: u32,
    pub(super) shadow_filter: [f32; 4], // XYZ shadow settings, W cookie intensity.
    projector_right: [f32; 4],
    projector_up: [f32; 4],
    cookie_rect: [u32; 4],
    cookie_uv: [f32; 4],
}

impl LightData {
    const DIRECTIONAL: u32 = 0;
    const POINT: u32 = 1;
    const SPOT: u32 = 2;
    const AREA: u32 = 3;

    pub(super) fn relative_to(mut self, origin: Vec3) -> Self {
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

    pub(super) fn sphere(&self) -> (Vec3, f32) {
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

    pub(super) fn local_shadow(&self) -> LocalShadowLight {
        let [x, y, z, range] = self.position_range;
        let [dx, dy, dz, _] = self.direction_outer;
        LocalShadowLight {
            position: Vec3::new(x, y, z),
            range,
            spot: (self.kind == Self::SPOT)
                .then(|| (Vec3::new(dx, dy, dz), self.shadow_outer_angle)),
        }
    }

    pub(super) fn shadow_importance(&self, eye: Vec3) -> f64 {
        let light = self.local_shadow();
        let distance_squared = eye.as_dvec3().distance_squared(light.position.as_dvec3());
        let range_squared = f64::from(light.range).powi(2);
        let peak_radiance = Vec3::from_array(self.radiance).max_element();
        f64::from(peak_radiance) * range_squared / (distance_squared + range_squared)
    }
}

#[derive(Default)]
pub(super) struct SceneLights {
    pub(super) cookie_warnings: CookieWarnings,
    ambient_query: CachedQuery<(EntityRef<'static>, &'static AmbientLight)>,
    directional_query: CachedQuery<LightQuery<DirectionalLight>>,
    point_query: CachedQuery<LightQuery<PointLight>>,
    spot_query: CachedQuery<LightQuery<SpotLight>>,
    area_query: CachedQuery<LightQuery<AreaLight3d>>,
    ambient: Vec<(RenderLayers, Vec3)>,
    directional: Vec<CapturedLight>,
    local: Vec<CapturedLight>,
}

#[derive(Default)]
pub(super) struct CookieWarnings {
    entities: HashMap<WorldId, EntityHashSet>,
}

impl CookieWarnings {
    fn capture(&mut self, world: &World) {
        if let Entry::Occupied(mut entries) = self.entities.entry(world.id()) {
            entries
                .get_mut()
                .retain(|&entity| world.get_entity(entity).is_ok());
            if entries.get().is_empty() {
                entries.remove();
            }
        }
    }

    fn resolve<'a>(
        &mut self,
        entity: Entity,
        cookie: &'a LightCookie3d,
        world: &'a World,
    ) -> Option<&'a ImageAsset> {
        if !(cookie.intensity > 0.0 && cookie.intensity <= 1.0)
            || !cookie.uv_scale.is_finite()
            || !cookie.uv_offset.is_finite()
        {
            return None;
        }
        // Report incompatible inputs at each step of the image fallback chain.
        let mut supported = |image: &&ImageAsset| self.accepts(world.id(), entity, image);
        cookie
            .texture
            .as_ref()
            .filter(&mut supported)
            .or_else(|| {
                world
                    .get_resource::<Assets<ImageAsset>>()?
                    .get(cookie.image_handle?)
                    .filter(&mut supported)
            })
            .or_else(|| resolve_image_product(world, cookie.image?).filter(supported))
    }

    fn accepts(&mut self, world: WorldId, entity: Entity, image: &ImageAsset) -> bool {
        if image.format() == ImageFormat::Rgba8 && !image.flags().contains(ImageFlags::NORMAL_MAP) {
            return true;
        }
        if self.entities.entry(world).or_default().insert(entity) {
            emit_diagnostic_to_tracing(&Diagnostic {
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
        false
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
        transform: &GlobalTransform3d,
        world: &World,
        warnings: &mut CookieWarnings,
    ) -> Self {
        let Some(cookie) = entity.get::<LightCookie3d>() else {
            return self;
        };
        let Some(image) = warnings.resolve(entity.id(), cookie, world) else {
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

type LightQuery<L> = (EntityRef<'static>, &'static L, &'static GlobalTransform3d);

impl SceneLights {
    pub(super) fn capture(&mut self, world: &World, config: ShadowConfig3d) {
        self.cookie_warnings.capture(world);
        self.ambient.clear();
        self.directional.clear();
        self.local.clear();
        for (entity, light) in self.ambient_query.iter(world) {
            if visible(&entity)
                && let Some(radiance) = radiance(light.color, light.intensity)
            {
                self.ambient.push((layers(&entity), radiance));
            }
        }
        for (entity, light, transform) in self.directional_query.iter(world) {
            if visible(&entity)
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(direction) = direction(transform)
            {
                let captured = CapturedLight {
                    entity: entity.id(),
                    layers: layers(&entity),
                    shadows: light.shadows_enabled,
                    data: LightData {
                        direction_outer: direction.extend(0.0).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::DIRECTIONAL,
                        shadow_filter: shadow_filter(&entity, config),
                        ..LightData::zeroed()
                    },
                    cookie: None,
                };
                self.directional.push(captured.with_cookie(
                    &entity,
                    transform,
                    world,
                    &mut self.cookie_warnings,
                ));
            }
        }
        self.directional
            .sort_unstable_by_key(|light| light.entity.to_bits());
        for (entity, light, transform) in self.point_query.iter(world) {
            let position = transform.translation();
            if visible(&entity)
                && position.is_finite()
                && valid_range(light.range)
                && let Some(radiance) = radiance(light.color, light.intensity)
            {
                let captured = CapturedLight {
                    entity: entity.id(),
                    layers: layers(&entity),
                    shadows: light.shadows_enabled,
                    data: LightData {
                        position_range: position.extend(light.range).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::POINT,
                        shadow_filter: shadow_filter(&entity, config),
                        ..LightData::zeroed()
                    },
                    cookie: None,
                };
                self.local.push(captured.with_cookie(
                    &entity,
                    transform,
                    world,
                    &mut self.cookie_warnings,
                ));
            }
        }
        for (entity, light, transform) in self.spot_query.iter(world) {
            let position = transform.translation();
            if visible(&entity)
                && position.is_finite()
                && valid_range(light.range)
                && (0.0..=light.outer_angle).contains(&light.inner_angle)
                && (0.0..=FRAC_PI_2).contains(&light.outer_angle)
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(direction) = direction(transform)
            {
                let captured = CapturedLight {
                    entity: entity.id(),
                    layers: layers(&entity),
                    shadows: light.shadows_enabled,
                    data: LightData {
                        position_range: position.extend(light.range).to_array(),
                        direction_outer: direction.extend(light.outer_angle.cos()).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::SPOT,
                        inner: light.inner_angle.cos(),
                        shadow_outer_angle: light.outer_angle,
                        shadow_filter: shadow_filter(&entity, config),
                        ..LightData::zeroed()
                    },
                    cookie: None,
                };
                self.local.push(captured.with_cookie(
                    &entity,
                    transform,
                    world,
                    &mut self.cookie_warnings,
                ));
            }
        }
        for (entity, light, transform) in self.area_query.iter(world) {
            if light.visible
                && visible(&entity)
                && Vec3::new(light.color.r, light.color.g, light.color.b).is_finite()
                && let Some(radiance) = radiance(light.color, light.intensity)
                && let Some(rect) = light.world_rect(transform)
            {
                self.local.push(CapturedLight {
                    entity: entity.id(),
                    layers: entity
                        .get::<RenderLayers>()
                        .copied()
                        .unwrap_or(light.layers),
                    shadows: false,
                    data: LightData {
                        position_range: rect.center.extend(light.range).to_array(),
                        direction_outer: rect
                            .normal
                            .extend(if light.two_sided { 1.0 } else { 0.0 })
                            .to_array(),
                        radiance: radiance.min(Vec3::splat(65_504.0)).to_array(),
                        kind: LightData::AREA,
                        projector_right: rect.right.extend(rect.quarter_area).to_array(),
                        projector_up: rect.up.extend(rect.cluster_radius).to_array(),
                        ..LightData::zeroed()
                    },
                    cookie: None,
                });
            }
        }
    }

    pub(super) fn for_layers(&self, layers: RenderLayers) -> ViewLights {
        let mut view = ViewLights::EMPTY;
        for &(light_layers, radiance) in &self.ambient {
            if layers.intersects(light_layers) {
                view.ambient = (view.ambient + radiance).min(Vec3::splat(f32::MAX));
            }
        }
        for light in &self.directional {
            if layers.intersects(light.layers) {
                if light.shadows {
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

pub(super) struct ViewLights {
    pub(super) ambient: Vec3,
    pub(super) directional_count: usize,
    pub(super) sun_shadow: Option<usize>,
    pub(super) data: Vec<LightData>,
    pub(super) local_shadow_candidates: Vec<(usize, Entity)>,
    cookies: Vec<(usize, Entity, ImageAsset)>,
}

impl ViewLights {
    pub(super) const EMPTY: Self = Self {
        ambient: Vec3::ZERO,
        directional_count: 0,
        sun_shadow: None,
        data: Vec::new(),
        local_shadow_candidates: Vec::new(),
        cookies: Vec::new(),
    };

    fn push(&mut self, light: &CapturedLight) {
        if let Some(image) = &light.cookie {
            self.cookies
                .push((self.data.len(), light.entity, image.clone()));
        }
        self.data.push(light.data);
    }

    pub(super) fn apply_cookies(&self, data: &mut [LightData], atlas: &LightmapCache) {
        for (index, _, image) in &self.cookies {
            if let Some(region) = atlas.cookie_region(image.content_hash()) {
                data[*index].cookie_rect = region.rect;
                data[*index].cookie_layer = region.layer + 1;
            }
        }
    }

    pub(super) fn visible_cookies(
        &self,
        sees: impl Fn(Vec3, f32) -> bool,
    ) -> impl Iterator<Item = (u64, &ImageAsset)> {
        self.cookies
            .iter()
            .filter_map(move |(index, entity, image)| {
                let (center, radius) = self.data[*index].sphere();
                (*index < self.directional_count || sees(center, radius))
                    .then_some((entity.to_bits(), image))
            })
    }

    pub(super) fn sun_direction(&self) -> Vec3 {
        if self.directional_count == 0 {
            Vec3::ZERO
        } else {
            -Vec4::from_array(self.data[0].direction_outer).truncate()
        }
    }
}

pub(super) fn visible(entity: &EntityRef<'_>) -> bool {
    entity
        .get::<InheritedVisibility>()
        .is_none_or(|visibility| visibility.get())
}

pub(super) fn layers(entity: &EntityRef<'_>) -> RenderLayers {
    entity.get::<RenderLayers>().copied().unwrap_or_default()
}

fn shadow_filter(entity: &EntityRef<'_>, config: ShadowConfig3d) -> [f32; 4] {
    entity
        .get::<ShadowBias3d>()
        .copied()
        .unwrap_or_default()
        .filter(config)
}

fn direction(transform: &GlobalTransform3d) -> Option<Vec3> {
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
    let radiance = Vec3::new(color.r, color.g, color.b).max(Vec3::ZERO) * intensity;
    (radiance.is_finite() && radiance.max_element() > 0.0).then_some(radiance)
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/lighting/inline_tests.rs"]
mod tests;
