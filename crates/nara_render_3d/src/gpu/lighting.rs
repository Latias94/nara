use std::f32::consts::{FRAC_PI_2, FRAC_PI_4};

use bytemuck::{Pod, Zeroable};
use nara_core::{Color, Vec3, Vec4};
use nara_ecs::{Entity, EntityRef, World};
use nara_render_core::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{AmbientLight, DirectionalLight, PointLight, ShadowBias3d, ShadowConfig3d, SpotLight};

use super::local_shadows::LocalShadowLight;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct LightData {
    position_range: [f32; 4],
    pub(super) direction_outer: [f32; 4],
    radiance: [f32; 3],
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
    pub(super) fn capture(world: &World, config: ShadowConfig3d) -> Self {
        let mut scene = Self::default();
        if let Some(mut query) = world.try_query::<(EntityRef, &AmbientLight)>() {
            for (entity, light) in query.iter(world) {
                if visible(&entity)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                {
                    scene.ambient.push((layers(&entity), radiance));
                }
            }
        }
        if let Some(mut query) = world.try_query::<LightQuery<DirectionalLight>>() {
            for (entity, light, transform) in query.iter(world) {
                if visible(&entity)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                    && let Some(direction) = direction(transform)
                {
                    scene.directional.push(CapturedLight {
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
            scene
                .directional
                .sort_unstable_by_key(|light| light.entity.to_bits());
        }
        if let Some(mut query) = world.try_query::<LightQuery<PointLight>>() {
            for (entity, light, transform) in query.iter(world) {
                let position = transform.translation();
                if visible(&entity)
                    && position.is_finite()
                    && valid_range(light.range)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                {
                    scene.local.push(CapturedLight {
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
        }
        if let Some(mut query) = world.try_query::<LightQuery<SpotLight>>() {
            for (entity, light, transform) in query.iter(world) {
                let position = transform.translation();
                if visible(&entity)
                    && position.is_finite()
                    && valid_range(light.range)
                    && (0.0..=light.outer_angle).contains(&light.inner_angle)
                    && (0.0..=FRAC_PI_2).contains(&light.outer_angle)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                    && let Some(direction) = direction(transform)
                {
                    scene.local.push(CapturedLight {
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
        scene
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
mod tests {
    use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_3, FRAC_PI_6};

    use nara_scene::spatial::Transform3d;

    use super::*;
    use crate::gpu::local_shadows::{LocalShadows, MAX_TILES, POINT_FACE_COUNT};

    #[test]
    fn layer_masks_select_ambient_directional_and_local_lights_with_per_light_bias() {
        let mut world = World::new();
        let other = RenderLayers::layer(4);
        world.spawn((
            AmbientLight {
                intensity: 2.0,
                ..Default::default()
            },
            other,
        ));
        world.spawn((
            DirectionalLight {
                shadows_enabled: true,
                ..Default::default()
            },
            other,
        ));
        world.spawn(PointLight::default());
        world.spawn((
            SpotLight::default(),
            other,
            ShadowBias3d {
                depth_bias: Some(2.0),
                softness: Some(0.0),
                ..Default::default()
            },
        ));
        let config = ShadowConfig3d {
            normal_bias: 1.5,
            ..Default::default()
        };
        let lights = SceneLights::capture(&world, config);
        let default = lights.for_layers(RenderLayers::DEFAULT);
        assert_eq!((default.directional_count, default.sun_shadow), (0, None));
        assert_eq!(
            default
                .data
                .iter()
                .map(|light| light.kind)
                .collect::<Vec<_>>(),
            [LightData::POINT]
        );
        assert_eq!(default.ambient, Vec3::ZERO);

        let other = lights.for_layers(other);
        assert_eq!((other.directional_count, other.sun_shadow), (1, Some(0)));
        assert_eq!(other.data[0].kind, LightData::DIRECTIONAL);
        assert_eq!(other.data[1].kind, LightData::SPOT);
        assert_eq!(other.data[1].shadow_filter, [2.0, 1.5, 0.0, 0.0]);
        assert_eq!(other.ambient, Vec3::splat(2.0));
        assert!(lights.for_layers(RenderLayers::NONE).data.is_empty());
    }

    #[test]
    fn local_lights_with_unrepresentable_shadows_keep_their_radiance() {
        let mut world = World::new();
        for outer_angle in [0.0, FRAC_PI_2] {
            world.spawn(SpotLight {
                inner_angle: 0.0,
                outer_angle,
                shadows_enabled: true,
                ..Default::default()
            });
        }
        for range in [f32::MIN_POSITIVE, 10.0] {
            world.spawn(PointLight {
                range,
                shadows_enabled: true,
                ..Default::default()
            });
        }
        let config = ShadowConfig3d::default();
        let lights = SceneLights::capture(&world, config).for_layers(RenderLayers::DEFAULT);
        assert_eq!(lights.data.len(), 4);
        assert!(lights.data.iter().all(|light| light.radiance == [1.0; 3]));
        let shadows = LocalShadows::new(&lights, Vec3::ZERO, config, 4096).unwrap();
        assert_eq!(shadows.matrices.len(), POINT_FACE_COUNT as usize);
        assert_eq!(shadows.light_tiles, [(1, 1)]);
    }

    #[test]
    fn shadow_atlas_admits_the_most_important_lights_within_the_tile_budget() {
        let mut world = World::new();
        for x in 0..70 {
            let transform = GlobalTransform3d::from_transform(Transform3d::from_translation(
                Vec3::X * x as f32,
            ));
            world.spawn((
                SpotLight {
                    shadows_enabled: true,
                    ..Default::default()
                },
                transform,
            ));
        }
        let default = ShadowConfig3d::default();
        let lights = SceneLights::capture(&world, default).for_layers(RenderLayers::DEFAULT);
        let plan = LocalShadows::new(&lights, Vec3::ZERO, default, 4096).unwrap();
        assert_eq!(plan.matrices.len(), MAX_TILES as usize);
        assert!(
            plan.light_tiles
                .iter()
                .all(|&(index, _)| lights.data[index].position_range[0] < 64.0)
        );
        assert_eq!(lights.data.len(), 70);

        let small = ShadowConfig3d {
            local_shadow_budget: 3,
            local_shadow_resolution: 256,
            ..default
        };
        let plan = LocalShadows::new(&lights, Vec3::X * 69.0, small, 512).unwrap();
        let mut selected: Vec<_> = plan
            .light_tiles
            .iter()
            .map(|&(index, _)| lights.data[index].position_range[0] as u32)
            .collect();
        selected.sort_unstable();
        assert_eq!(selected, [67, 68, 69]);
        assert_eq!(plan.layout.tile(0).physical_width, 256);
    }

    #[test]
    fn spot_cluster_bounds_enclose_the_spherical_sector_tightly() {
        let position = Vec3::new(3.0, -4.0, 2.0);
        let direction = Vec3::new(0.6, 0.8, 0.0);
        let range = 10.0;
        let sqrt_3 = 3.0_f32.sqrt();
        for (angle, offset, radius) in [
            (0.0, 0.5, 0.5),
            (FRAC_PI_6, 1.0 / sqrt_3, 1.0 / sqrt_3),
            (FRAC_PI_4, FRAC_1_SQRT_2, FRAC_1_SQRT_2),
            (FRAC_PI_3, 0.5, sqrt_3 * 0.5),
            (FRAC_PI_2, 0.0, 1.0),
        ] {
            let light = LightData {
                position_range: position.extend(range).to_array(),
                direction_outer: direction.extend(angle.cos()).to_array(),
                kind: LightData::SPOT,
                shadow_outer_angle: angle,
                ..LightData::zeroed()
            };
            let (center, actual_radius) = light.sphere();
            assert!(center.abs_diff_eq(position + direction * (range * offset), 1.0e-5));
            assert!((actual_radius - range * radius).abs() < 1.0e-5);
            let rim = position + (direction * angle.cos() + Vec3::Z * angle.sin()) * range;
            for point in [position, position + direction * range, rim] {
                assert!(point.distance(center) <= actual_radius + 1.0e-5);
            }
            let point = LightData {
                kind: LightData::POINT,
                ..light
            };
            assert_eq!(point.sphere(), (position, range));
        }
    }
}
