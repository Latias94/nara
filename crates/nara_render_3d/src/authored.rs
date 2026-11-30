use std::{marker::PhantomData, sync::Arc};

use nara_asset::{
    Asset, AssetProductRef, AssetServer, AssetStates, Assets, Handle, LoadState, image::ImageAsset,
};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::query::{Or, With, Without},
};
use nara_scene::components::{
    Camera3dSource, EnvironmentMapSource, Fog3dSource, Mesh3dSource, ModelScene3dSource,
    Projection3dSource, ReflectionProbe3dSource, SkyboxSource, StandardMaterialSource,
};

use crate::{
    Camera3d, Fog3d, Mesh3d, ModelScene3d, ModelSceneOverrides, MsaaSamples, ProceduralSky,
    Projection3d, Skybox, StandardMaterial, model_scene::share,
};

#[derive(Component)]
struct FromScene<T: Component>(PhantomData<T>);

pub(crate) fn hydrate(world: &mut World) {
    hydrate_cameras(world);
    sync_source(world, |_, _, source: Fog3dSource| {
        Fog3d::from_source(&source)
    });
    sync_source(world, |world, _, source: SkyboxSource| {
        if let Some(image) = source.image {
            resident_handle::<ImageAsset>(world, image);
        }
        Some(Skybox {
            color: source.color,
            image: source.image,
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
    sync_source(world, |world, _, source: ModelScene3dSource| {
        let animation_root = source.animation_root().ok()?;
        let material = match source.material {
            Some(reference) => Some(resident_handle(world, reference)?),
            None => None,
        };
        let model = resident_handle(world, source.model)?;
        Some(ModelScene3d {
            model,
            overrides: ModelSceneOverrides {
                material,
                enable_cameras: source.enable_cameras,
                enable_shadows: source.enable_shadows,
                collider: source.collider_mode().ok()?,
                animation_root,
                ..Default::default()
            },
        })
    });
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

fn resident_handle<T: Asset>(world: &mut World, reference: AssetProductRef) -> Option<Handle<T>> {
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
