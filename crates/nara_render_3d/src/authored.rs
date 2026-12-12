use std::{marker::PhantomData, sync::Arc};

use nara_app::{App, PluginError};
use nara_asset::{
    Asset, AssetProductRef, AssetServer, AssetStates, Assets, Handle, LoadState, image::ImageAsset,
};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::query::{Or, With, Without},
};
use nara_scene::{
    components::{
        Billboard3dSource, Camera3dSource, EnvironmentMapSource, Fog3dSource, Mesh3dSource,
        ModelScene3dSource, ParticleEmitter3dSource, Projection3dSource, ReflectionProbe3dSource,
        SceneAssetLinks, SkyboxSource, StandardMaterialSource, Trail3dSource,
    },
    register_scene_dependency_kinds,
};

use crate::{
    Camera3d, Fog3d, LightCookie3d, Mesh3d, MsaaSamples, MultiMesh3d, ProceduralSky, Projection3d,
    Skybox, StandardMaterial, model_scene::share,
};

mod effects;

pub(super) fn register_dependency_kinds(app: &mut App) -> Result<(), PluginError> {
    register_scene_dependency_kinds(app, SkyboxSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, EnvironmentMapSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ReflectionProbe3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Mesh3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, StandardMaterialSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ModelScene3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Billboard3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ParticleEmitter3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Trail3dSource::visit_asset_links)
}

#[derive(Component)]
struct FromScene<T: Component>(PhantomData<T>);

pub(crate) fn hydrate(world: &mut World) {
    effects::hydrate(world);
    hydrate_cameras(world);
    sync_source(world, |world, entity, source: Fog3dSource| {
        let fog = Fog3d::from_source(&source);
        if fog.is_none() && world.get::<FromScene<Fog3d>>(entity).is_some() {
            world
                .entity_mut(entity)
                .remove::<(Fog3d, FromScene<Fog3d>)>();
        }
        fog
    });
    sync_source(world, |world, _, source: SkyboxSource| {
        if let Some(image) = source.image {
            resident_handle::<ImageAsset>(world, image);
        }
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
    let mut environments: Vec<_> = world
        .query::<&EnvironmentMapSource>()
        .iter(world)
        .map(|source| source.image)
        .collect();
    environments.extend(
        world
            .query::<&ReflectionProbe3dSource>()
            .iter(world)
            .map(|source| source.image),
    );
    environments.extend(
        world
            .query::<&LightCookie3d>()
            .iter(world)
            .filter_map(|cookie| cookie.image),
    );
    for image in environments {
        resident_handle::<ImageAsset>(world, image);
    }
    hydrate_asset(
        world,
        |source: &Mesh3dSource| source.mesh,
        |mesh: &Mesh3d| &mesh.0,
        |_, mesh| Mesh3d(mesh),
    );
    hydrate_asset(
        world,
        |source: &StandardMaterialSource| source.material,
        |material: &StandardMaterial| &material.0,
        |world, material| {
            for (reference, _) in material.dependencies() {
                resident_handle::<ImageAsset>(world, reference);
            }
            StandardMaterial(material)
        },
    );
    request_multimesh_products(world);
}

fn request_multimesh_products(world: &mut World) {
    use nara_asset::model::{Material3dAsset, MeshAsset};

    let products: Vec<_> = world
        .query::<&MultiMesh3d>()
        .iter(world)
        .map(|mesh| {
            (
                mesh.mesh,
                mesh.mesh_source,
                mesh.material,
                mesh.material_source,
            )
        })
        .collect();
    for (mesh, mesh_source, material, material_source) in products {
        if mesh.is_none()
            && let Some(source) = mesh_source
        {
            resident_handle::<MeshAsset>(world, source);
        }
        let material =
            material.or_else(|| resident_handle::<Material3dAsset>(world, material_source?));
        if let Some(material) =
            material.and_then(|handle| world.get_resource::<Assets<Material3dAsset>>()?.get(handle))
        {
            let images: Vec<_> = material
                .dependencies()
                .map(|(reference, _)| reference)
                .collect();
            for image in images {
                resident_handle::<ImageAsset>(world, image);
            }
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
        world.query_filtered::<(Entity, Option<&S>), Or<(With<S>, With<FromScene<T>>)>>();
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
                    publish(world, entity, value);
                }
            }
            None => {
                world.entity_mut(entity).remove::<(T, FromScene<T>)>();
            }
        }
    }
}

fn publish<T: Component>(world: &mut World, entity: Entity, value: T) {
    if let Ok(mut entity) = world.get_entity_mut(entity) {
        if !entity.contains::<T>() {
            entity.insert(FromScene::<T>(PhantomData));
        }
        entity.insert(value);
    }
}

fn hydrate_asset<S: Component, A: Asset + Clone, T: Component>(
    world: &mut World,
    select: impl Fn(&S) -> AssetProductRef,
    asset: impl Fn(&T) -> &Arc<A>,
    wrap: impl Fn(&mut World, Arc<A>) -> T,
) {
    let obsolete: Vec<_> = world
        .query_filtered::<Entity, (With<FromScene<T>>, Without<S>)>()
        .iter(world)
        .collect();
    for entity in obsolete {
        world.entity_mut(entity).remove::<(T, FromScene<T>)>();
    }
    let sources: Vec<_> = world
        .query::<(Entity, &S)>()
        .iter(world)
        .map(|(entity, source)| (entity, select(source)))
        .collect();
    for (entity, reference) in sources {
        if let Some(handle) = resident_handle(world, reference)
            && let Ok(value) = share(world, handle)
            && !world
                .get::<T>(entity)
                .is_some_and(|current| Arc::ptr_eq(asset(current), &value))
        {
            let component = wrap(world, value);
            publish(world, entity, component);
        }
    }
}

pub(crate) fn resident_handle<T: Asset>(
    world: &mut World,
    reference: AssetProductRef,
) -> Option<Handle<T>> {
    let server = world.get_resource::<AssetServer>()?;
    if let Some(handle) = server.get_product_handle(reference) {
        if world
            .get_resource::<Assets<T>>()
            .is_some_and(|assets| assets.get(handle).is_some())
        {
            return Some(handle);
        }
        if world
            .get_resource::<AssetStates>()
            .and_then(|states| states.state(handle.id()))
            .is_some_and(|state| !matches!(state.load_state(), LoadState::Removed))
        {
            return None;
        }
    }
    world
        .get_resource_mut::<AssetServer>()?
        .load_product::<T>(reference)
        .ok()?;
    None
}
