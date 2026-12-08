use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec3, Vec4};
use nara_ecs::{Entity, EntityRef, World};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{AmbientLight, DirectionalLight, PointLight, ShadowBias3d, ShadowConfig3d, SpotLight};

use super::{CachedQuery, local_shadows::LocalShadowLight};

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
    padding: u32,
    pub(super) shadow_filter: [f32; 4],
}

impl LightData {
    const DIRECTIONAL: u32 = 0;
    const POINT: u32 = 1;
    const SPOT: u32 = 2;

    pub(super) fn relative_to(mut self, origin: Vec3) -> Self {
        if self.kind != Self::DIRECTIONAL {
            let position = Vec4::from_array(self.position_range);
            let offset = position.truncate().as_dvec3() - origin.as_dvec3();
            self.position_range = offset.as_vec3().extend(position.w).to_array();
        }
        self
    }

    pub(super) fn sphere(&self) -> (Vec3, f32) {
        let sphere = Vec4::from_array(self.position_range);
        let position = sphere.truncate();
        let range = sphere.w;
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
    ambient_query: CachedQuery<(EntityRef<'static>, &'static AmbientLight)>,
    directional_query: CachedQuery<LightQuery<DirectionalLight>>,
    point_query: CachedQuery<LightQuery<PointLight>>,
    spot_query: CachedQuery<LightQuery<SpotLight>>,
    ambient: Vec<(RenderLayers, Vec3)>,
    directional: Vec<CapturedLight>,
    local: Vec<CapturedLight>,
}

struct CapturedLight {
    entity: Entity,
    layers: RenderLayers,
    shadows: bool,
    data: LightData,
}

type LightQuery<L> = (EntityRef<'static>, &'static L, &'static GlobalTransform3d);

impl SceneLights {
    pub(super) fn capture(&mut self, world: &World, config: ShadowConfig3d) {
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
                self.directional.push(CapturedLight {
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
                });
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
                self.local.push(CapturedLight {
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
                });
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
                self.local.push(CapturedLight {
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
                view.data.push(light.data);
            }
        }
        view.directional_count = view.data.len();
        for light in &self.local {
            if layers.intersects(light.layers) {
                if light.shadows {
                    view.local_shadow_candidates
                        .push((view.data.len(), light.entity));
                }
                view.data.push(light.data);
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
}

impl ViewLights {
    pub(super) const EMPTY: Self = Self {
        ambient: Vec3::ZERO,
        directional_count: 0,
        sun_shadow: None,
        data: Vec::new(),
        local_shadow_candidates: Vec::new(),
    };

    pub(super) fn sun_direction(&self) -> Vec3 {
        if self.directional_count == 0 {
            Vec3::ZERO
        } else {
            -Vec4::from_array(self.data[0].direction_outer).truncate()
        }
    }
}

fn visible(entity: &EntityRef<'_>) -> bool {
    entity
        .get::<InheritedVisibility>()
        .is_none_or(|visibility| visibility.get())
}

fn layers(entity: &EntityRef<'_>) -> RenderLayers {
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
