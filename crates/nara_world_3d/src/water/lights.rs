use std::f32::consts::FRAC_PI_2;

use bytemuck::{Pod, Zeroable};
use nara_core::{BoundingSphere, Color, Vec3};
use nara_ecs::{Component, Entity, EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::{PointLight, RenderFeature3dView, SpotLight};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Frustum, GlobalTransform3d, InheritedVisibility};

const MAX_LOCAL_LIGHTS: usize = 64;

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct GpuLocalLight {
    position_range: [f32; 4],
    direction_outer: [f32; 4],
    radiance_inner: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct LocalLightsUniform {
    count: [u32; 4],
    lights: [GpuLocalLight; MAX_LOCAL_LIGHTS],
}

struct LocalLight {
    entity: Entity,
    layers: RenderLayers,
    bounds: BoundingSphere,
    gpu: GpuLocalLight,
}

type LightQuery<L> = (EntityRef<'static>, &'static GlobalTransform3d, &'static L);

struct LightQueries<L: Component>(Option<(WorldId, QueryState<LightQuery<L>>)>);

impl<L: Component> Default for LightQueries<L> {
    fn default() -> Self {
        Self(None)
    }
}

impl<L: Component> LightQueries<L> {
    fn iter<'w>(
        &mut self,
        world: &'w World,
    ) -> impl Iterator<Item = (EntityRef<'w>, &'w GlobalTransform3d, &'w L)> {
        match &mut self.0 {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        self.0
            .iter()
            .flat_map(move |(_, query)| query.iter_manual(world))
    }
}

#[derive(Default)]
pub(super) struct LocalLights {
    points: LightQueries<PointLight>,
    spots: LightQueries<SpotLight>,
    lights: Vec<LocalLight>,
}

impl LocalLights {
    pub(super) fn extract(&mut self, world: &World) {
        self.lights.clear();
        for (entity, transform, light) in self.points.iter(world) {
            if let Some(row) = LocalLight::new(
                entity,
                transform.translation(),
                light.range,
                light_radiance(light.color, light.intensity),
                Vec3::ZERO.extend(-1.0).to_array(),
                -1.0,
            ) {
                self.lights.push(row);
            }
        }
        for (entity, transform, light) in self.spots.iter(world) {
            if (0.0..=light.outer_angle).contains(&light.inner_angle)
                && (0.0..=FRAC_PI_2).contains(&light.outer_angle)
                && light.outer_angle > 0.0
                && let Some(direction) = transform
                    .affine()
                    .transform_vector3(Vec3::NEG_Z)
                    .try_normalize()
                && let Some(row) = LocalLight::new(
                    entity,
                    transform.translation(),
                    light.range,
                    light_radiance(light.color, light.intensity),
                    direction
                        .extend(light.outer_angle.cos().max(0.0))
                        .to_array(),
                    light.inner_angle.cos(),
                )
            {
                self.lights.push(row);
            }
        }
    }

    pub(super) fn for_view(
        &self,
        view: &RenderFeature3dView<'_>,
        layers: RenderLayers,
    ) -> LocalLightsUniform {
        let frustum = Frustum::from_clip_matrix(view.view_proj);
        let eye = view.camera_position.as_dvec3();
        let mut result = LocalLightsUniform::zeroed();
        let mut ranked = [(0.0, Entity::PLACEHOLDER); MAX_LOCAL_LIGHTS];
        let mut len = 0;
        for light in &self.lights {
            if !layers.intersects(light.layers)
                || frustum.is_some_and(|frustum| !frustum.intersects_sphere(light.bounds))
            {
                continue;
            }
            let distance_sq = eye.distance_squared(light.bounds.center().as_dvec3());
            let range_sq = f64::from(light.bounds.radius()).powi(2);
            let peak = Vec3::from_slice(&light.gpu.radiance_inner).max_element();
            let score = f64::from(peak) * (range_sq / (distance_sq + range_sq));
            let index = ranked[..len].partition_point(|&(prior, entity)| {
                prior > score || (prior == score && entity <= light.entity)
            });
            if index == MAX_LOCAL_LIGHTS {
                continue;
            }
            let last = len.min(MAX_LOCAL_LIGHTS - 1);
            if index < last {
                ranked.copy_within(index..last, index + 1);
                result.lights.copy_within(index..last, index + 1);
            }
            ranked[index] = (score, light.entity);
            result.lights[index] = light.gpu;
            len = (len + 1).min(MAX_LOCAL_LIGHTS);
        }
        result.count[0] = len as u32;
        result
    }
}

impl LocalLight {
    fn new(
        entity: EntityRef<'_>,
        position: Vec3,
        range: f32,
        radiance: Option<Vec3>,
        direction_outer: [f32; 4],
        inner: f32,
    ) -> Option<Self> {
        if range <= 0.0
            || entity
                .get::<InheritedVisibility>()
                .is_some_and(|v| !v.get())
        {
            return None;
        }
        Some(Self {
            entity: entity.id(),
            layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
            bounds: BoundingSphere::new(position, range)?,
            gpu: GpuLocalLight {
                position_range: position.extend(range).to_array(),
                direction_outer,
                radiance_inner: radiance?.extend(inner).to_array(),
            },
        })
    }
}

fn light_radiance(color: Color, intensity: f32) -> Option<Vec3> {
    let color = Vec3::new(color.r, color.g, color.b);
    if !color.is_finite() || !intensity.is_finite() || intensity <= 0.0 {
        return None;
    }
    let radiance = (color.max(Vec3::ZERO) * intensity).min(Vec3::splat(65_504.0));
    (radiance.max_element() > 0.0).then_some(radiance)
}
