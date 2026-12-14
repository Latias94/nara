use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetResolver,
    image::{ImageAsset, ImageColorSpace, ImageFormat},
};
use nara_core::{Vec2, Vec3};
use nara_ecs::{EntityRef, QueryState, World, bevy_ecs::world::WorldId};
use nara_render_3d::RenderFeature3dView;
use nara_render_core::{RenderFramePacket, RenderViewId};
use nara_render_data::{CloudWeatherMap3d, HeroCloudVolume3d, RenderLayers};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::gpu::VolumeView;

const MAX_HEROES: usize = 8;

type WeatherQuery = (EntityRef<'static>, &'static CloudWeatherMap3d);
type HeroQuery = (
    EntityRef<'static>,
    &'static HeroCloudVolume3d,
    &'static GlobalTransform3d,
);

#[derive(PartialEq)]
pub(super) struct Weather {
    pub(super) image: ImageAsset,
    origin: Vec2,
    extent: Vec2,
    pub(super) blend: f32,
}

impl Weather {
    pub(super) fn uniform(&self, view: &RenderFeature3dView<'_>) -> [f32; 4] {
        let world = view.temporal.world_xz_f64(VolumeView::origin(view));
        let extent = self.extent.as_dvec2();
        let tile = (world - self.origin.as_dvec2()) / extent;
        [
            tile.x.rem_euclid(1.0) as f32,
            tile.y.rem_euclid(1.0) as f32,
            self.extent.x.recip(),
            self.extent.y.recip(),
        ]
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct HeroUniform {
    center_density: [f32; 4],
    radii_billow: [f32; 4],
    anvil_rim: [f32; 4],
}

#[derive(Clone, Copy)]
struct Hero {
    center: Vec3,
    volume: HeroCloudVolume3d,
}

impl Hero {
    fn uniform(self, origin: Vec3, altitude: f32) -> HeroUniform {
        let center = self.center - origin + Vec3::Y * altitude;
        let volume = self.volume;
        let knob = |value: f32, max| {
            if value.is_finite() {
                value.clamp(0.0, max)
            } else {
                0.0
            }
        };
        HeroUniform {
            center_density: center.extend(volume.density.min(4.0)).to_array(),
            radii_billow: volume
                .radii
                .clamp(Vec3::splat(0.1), Vec3::splat(100_000.0))
                .extend(knob(volume.billow_strength, 1.0))
                .to_array(),
            anvil_rim: [
                knob(volume.anvil_flatten, 1.0),
                knob(volume.silver_lining_boost, 2.0),
                0.0,
                0.0,
            ],
        }
    }
}

#[derive(Default)]
struct ViewHeroes {
    heroes: [Option<Hero>; MAX_HEROES],
    count: usize,
}

#[derive(Default)]
pub(super) struct AuthoredClouds {
    weather_query: Option<(WorldId, QueryState<WeatherQuery>)>,
    hero_query: Option<(WorldId, QueryState<HeroQuery>)>,
    pub(super) weather: Option<Weather>,
    pub(super) weather_changed: bool,
    candidates: Vec<(u32, Hero)>,
    views: HashMap<RenderViewId, ViewHeroes>,
}

impl AuthoredClouds {
    pub(super) fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.views.clear();
        self.candidates.clear();
        let weather = query(&mut self.weather_query, world)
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
                Some((entity.id().index(), map, image))
            })
            .min_by_key(|(index, _, _)| *index)
            .map(|(_, map, image)| Weather {
                image: image.clone(),
                origin: map.world_origin,
                extent: map.world_extent,
                blend: map.blend.min(1.0),
            });
        self.weather_changed = self.weather != weather;
        self.weather = weather;
        self.candidates.extend(
            query(&mut self.hero_query, world)
                .into_iter()
                .flat_map(|query| query.iter_manual(world))
                .filter_map(|(entity, volume, transform)| {
                    let center = transform.translation();
                    (visible(entity)
                        && volume.enabled
                        && volume.density.is_finite()
                        && volume.density > 0.0
                        && center.is_finite()
                        && volume.radii.is_finite()
                        && volume.radii.min_element() > 0.0)
                        .then_some((
                            entity.id().index_u32(),
                            Hero {
                                center,
                                volume: *volume,
                            },
                        ))
                }),
        );
        self.candidates.sort_unstable_by_key(|(index, _)| *index);
        for view in frames
            .iter()
            .flat_map(|frame| frame.views())
            .filter(|view| view.mapping_3d().is_some())
        {
            let layers = world
                .get::<RenderLayers>(view.camera_entity)
                .copied()
                .unwrap_or_default();
            let mut selected = ViewHeroes::default();
            for (_, hero) in self
                .candidates
                .iter()
                .filter(|(_, hero)| layers.intersects(hero.volume.render_layers))
                .take(MAX_HEROES)
            {
                selected.heroes[selected.count] = Some(*hero);
                selected.count += 1;
            }
            if selected.count != 0 {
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

    pub(super) fn uniforms(
        &self,
        view: RenderViewId,
        origin: Vec3,
        altitude: f32,
    ) -> ([HeroUniform; MAX_HEROES], u32) {
        self.views
            .get(&view)
            .map_or(([HeroUniform::zeroed(); MAX_HEROES], 0), |selected| {
                (
                    selected.heroes.map(|hero| {
                        hero.map_or(HeroUniform::zeroed(), |hero| hero.uniform(origin, altitude))
                    }),
                    selected.count as u32,
                )
            })
    }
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
