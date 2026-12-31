#[cfg(test)]
use nara_render_data::RenderLayers;
use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetResolver,
    image::{ImageAsset, ImageColorSpace, ImageContentHash, ImageFormat},
};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec2, Vec3};
use nara_ecs::{Entity, EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::{ProjectedLightMask, RenderFeature3dView};
use nara_render_core::{RenderFramePacket, RenderViewId};

use nara_render_data_3d::{CloudWeatherMap3d, HeroCloudVolume3d};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, WorldOriginOffset3d};

use crate::gpu::{SurfaceFrustum, VolumeView, camera_position, finite};

pub(super) const MAX_HEROES: usize = 8;

type WeatherQuery = (EntityRef<'static>, &'static CloudWeatherMap3d);
type HeroQuery = (
    EntityRef<'static>,
    &'static HeroCloudVolume3d,
    &'static GlobalTransform,
);

/// Both the density and projected shadow passes use the same fallback and binding order.
pub(super) fn weather_bindings<'a>(
    authored: Option<&'a wgpu::TextureView>,
    procedural: &'a wgpu::TextureView,
) -> [wgpu::BindGroupEntry<'a>; 2] {
    [
        crate::gpu::texture_entry(11, authored.unwrap_or(procedural)),
        crate::gpu::texture_entry(14, procedural),
    ]
}

pub(super) struct Weather {
    pub(super) image: ImageAsset,
    identity: WeatherIdentity,
}

impl Weather {
    pub(super) fn blend(&self) -> f32 {
        self.identity.blend
    }

    pub(super) fn uniform(&self, view: &RenderFeature3dView<'_>) -> [f32; 4] {
        let world = crate::gpu::effective_temporal(view).world_xz_f64(VolumeView::origin(view));
        let extent = self.identity.extent;
        let tile = (world - self.identity.origin.as_dvec2()) / extent.as_dvec2();
        [
            tile.x.rem_euclid(1.0) as f32,
            tile.y.rem_euclid(1.0) as f32,
            extent.x.recip(),
            extent.y.recip(),
        ]
    }
}

#[derive(Clone, Copy, PartialEq)]
struct WeatherIdentity {
    entity: Entity,
    image: ImageContentHash,
    origin: Vec2,
    extent: Vec2,
    blend: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct HeroUniform {
    pub(super) center_density: [f32; 4],
    pub(super) radii_billow: [f32; 4],
    anvil_rim: [f32; 4],
}

#[derive(Clone, Copy)]
struct Hero {
    entity: Entity,
    exempt: bool,
    center: Vec3,
    volume: HeroCloudVolume3d,
}

impl Hero {
    fn new(entity: Entity, center: Vec3, mut volume: HeroCloudVolume3d) -> Self {
        volume.radii = volume.radii.clamp(Vec3::splat(0.1), Vec3::splat(100_000.0));
        volume.density = volume.density.min(4.0);
        volume.billow_strength = finite(volume.billow_strength, 0.0).clamp(0.0, 1.0);
        volume.anvil_flatten = finite(volume.anvil_flatten, 0.0).clamp(0.0, 1.0);
        volume.silver_lining_boost = finite(volume.silver_lining_boost, 0.0).clamp(0.0, 2.0);
        Self {
            entity,
            exempt: false,
            center,
            volume,
        }
    }

    fn uniform(self, origin: Vec3) -> HeroUniform {
        let center = self.center - origin;
        let volume = self.volume;
        HeroUniform {
            center_density: center.extend(volume.density).to_array(),
            radii_billow: volume.radii.extend(volume.billow_strength).to_array(),
            anvil_rim: [volume.anvil_flatten, volume.silver_lining_boost, 0.0, 0.0],
        }
    }

    fn identity(self, origin: WorldOriginOffset3d) -> HeroIdentity {
        HeroIdentity {
            entity: self.entity,
            center: crate::coordinates::WorldCoordResolver::new(
                origin.accumulated_offset,
                self.exempt,
            )
            .absolute(self.center),
            volume: self.volume,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct HeroIdentity {
    entity: Entity,
    center: [f64; 3],
    volume: HeroCloudVolume3d,
}

#[derive(PartialEq)]
pub(super) struct CloudIdentity {
    weather: Option<WeatherIdentity>,
    heroes: [Option<HeroIdentity>; MAX_HEROES],
}

#[derive(Default)]
struct ViewHeroes {
    heroes: [Option<Hero>; MAX_HEROES],
    count: usize,
    overflow: usize,
}

struct RankedHero {
    hero: Hero,
    contribution: f64,
    distance_squared: f64,
}

impl RankedHero {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .contribution
            .total_cmp(&self.contribution)
            .then_with(|| self.distance_squared.total_cmp(&other.distance_squared))
            .then_with(|| self.hero.entity.to_bits().cmp(&other.hero.entity.to_bits()))
    }
}

#[derive(Default)]
pub(super) struct AuthoredClouds {
    weather_query: Option<(WorldId, QueryState<WeatherQuery>)>,
    hero_query: Option<(WorldId, QueryState<HeroQuery>)>,
    pub(super) weather: Option<Weather>,
    candidates: Vec<Hero>,
    ranked: Vec<RankedHero>,
    views: HashMap<RenderViewId, ViewHeroes>,
}

impl AuthoredClouds {
    pub(super) fn extract(&mut self, world: &World) {
        self.views.clear();
        self.candidates.clear();
        self.weather = query(&mut self.weather_query, world)
            .into_iter()
            .flat_map(|query| query.iter_manual(world))
            .filter_map(|(entity, map)| {
                if !visible(entity)
                    || !map.world_extent.is_finite()
                    || map.world_extent.min_element() < 0.01
                    || !map.world_origin.is_finite()
                    || !map.blend.is_finite()
                    || map.blend <= 0.0
                {
                    return None;
                }
                let image = AssetResolver::resolve(world, map.image.as_ref()).value?;
                if image.color_space() != ImageColorSpace::Linear
                    || !matches!(image.format(), ImageFormat::Rgba8 | ImageFormat::Bc7)
                {
                    return None;
                }
                Some((entity.id(), map, image))
            })
            .min_by_key(|(entity, _, _)| entity.index())
            .map(|(entity, map, image)| Weather {
                image: image.clone(),
                identity: WeatherIdentity {
                    entity,
                    image: image.content_hash(),
                    origin: map.world_origin,
                    extent: map.world_extent,
                    blend: map.blend.min(1.0),
                },
            });
        self.candidates.extend(
            query(&mut self.hero_query, world)
                .into_iter()
                .flat_map(|query| query.iter_manual(world))
                .filter_map(|(entity, volume, transform)| {
                    let center = Vec3::from(
                        world
                            .get_resource::<nara_render_data::CameraPresentationPoses>()
                            .map_or_else(
                                || transform.affine(),
                                |poses| poses.resolve(entity.id(), transform),
                            )
                            .translation,
                    );
                    (visible(entity)
                        && volume.enabled
                        && volume.density.is_finite()
                        && volume.density > 0.0
                        && center.is_finite()
                        && volume.radii.is_finite()
                        && volume.radii.min_element() > 0.0)
                        .then(|| {
                            let mut hero = Hero::new(entity.id(), center, *volume);
                            hero.exempt = nara_scene::spatial::is_origin_exempt(world, entity.id());
                            hero
                        })
                }),
        );
    }

    pub(super) fn has_candidates(&self) -> bool {
        !self.candidates.is_empty()
    }

    pub(super) fn select_views(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        origin: WorldOriginOffset3d,
        shadows: &HashMap<RenderViewId, ProjectedLightMask>,
    ) {
        if !self.has_candidates() {
            return;
        }
        for view in frames.iter().flat_map(|frame| frame.views()) {
            if world
                .get::<crate::PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                continue;
            }
            let Some(mapping) = view.mapping_3d() else {
                continue;
            };
            let visibility = nara_render_3d::ViewVisibility::capture(world, view);
            let frustum = SurfaceFrustum::new(view);
            let eye = camera_position(world, view).unwrap_or_default().as_dvec3();
            let (clip, clip_origin) = mapping
                .relative_world_to_clip_matrix()
                .zip(mapping.camera_world_position())
                .unwrap_or_else(|| (mapping.world_to_clip_matrix(), Vec3::ZERO));
            let origin = crate::gpu::camera_origin(world, view, origin);
            let shadow = shadows.get(&view.id).copied();
            self.ranked.clear();
            self.ranked.extend(
                self.candidates
                    .iter()
                    .copied()
                    .filter(|hero| visibility.sees(hero.entity, hero.volume.render_layers))
                    .map(|hero| {
                        let radii = hero.volume.radii;
                        let bounds = Aabb3d::new(-radii, radii).expect("sanitized cloud radii");
                        let visible = frustum.as_ref().is_none_or(|frustum| {
                            frustum.intersects(bounds, Affine3A::from_translation(hero.center), 0.0)
                        });
                        let screen = if visible {
                            screen_contribution(clip, clip_origin, hero)
                        } else {
                            0.0
                        };
                        let shadow = shadow.map_or(0.0, |projection| {
                            shadow_contribution(
                                projection,
                                if hero.exempt {
                                    0.
                                } else {
                                    origin.accumulated_offset[1]
                                },
                                hero,
                            )
                        });
                        RankedHero {
                            hero,
                            contribution: screen + shadow,
                            distance_squared: eye.distance_squared(hero.center.as_dvec3()),
                        }
                    }),
            );
            let overflow = self.ranked.len().saturating_sub(MAX_HEROES);
            let count = self.ranked.len().min(MAX_HEROES);
            if overflow != 0 {
                self.ranked
                    .select_nth_unstable_by(MAX_HEROES, RankedHero::cmp);
            }
            if count != 0 {
                // A change in rank within the same selection keeps slot identity stable.
                let kept = &mut self.ranked[..count];
                kept.sort_unstable_by_key(|ranked| ranked.hero.entity.to_bits());
                let mut selected = ViewHeroes {
                    count,
                    overflow,
                    ..Default::default()
                };
                for (slot, entry) in selected.heroes.iter_mut().zip(kept) {
                    *slot = Some(entry.hero);
                }
                self.views.insert(view.id, selected);
            }
        }
    }

    pub(super) fn has_heroes(&self) -> bool {
        !self.views.is_empty()
    }

    pub(super) fn has_view_heroes(&self, view: RenderViewId) -> bool {
        self.views.contains_key(&view)
    }

    pub(super) fn overflow(&self, view: RenderViewId) -> usize {
        self.views
            .get(&view)
            .map_or(0, |selected| selected.overflow)
    }

    pub(super) fn identity(
        &self,
        view: RenderViewId,
        origin: WorldOriginOffset3d,
    ) -> CloudIdentity {
        CloudIdentity {
            weather: self.weather.as_ref().map(|weather| weather.identity),
            heroes: self
                .views
                .get(&view)
                .map_or([None; MAX_HEROES], |selected| {
                    selected
                        .heroes
                        .map(|hero| hero.map(|hero| hero.identity(origin)))
                }),
        }
    }

    pub(super) fn uniforms(
        &self,
        view: RenderViewId,
        origin: Vec3,
    ) -> ([HeroUniform; MAX_HEROES], u32) {
        self.views
            .get(&view)
            .map_or(([HeroUniform::zeroed(); MAX_HEROES], 0), |selected| {
                (
                    selected.heroes.map(|hero| {
                        hero.map_or(HeroUniform::zeroed(), |hero| hero.uniform(origin))
                    }),
                    selected.count as u32,
                )
            })
    }
}

fn screen_contribution(clip: Mat4, origin: Vec3, hero: Hero) -> f64 {
    let center = hero.center.as_dvec3() - origin.as_dvec3();
    let projected = clip.as_dmat4() * center.extend(1.0);
    let w_axis = clip.row(3).truncate().as_dvec3();
    let radii = hero.volume.radii.as_dvec3();
    let min_w = projected.w - (w_axis * radii).length();
    if min_w <= 0.0 {
        // A volume crossing the eye plane can span the viewport.
        return 1.0;
    }
    let overlap = |axis, value: f64| {
        let center = value / projected.w;
        let gradient = clip.row(axis).truncate().as_dvec3() - w_axis * center;
        let radius = (gradient * radii).length() / min_w;
        covered_fraction(center, radius, -1.0, 2.0)
    };
    overlap(0, projected.x) * overlap(1, projected.y)
}

fn shadow_contribution(projection: ProjectedLightMask, offset_y: f64, hero: Hero) -> f64 {
    let toward_sun = -projection.light_direction.as_dvec3();
    let center = hero.center.as_dvec3();
    let radii = hero.volume.radii.as_dvec3();
    let height = center.y + offset_y;
    if toward_sun.y <= 0.0 || height + radii.y <= 0.0 {
        return 0.0;
    }
    // Match the ground plane used by project_shadow. Project the ellipsoid along the light ray.
    let extent = f64::from(projection.inv_extent).recip();
    let overlap = |axis, corner: f32| {
        let slope = toward_sun[axis] / toward_sun.y;
        let projected = center[axis] - height * slope;
        let radius = radii[axis].hypot(radii.y * slope);
        covered_fraction(projected, radius, f64::from(corner), extent)
    };
    let fade = (toward_sun.y / 0.065).min(1.0);
    let strength = f64::from(projection.strength) * fade * fade * (3.0 - 2.0 * fade);
    strength * overlap(0, projection.origin_xz.x) * overlap(2, projection.origin_xz.y)
}

fn covered_fraction(center: f64, radius: f64, start: f64, extent: f64) -> f64 {
    let center = center - start;
    ((center + radius).min(extent) - (center - radius).max(0.0)).max(0.0) / extent
}

fn visible(entity: EntityRef<'_>) -> bool {
    entity
        .get::<InheritedVisibility>()
        .is_none_or(|visibility| visibility.get())
}

fn query<'a, D: nara_ecs::bevy_ecs::query::QueryData>(
    state: &'a mut Option<(WorldId, QueryState<D>)>,
    world: &World,
) -> Option<&'a QueryState<D>> {
    match &mut *state {
        Some((id, query)) if *id == world.id() => query.update_archetypes(world),
        slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
    }
    state.as_ref().map(|(_, query)| query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_3d::CameraProjection;
    use nara_render_core::ViewportRect;
    use nara_scene::spatial::Transform;

    #[test]
    fn rebase_preserves_hero_identity_and_small_relative_offsets() {
        let mut hero = Hero::new(
            Entity::PLACEHOLDER,
            Vec3::new(12., 0.25, 0.),
            HeroCloudVolume3d::default(),
        );
        let mut origin = WorldOriginOffset3d {
            accumulated_offset: [0., 67108864., 0.],
            ..Default::default()
        };
        let original = hero.identity(origin);
        assert_eq!(hero.uniform(Vec3::ZERO).center_density[1], 0.25);
        origin.accumulated_offset[0] += 8.;
        hero.center.x -= 8.;
        assert!(hero.identity(origin) == original);
        hero.exempt = true;
        assert!(hero.identity(origin) == hero.identity(WorldOriginOffset3d::default()));
    }
    #[test]
    fn view_and_shadow_contributions_choose_hero_slots_before_entity_tiebreaks() {
        let mut world = World::new();
        let front = world.spawn_empty().id();
        let back = world.spawn_empty().id();
        let mut spawn = |center, radius, render_layers| {
            world
                .spawn((
                    HeroCloudVolume3d {
                        radii: Vec3::splat(radius),
                        render_layers,
                        ..Default::default()
                    },
                    GlobalTransform::from_transform(Transform::from_translation(center)),
                ))
                .id()
        };
        let same_rank = (0..9)
            .map(|_| spawn(Vec3::new(0.0, 2.0, -20.0), 1.0, RenderLayers::DEFAULT))
            .collect::<Vec<_>>();
        let caster = spawn(Vec3::new(0.0, 20.0, 25.0), 6.0, RenderLayers::DEFAULT);
        spawn(Vec3::new(0.0, 2.0, -20.0), 10.0, RenderLayers::layer(7));
        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        let mapping = |pose| {
            CameraProjection::default()
                .view_mapping(pose, viewport)
                .unwrap()
        };
        let frame = crate::gpu::test_frame(
            &world,
            [
                (front, mapping(Mat4::IDENTITY)),
                (
                    back,
                    mapping(
                        Mat4::from_translation(Vec3::Y * 15.0)
                            * Mat4::from_rotation_y(std::f32::consts::PI),
                    ),
                ),
            ],
        );
        let front = frame.views()[0].id;
        let back = frame.views()[1].id;
        let origin = WorldOriginOffset3d::default();
        let mut authored = AuthoredClouds::default();
        let selected = |authored: &AuthoredClouds, view| -> Vec<Entity> {
            authored.views[&view]
                .heroes
                .iter()
                .flatten()
                .map(|hero| hero.entity)
                .collect()
        };
        authored.extract(&world);
        authored.select_views(&world, &[&frame], origin, &HashMap::new());
        let mut ranked_ties = same_rank;
        ranked_ties.sort_unstable_by_key(|entity| entity.to_bits());
        assert_eq!(selected(&authored, front), ranked_ties[..MAX_HEROES]);
        assert!(selected(&authored, back).contains(&caster));
        assert_eq!(authored.overflow(front), 2);
        assert_eq!(authored.overflow(back), 2);

        let projection = ProjectedLightMask {
            texture: crate::CLOUD_LIGHT_MASK,
            origin_xz: Vec2::splat(-10.0),
            inv_extent: 0.05,
            strength: 1.0,
            light_direction: -Vec3::new(0.0, 1.0, 1.0).normalize(),
        };
        authored.extract(&world);
        authored.select_views(
            &world,
            &[&frame],
            origin,
            &HashMap::from([(front, projection)]),
        );
        let ids = selected(&authored, front);
        assert!(ids.contains(&caster));
        assert!(!ids.contains(&ranked_ties[MAX_HEROES - 1]));
        assert_eq!(authored.overflow(front), 2);
        world.entity_mut(frame.views()[0].camera_entity).insert(
            nara_render_data_3d::CameraEntityExclusions3d(
                [caster, ranked_ties[0]].into_iter().collect(),
            ),
        );
        authored.extract(&world);
        authored.select_views(
            &world,
            &[&frame],
            origin,
            &HashMap::from([(front, projection)]),
        );
        assert_eq!(selected(&authored, front), ranked_ties[1..]);
        assert_eq!(authored.overflow(front), 0);
        assert!(selected(&authored, back).contains(&caster));
    }
}
