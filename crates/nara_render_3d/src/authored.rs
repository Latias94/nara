use std::{collections::BTreeSet, marker::PhantomData};

use nara_app::{App, PluginError};
use nara_asset::{
    Asset, AssetProductRef, AssetResolver, AssetServer, AssetSlot, Handle, TextureRef,
    image::ImageAsset, model::Material3dAsset,
};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::query::{Or, With},
};
use nara_scene::{
    components::{
        Billboard3dSource, Camera3dSource, EnvironmentMapSource, Fog3dSource, ModelScene3dSource,
        ParticleEmitter3dSource, Projection3dSource, ReflectionProbe3dSource, SceneAssetLinks,
        SkyboxSource, Trail3dSource,
    },
    register_scene_dependency_kinds,
};

use crate::{
    Camera3d, EnvironmentMap, Fog3d, LightCookie3d, Mesh3d, MsaaSamples, MultiMesh3d,
    ProceduralSky, Projection3d, ReflectionProbe3d, Skybox, StandardMaterial, model_scene::share,
};

mod effects;

pub(super) fn register_dependency_kinds(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_kinds(app, SkyboxSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, EnvironmentMapSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ReflectionProbe3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Mesh3d::visit_asset_links)?;
    register_scene_dependency_kinds(app, StandardMaterial::visit_asset_links)?;
    register_scene_dependency_kinds(app, ModelScene3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Billboard3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ParticleEmitter3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Trail3dSource::visit_asset_links)
}

#[derive(Component)]
struct Hydrated<S: Component>(PhantomData<S>);

pub(crate) fn hydrate(world: &mut World) {
    effects::hydrate(world);
    hydrate_cameras(world);
    sync_source(world, |world, entity, source: Fog3dSource| {
        let fog = Fog3d::from_source(&source);
        if fog.is_none() && world.get::<Hydrated<Fog3dSource>>(entity).is_some() {
            world
                .entity_mut(entity)
                .remove::<(Fog3d, Hydrated<Fog3dSource>)>();
        }
        fog
    });
    sync_source(world, |_, _, source: SkyboxSource| {
        Some(Skybox {
            color: source.color,
            image: source.image.map(Into::into),
            procedural: source.gradient.then_some(ProceduralSky {
                zenith: source.zenith,
                horizon: source.horizon,
                ground: source.ground,
            }),
        })
    });
    let mut environments: Vec<AssetSlot<ImageAsset>> = world
        .query::<&EnvironmentMapSource>()
        .iter(world)
        .map(|source| AssetSlot::Product(source.image))
        .collect();
    environments.extend(
        world
            .query::<&ReflectionProbe3dSource>()
            .iter(world)
            .map(|source| AssetSlot::Product(source.image)),
    );
    environments.extend(
        world
            .query::<&LightCookie3d>()
            .iter(world)
            .filter_map(|cookie| cookie.texture.clone()),
    );
    environments.extend(
        world
            .query::<&EnvironmentMap>()
            .iter(world)
            .filter_map(|map| map.image_slot().cloned()),
    );
    environments.extend(
        world
            .query::<&ReflectionProbe3d>()
            .iter(world)
            .filter_map(|probe| probe.environment.as_ref()?.image_slot().cloned()),
    );
    environments.extend(
        world
            .query::<&Skybox>()
            .iter(world)
            .filter_map(|sky| image_slot(sky.image.as_ref()?)),
    );
    environments.extend(
        world
            .query::<&crate::Material3d>()
            .iter(world)
            .flat_map(crate::Material3d::textures)
            .filter_map(image_slot),
    );
    request_slots(world, environments);
    request_mesh_products(world);
}

fn request_mesh_products(world: &mut World) {
    let mut meshes = Vec::new();
    let mut materials = Vec::new();
    {
        let mut query = world.query::<&Mesh3d>();
        for mesh in query.iter(world) {
            meshes.push(mesh.0.clone());
        }
    }
    let mut query = world.query::<&StandardMaterial>();
    for material in query.iter(world) {
        materials.push(material.0.clone());
    }
    let mut query = world.query::<&MultiMesh3d>();
    for batch in query.iter(world) {
        meshes.push(batch.mesh.clone());
        materials.extend(batch.material.clone());
    }
    request_slots(world, meshes);
    request_material_products(world, materials);
}

pub(crate) fn request_material_products(
    world: &mut World,
    materials: impl IntoIterator<Item = AssetSlot<Material3dAsset>>,
) {
    let mut images = Vec::new();
    for material in materials {
        let _ = AssetResolver::request(world, &material);
        if let Some(material) = AssetResolver::resolve(world, Some(&material)).value {
            images.extend(
                material
                    .descriptor()
                    .texture_slots()
                    .into_iter()
                    .filter_map(|(_, binding)| image_slot(&binding?.texture)),
            );
        }
    }
    request_slots(world, images);
}

fn image_slot(texture: &TextureRef) -> Option<AssetSlot<ImageAsset>> {
    match texture {
        TextureRef::Image(slot) => Some(slot.clone()),
        TextureRef::RenderTarget(_) => None,
    }
}

fn request_slots<T: Asset>(world: &mut World, slots: Vec<AssetSlot<T>>) {
    let mut seen = BTreeSet::new();
    for slot in slots {
        if let Some(product) = world
            .get_resource::<AssetServer>()
            .and_then(|server| AssetResolver::product_reference(&slot, server))
            && seen.insert(product)
        {
            let _ = AssetResolver::request(world, &slot);
        }
    }
}

fn hydrate_cameras(world: &mut World) {
    sync_source(world, |world, entity, source: Camera3dSource| {
        source.validate().ok()?;
        let projection = world
            .get::<Projection3dSource>(entity)
            .copied()
            .unwrap_or_default();
        projection.validate().ok()?;
        let projection = match projection.orthographic_height {
            Some(viewport_height) => Projection3d::Orthographic {
                viewport_height,
                near: projection.near,
                far: projection.far.unwrap_or(1_000.0),
            },
            None => Projection3d::Perspective {
                fov_y: projection.fov_y,
                near: projection.near,
                far: projection.far,
            },
        };
        Some(Camera3d {
            enabled: source.enabled,
            order: source.order,
            clear_color: source.clear_color,
            aspect_ratio: source.aspect_ratio,
            msaa: if source.msaa_4x {
                MsaaSamples::X4
            } else {
                MsaaSamples::Off
            },
            projection,
            ..world.get::<Camera3d>(entity).copied().unwrap_or_default()
        })
    });
}

fn sync_source<S: Component + Clone, T: Component + PartialEq>(
    world: &mut World,
    bind: impl Fn(&mut World, Entity, S) -> Option<T>,
) {
    let mut query =
        world.query_filtered::<(Entity, Option<&S>), Or<(With<S>, With<Hydrated<S>>)>>();
    let sources: Vec<_> = query
        .iter(world)
        .map(|(entity, source)| (entity, source.cloned()))
        .collect();
    for (entity, source) in sources {
        match source {
            Some(source) => {
                if let Some(value) = bind(world, entity, source)
                    && world.get::<T>(entity) != Some(&value)
                {
                    publish::<S, T>(world, entity, value);
                }
            }
            None => {
                world.entity_mut(entity).remove::<(T, Hydrated<S>)>();
            }
        }
    }
}

fn publish<S: Component, T: Component>(world: &mut World, entity: Entity, value: T) {
    if let Ok(mut entity) = world.get_entity_mut(entity) {
        if !entity.contains::<T>() {
            entity.insert(Hydrated::<S>(PhantomData));
        }
        entity.insert(value);
    }
}

pub(crate) fn resident_handle<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Option<Handle<T>> {
    let slot = AssetSlot::product(reference);
    let resolved = AssetResolver::resolve(world, Some(&slot));
    if resolved.value.is_some() {
        return resolved.handle;
    }
    let _ = AssetResolver::<T>::request(world, &slot);
    None
}
