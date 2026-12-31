//! Resolves heightfield products for terrain and foliage.
use crate::{
    FoliageField3d, FoliageField3dSource, Heightfield3dAsset, Terrain3d, Terrain3dSource,
    terrain::layer_texture_refs,
};
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    Asset, AssetLoadSet, AssetProductRef, AssetResolver, AssetServer, AssetStates, AssetVersion,
    Assets, LoadState, NpakEntryKind, RuntimeAssetSource, image::ImageAsset,
};
use nara_core::EntityUuid;
use nara_ecs::{
    CachedQuery, Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, With,
    Without, World,
};
use nara_scene::{
    SceneUpdateSet, register_optional_scene_dependencies, register_scene_dependency_validator,
    spatial::SpatialFixedSet,
};
use std::{collections::HashMap, marker::PhantomData, sync::Arc};

#[derive(Component)]
struct Hydrated<S: Component, T: Component> {
    generation: u64,
    source: S,

    owns_component: bool,
    target: PhantomData<T>,
}

#[derive(Default)]
struct HeightfieldEntry {
    used_by_terrain: bool,
    used_by_foliage: bool,
    asset: Option<Arc<Heightfield3dAsset>>,
    requested: Option<ProductRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProductRequest {
    mount: u64,
    version: AssetVersion,
    resuming: bool,
}

#[derive(Default, Resource)]
struct Heightfields(
    HashMap<AssetProductRef, HeightfieldEntry>,
    HydrationQueries<Terrain3dSource, Terrain3d>,
    HydrationQueries<FoliageField3dSource, FoliageField3d>,
);
type RemovedSource<S, T> = CachedQuery<Entity, (With<Hydrated<S, T>>, Without<S>)>;
struct HydrationQueries<S: Component, T: Component> {
    removed: RemovedSource<S, T>,
    sources: CachedQuery<(Entity, &'static S)>,
}
impl<S: Component, T: Component> Default for HydrationQueries<S, T> {
    fn default() -> Self {
        Self {
            removed: Default::default(),
            sources: Default::default(),
        }
    }
}
// Replacement ends the generated component's lifetime even when removal and
// reinsertion happen in a single tick. A new hydration installs its own marker.
pub(crate) fn release_target<S: Component, T: Component>(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    ctx: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(mut marker) = world.get_mut::<Hydrated<S, T>>(ctx.entity) {
        marker.owns_component = false;
    }
}

impl Heightfields {
    fn prune_unused(&mut self) {
        self.0
            .retain(|_, entry| std::mem::take(&mut entry.used_by_terrain) || entry.used_by_foliage);
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_validator(app, |world, entity, source: &Terrain3dSource| {
        validate_link::<Heightfield3dAsset>(
            world,
            entity,
            "nara.Terrain3dSource.heightfield",
            source.heightfield,
            NpakEntryKind::Heightfield,
        )
    })?;
    register_scene_dependency_validator(app, |world, entity, source: &FoliageField3dSource| {
        validate_link::<Heightfield3dAsset>(
            world,
            entity,
            "nara.FoliageField3dSource.heightfield",
            source.heightfield,
            NpakEntryKind::Heightfield,
        )
    })?;
    register_optional_scene_dependencies::<Terrain3dSource, ImageAsset>(
        app,
        NpakEntryKind::Image,
        |source, visit| {
            source
                .settings
                .layers
                .iter()
                .flat_map(layer_texture_refs)
                .flatten()
                .for_each(visit)
        },
    )?;
    app.init_resource::<Heightfields>()?
        .add_systems(
            CoreStage::TaskUpdate,
            (request_cloud_weather_maps, hydrate)
                .chain()
                .after(AssetLoadSet::Publish)
                .after(SceneUpdateSet)
                .in_set(nara_scene::spatial::SpatialTaskSet::Terrain),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            hydrate_resident_terrains.in_set(SpatialFixedSet::HydrateResidentTerrains),
        )?;
    Ok(())
}

fn request_cloud_weather_maps(
    maps: Query<&nara_render_data_3d::CloudWeatherMap3d>,
    server: Option<ResMut<AssetServer>>,
    images: Option<Res<Assets<ImageAsset>>>,
    states: Option<Res<AssetStates>>,
) {
    let Some(mut server) = server else { return };
    for slot in maps.iter().filter_map(|map| map.image.as_ref()) {
        let _ = AssetResolver::request_from(
            slot,
            &mut server,
            states.as_deref(),
            images.as_deref(),
            false,
        );
    }
}

pub(crate) fn validate_link<T: Asset>(
    world: &World,
    entity: EntityUuid,
    field: &str,
    reference: Option<AssetProductRef>,
    kind: NpakEntryKind,
) -> Result<(), String> {
    if let Some(reference) = reference {
        world
            .resource::<AssetServer>()
            .validate_linked_product::<T>(reference, kind)
            .map_err(|error| format!("entity {entity} field {field}: {error}"))?;
    }
    Ok(())
}

pub(crate) fn hydrate(world: &mut World) {
    world.resource_scope(|world, mut heightfields: nara_ecs::Mut<Heightfields>| {
        for entry in heightfields.0.values_mut() {
            entry.used_by_foliage = false;
        }
        hydrate_terrains(world, &mut heightfields, true);
        let Heightfields(entries, _, queries) = &mut *heightfields;
        hydrate_source(
            world,
            entries,
            queries,
            true,
            |entry| entry.used_by_foliage = true,
            |source: &FoliageField3dSource| source.heightfield,
            |asset, source, previous: Option<&FoliageField3d>| {
                let mut field = FoliageField3d::from_source(asset, source);
                field.terrain = previous.and_then(|field| field.terrain);
                field
            },
        );
        heightfields.prune_unused();
    });
}

fn hydrate_resident_terrains(world: &mut World) {
    world.resource_scope(|world, mut heightfields: nara_ecs::Mut<Heightfields>| {
        hydrate_terrains(world, &mut heightfields, false);
        heightfields.prune_unused();
    });
}

fn hydrate_terrains(world: &mut World, heightfields: &mut Heightfields, request_missing: bool) {
    hydrate_source(
        world,
        &mut heightfields.0,
        &mut heightfields.1,
        request_missing,
        |entry| entry.used_by_terrain = true,
        |source: &Terrain3dSource| source.validate().ok().and(source.heightfield),
        |asset, source, _| Terrain3d::from_source(asset, source),
    );
}

fn clear_source<S: Component, T: Component>(world: &mut World, entity: Entity) {
    let mut entity = world.entity_mut(entity);
    if entity
        .take::<Hydrated<S, T>>()
        .is_some_and(|state| state.owns_component)
    {
        entity.remove::<T>();
    }
}

// The fixed schedule can be replayed with different ECS change ticks. Compare source
// values instead, treating matching NaNs as stable without rewriting authored data.
trait SourceSnapshot: Clone + PartialEq {
    fn visit_floats(&mut self, visit: &mut dyn FnMut(&mut f32));
    fn unchanged(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        let canonical = |source: &Self| {
            let mut value = source.clone();
            let mut nan = Vec::new();
            let mut index = 0;
            value.visit_floats(&mut |v| {
                if v.is_nan() {
                    nan.push((index, v.to_bits()));
                    *v = 0.;
                }
                index += 1;
            });
            (value, nan)
        };
        canonical(self) == canonical(other)
    }
}
fn visit_color(c: &mut nara_core::Color, visit: &mut dyn FnMut(&mut f32)) {
    visit(&mut c.r);
    visit(&mut c.g);
    visit(&mut c.b);
    visit(&mut c.a);
}
impl SourceSnapshot for Terrain3dSource {
    fn visit_floats(&mut self, visit: &mut dyn FnMut(&mut f32)) {
        let s = &mut self.settings;
        for v in [
            &mut s.skirt_depth,
            &mut s.slope_start,
            &mut s.slope_end,
            &mut s.height_blend_sharpness,
        ] {
            visit(v);
        }
        for l in &mut s.layers {
            visit_color(&mut l.base_color, visit);
            for v in [
                &mut l.roughness,
                &mut l.metallic,
                &mut l.uv_scale,
                &mut l.triplanar_blend_sharpness,
                &mut l.triplanar_slope_threshold,
                &mut l.triplanar_cliff_weight,
                &mut l.height_blend_bias,
                &mut l.snow_receptivity,
                &mut l.wetness_receptivity,
                &mut l.litter_receptivity,
            ] {
                visit(v);
            }
        }
    }
}
impl SourceSnapshot for FoliageField3dSource {
    fn visit_floats(&mut self, visit: &mut dyn FnMut(&mut f32)) {
        let s = &mut self.settings;
        for v in [
            &mut s.view_distance,
            &mut s.reflection_distance_scale,
            &mut s.lod_distance,
            &mut s.spacing,
            &mut s.blade_width,
            &mut s.blade_height_min,
            &mut s.blade_height_max,
            &mut s.min_elevation,
            &mut s.max_slope_cos,
            &mut s.splat_threshold,
            &mut s.wind_direction.x,
            &mut s.wind_direction.y,
            &mut s.wind_strength,
            &mut s.wind_speed,
            &mut s.wind_gust_scale,
            &mut s.sway_quantize_steps,
            &mut s.clump_scale,
            &mut s.clump_strength,
            &mut s.clump_lean_coherence,
            &mut s.terrain_root_blend,
            &mut s.terrain_normal_blend,
            &mut s.trail_extent_m,
            &mut s.trail_recovery_seconds,
        ] {
            visit(v);
        }
        if let Some(v) = &mut s.shadow_distance {
            visit(v);
        }
        for c in [
            &mut s.root_color,
            &mut s.tip_color,
            &mut s.dry_tip_color,
            &mut s.subsurface_color,
        ] {
            visit_color(c, visit);
        }
        let mix = &mut s.species_mix;
        for slot in [
            &mut mix.grass,
            &mut mix.wildflower,
            &mut mix.clover,
            &mut mix.fern,
            &mut mix.reed,
        ] {
            visit(&mut slot.weight);
            visit(&mut slot.height_scale);
            visit(&mut slot.width_scale);
            visit_color(&mut slot.accent_color, visit);
        }
    }
}
fn hydrate_source<S: Component + SourceSnapshot, T: Component>(
    world: &mut World,
    heightfields: &mut HashMap<AssetProductRef, HeightfieldEntry>,
    queries: &mut HydrationQueries<S, T>,
    request_missing: bool,
    mark_used: fn(&mut HeightfieldEntry),
    reference: impl Fn(&S) -> Option<AssetProductRef>,
    construct: impl Fn(Arc<Heightfield3dAsset>, &S, Option<&T>) -> T,
) {
    let removed: Vec<_> = queries.removed.iter(world).collect();
    for entity in removed {
        clear_source::<S, T>(world, entity);
    }
    let sources: Vec<_> = queries
        .sources
        .iter(world)
        .map(|(e, s)| (e, reference(s)))
        .collect();
    for (entity, reference) in sources {
        let asset = reference.and_then(|reference| {
            let entry = heightfields.entry(reference).or_default();
            mark_used(entry);
            let asset = entry.resident(world, reference);
            if asset.is_none() && request_missing {
                request_product::<Heightfield3dAsset>(world, reference, &mut entry.requested);
            }
            asset
        });
        let Some(asset) = asset else {
            if world.get::<Hydrated<S, T>>(entity).is_some() {
                clear_source::<S, T>(world, entity);
            }
            continue;
        };
        let generation = asset.generation();
        let Some(source) = world.get::<S>(entity) else {
            continue;
        };
        let current = world.get::<Hydrated<S, T>>(entity);
        let live = world.get::<T>(entity);
        if live.is_some()
            && current.is_some_and(|state| {
                state.generation == generation && state.source.unchanged(source)
            })
        {
            continue;
        }
        let value = construct(asset, source, live);
        let state = Hydrated::<S, T> {
            generation,
            source: source.clone(),

            owns_component: live.is_none() || current.is_some_and(|state| state.owns_component),
            target: PhantomData,
        };
        world.entity_mut(entity).insert((value, state));
    }
}

impl HeightfieldEntry {
    fn resident(
        &mut self,
        world: &mut World,
        reference: AssetProductRef,
    ) -> Option<Arc<Heightfield3dAsset>> {
        let handle = world
            .resource::<AssetServer>()
            .get_product_handle::<Heightfield3dAsset>(reference);
        let assets = world.resource::<Assets<Heightfield3dAsset>>();
        if let Some(asset) = handle.and_then(|handle| assets.get(handle)) {
            if self
                .asset
                .as_ref()
                .is_none_or(|cached| cached.generation() != asset.generation())
            {
                self.asset = Some(Arc::new(asset.clone()));
            }
            self.requested = None;
            return self.asset.clone();
        }

        self.asset = None;
        None
    }
}

pub(crate) fn request_product<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
    requested: &mut Option<ProductRequest>,
) {
    let server = world.resource::<AssetServer>();
    let mount = server.runtime_source_generation();
    let handle = server.get_product_handle::<T>(reference);
    let states = world.resource::<AssetStates>();
    let version = if let Some(handle) = handle {
        let Some(version) = states.missing_asset_load_version(handle.id()) else {
            return;
        };
        version
    } else {
        AssetVersion::ZERO
    };
    let resuming = if let Some(LoadState::NotResident { reference }) = handle
        .and_then(|handle| states.state(handle.id()))
        .map(|state| state.load_state())
    {
        // A prefetched segment can become readable without a new mount or asset version.
        if !world
            .get_resource::<RuntimeAssetSource>()
            .is_some_and(|source| source.is_resident(*reference, None))
        {
            *requested = None;
            return;
        }
        true
    } else {
        false
    };
    let request = ProductRequest {
        mount,
        version,
        resuming,
    };
    if requested.replace(request) != Some(request) {
        let _ = world
            .resource_mut::<AssetServer>()
            .load_product::<T>(reference);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn terrain_and_foliage_keep_runtime_edits_and_independent_ownership() {
        let mut world = World::new();
        world.init_resource::<AssetServer>();
        world.init_resource::<Assets<Heightfield3dAsset>>();
        world.init_resource::<Heightfields>();
        let id = "0193f990-1111-7000-8000-000000000001".parse().unwrap();
        let product = AssetProductRef::primary(id);
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<Heightfield3dAsset>(product)
            .unwrap();
        let asset = Heightfield3dAsset::flat(3, 4, Vec2::splat(12.0), 2.0).unwrap();
        world
            .resource_mut::<Assets<Heightfield3dAsset>>()
            .insert(handle, asset.clone());
        let sources = (
            Terrain3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
            FoliageField3dSource {
                heightfield: Some(product),
                ..Default::default()
            },
        );
        let replaced = world.spawn(sources.clone()).id();
        let owned = world.spawn(sources.clone()).id();
        let runtime = world
            .spawn((
                sources.clone(),
                Terrain3d::new(asset.clone()),
                FoliageField3d::new(Arc::new(asset)),
            ))
            .id();
        hydrate(&mut world);
        let manual = world.entity_mut(replaced).take::<Terrain3d>().unwrap();
        world
            .entity_mut(replaced)
            .insert(manual)
            .remove::<Terrain3dSource>();
        world
            .entity_mut(owned)
            .remove::<(Terrain3d, FoliageField3d)>();
        hydrate(&mut world);
        assert!(world.get::<Terrain3d>(replaced).is_some());
        for entity in [owned, runtime] {
            world
                .get_mut::<Terrain3d>(entity)
                .unwrap()
                .settings
                .lod_rings = 4;
            world
                .get_mut::<FoliageField3d>(entity)
                .unwrap()
                .settings
                .seed = 42;
            world.entity_mut(entity).insert(sources.clone());
        }
        hydrate(&mut world);
        for entity in [owned, runtime] {
            assert_eq!(
                world.get::<Terrain3d>(entity).unwrap().settings.lod_rings,
                4
            );
            assert_eq!(
                world.get::<FoliageField3d>(entity).unwrap().settings.seed,
                42
            );
            world
                .entity_mut(entity)
                .remove::<(Terrain3dSource, FoliageField3dSource)>();
        }
        hydrate(&mut world);
        for entity in [owned, runtime] {
            assert_eq!(world.get::<Terrain3d>(entity).is_some(), entity == runtime);
            assert_eq!(
                world.get::<FoliageField3d>(entity).is_some(),
                entity == runtime
            );
        }
    }

    #[test]
    fn standalone_world_3d_simulation_plugin_loads_cooked_terrain_and_foliage_without_render_3d() {
        use nara_app::App;
        use nara_asset::{
            AssetAppExt, AssetId, AssetPlugin, RuntimeAssetMode, RuntimeAssetSource,
            source::MemoryAssetSource,
        };
        use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
        use nara_scene::{
            SceneAsset, SceneInstantiateOptions, ScenePlugin,
            authoring::{SceneDocument, SceneEntity, builtin_component_schemas},
            cook::cook_flattened_scene,
            cooked::UnknownComponentPolicy,
            instantiate_scene_asset_sync,
            spatial::SpatialPlugin,
        };

        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            SpatialPlugin,
            ScenePlugin,
            crate::World3dSimulationPlugin,
        ))
        .unwrap();

        let heightfield_id = "0193f990-1111-7000-8000-000000000101".parse().unwrap();
        let heightfield_ref = AssetProductRef::primary(heightfield_id);
        let heightfield_bytes = Heightfield3dAsset::flat(3, 3, Vec2::splat(8.0), 1.0)
            .unwrap()
            .encode_cooked()
            .unwrap();
        let mut memory = MemoryAssetSource::new();
        memory
            .insert(
                &nara_asset::source::asset_product_path(heightfield_ref),
                heightfield_bytes,
            )
            .unwrap();
        let source = RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            memory,
            [(heightfield_ref, NpakEntryKind::Heightfield)],
        );
        app.set_asset_source(source).unwrap();
        app.update().unwrap();

        let scene_doc_id = "0193f990-1111-7000-8000-000000000102".parse().unwrap();
        let scene_asset_id: AssetId = "0193f990-1111-7000-8000-000000000102".parse().unwrap();
        let entity_id = "0193f990-1111-7000-8000-000000000103".parse().unwrap();
        let mut doc = SceneDocument::new(scene_doc_id);
        let mut row = SceneEntity::new(entity_id, "Landscape");
        row.set(&Terrain3dSource {
            heightfield: Some(heightfield_ref),
            ..Default::default()
        })
        .unwrap();
        row.set(&FoliageField3dSource {
            heightfield: Some(heightfield_ref),
            ..Default::default()
        })
        .unwrap();
        doc.entities.push(row);

        let mut schemas = builtin_component_schemas().unwrap();
        schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas().unwrap());
        let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
        let cooked = cook_flattened_scene(&doc, &catalog).unwrap();
        let asset = SceneAsset::from_cooked(cooked.bytes).unwrap();

        let outcome = instantiate_scene_asset_sync(
            app.world_mut().unwrap(),
            scene_asset_id,
            &asset,
            SceneInstantiateOptions {
                unknown_components: UnknownComponentPolicy::Reject,
                ..Default::default()
            },
        )
        .unwrap();
        let entity = app
            .world()
            .resource::<nara_scene::SceneManager>()
            .entities(outcome.instance)
            .unwrap()[&entity_id];
        assert!(app.world().get::<Terrain3dSource>(entity).is_some());
        assert!(app.world().get::<FoliageField3dSource>(entity).is_some());
    }
}
