use std::collections::BTreeSet;

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetLoadSet, AssetResolver, AssetServer, AssetSlot, AssetSlotRevision, AssetSnapshots, Assets,
    Handle,
    image::ImageAsset,
    model::{MeshAsset, register_model_asset_loaders},
};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Local, World,
    bevy_ecs::query::{Or, With},
};
use nara_scene::{
    SceneUpdateSet,
    components::{
        Billboard3dSource, BladeTrail3dSource, Decal3dSource, ParticleEmitter3dSource,
        SceneAssetLinks, Trail3dSource, VfxEffect3dSource,
    },
    register_scene_dependency_kinds,
};

use crate::vfx::{
    Billboard3d, BillboardAlignment3d, Decal3d, DecalCoverage3d, DecalMaterial3d, LifetimeCurve,
    ParticleEmitter3d, ParticleSettings3d, ParticleShape3d, Trail3d, TrailSettings3d,
};
use crate::{GpuParticleAtlas3d, GpuParticleEmitter3d, GpuParticleMesh3d, GpuParticleRenderer3d};

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    register_model_asset_loaders(app)?;
    register_scene_dependency_kinds(app, BladeTrail3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Decal3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, VfxEffect3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Billboard3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, ParticleEmitter3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, Trail3dSource::visit_asset_links)?;
    register_scene_dependency_kinds(app, GpuParticleEmitter3d::visit_asset_links)?;
    app.add_systems(
        CoreStage::TaskUpdate,
        sync_effects
            .after(AssetLoadSet::Publish)
            .after(SceneUpdateSet)
            .in_set(nara_scene::spatial::SpatialTaskSet::Effects),
    )?;
    Ok(())
}

fn sync_effects(world: &mut World, mut meshes: Local<AssetSnapshots<MeshAsset>>) {
    hydrate(world, &mut meshes);
    meshes.prune();
}

pub(super) fn hydrate(world: &mut World, meshes: &mut AssetSnapshots<MeshAsset>) {
    sync_effect(
        world,
        no_dependency,
        |_, source: Billboard3dSource, ()| {
            Some(Billboard3d {
                alignment: if source.y_axis {
                    BillboardAlignment3d::YAxis
                } else {
                    BillboardAlignment3d::ScreenAligned
                },
                size: source.size,
                color: source.color,
                texture: source.texture.map(Into::into),
                soft_depth: source.soft_depth,
            })
        },
        |live, next| *live = next,
    );
    sync_effect(
        world,
        no_dependency,
        |_, source: Decal3dSource, ()| {
            let feather = source.feather;
            let coverage = if source.ellipse {
                DecalCoverage3d::Ellipse { feather }
            } else {
                DecalCoverage3d::Box { feather }
            };
            Some(
                Decal3d::new(source.half_extents)
                    .with_color(source.color)
                    .with_coverage(coverage)
                    .with_sort_order(source.order),
            )
        },
        |live, next| *live = next,
    );
    sync_effect(
        world,
        mesh_dependency,
        |world, source: ParticleEmitter3dSource, mesh| {
            let shape = if let Some((handle, _)) = mesh {
                ParticleShape3d::Mesh(meshes.resolve(world, &AssetSlot::handle(*handle))?)
            } else if let Some(stretch_seconds) = source.stretch_seconds {
                ParticleShape3d::VelocityStretched { stretch_seconds }
            } else {
                ParticleShape3d::CameraFacing
            };
            Some(ParticleEmitter3d::new(ParticleSettings3d {
                shape,
                rate: source.rate,
                lifetime: source.lifetime,
                velocity: source.velocity,
                velocity_spread: source.velocity_spread,
                gravity: source.gravity,
                drag: source.drag,
                size: LifetimeCurve::linear(source.start_size, source.end_size),
                color: LifetimeCurve::linear(source.start_color, source.end_color),
                texture: source.texture.map(Into::into),
                soft_depth: source.soft_depth,
                max_particles: source.max_particles as usize,
                seed: source.seed,
            }))
        },
        |live, next| live.settings = next.settings,
    );
    sync_effect(
        world,
        no_dependency,
        |_, source: Trail3dSource, ()| {
            Some(Trail3d::new(TrailSettings3d {
                emitting: source.emitting,
                lifetime: source.lifetime,
                min_distance: source.min_distance,
                width: LifetimeCurve::linear(source.start_width, source.end_width),
                color: LifetimeCurve::linear(source.start_color, source.end_color),
                texture: source.texture.map(Into::into),
                soft_depth: source.soft_depth,
                max_points: source.max_points as usize,
            }))
        },
        |live, next| live.settings = next.settings,
    );
    let mut meshes = Vec::new();
    let mut images = Vec::new();
    for (emitter, mesh, atlas) in world
        .query::<(
            &GpuParticleEmitter3d,
            Option<&GpuParticleMesh3d>,
            Option<&GpuParticleAtlas3d>,
        )>()
        .iter(world)
    {
        match emitter.renderer {
            GpuParticleRenderer3d::Billboard => {}
            GpuParticleRenderer3d::Mesh => {
                meshes.extend(particle_slot(mesh.map(|mesh| &mesh.0), emitter.mesh))
            }
            GpuParticleRenderer3d::Atlas { .. } => images.extend(particle_slot(
                atlas.map(|atlas| &atlas.0),
                emitter.atlas_texture,
            )),
        }
    }
    request_assets(world, meshes);
    request_assets(world, images);
    request_textures(world);
}

pub(crate) fn particle_slot<T: nara_asset::Asset>(
    runtime: Option<&AssetSlot<T>>,
    product: Option<nara_asset::AssetProductRef>,
) -> Option<AssetSlot<T>> {
    runtime.cloned().or_else(|| product.map(AssetSlot::product))
}

fn request_textures(world: &mut World) {
    let mut textures = Vec::<AssetSlot<ImageAsset>>::new();
    textures.extend(
        world
            .query::<&Billboard3d>()
            .iter(world)
            .filter_map(|effect| effect.texture.clone()),
    );
    textures.extend(
        world
            .query::<&ParticleEmitter3d>()
            .iter(world)
            .filter_map(|effect| effect.settings.texture.clone()),
    );
    textures.extend(
        world
            .query::<&Trail3d>()
            .iter(world)
            .filter_map(|effect| effect.settings.texture.clone()),
    );
    textures.extend(
        world
            .query::<&DecalMaterial3d>()
            .iter(world)
            .filter_map(|effect| effect.texture.clone()),
    );
    request_assets(world, textures);
}

fn request_assets<T: nara_asset::Asset>(world: &mut World, slots: Vec<AssetSlot<T>>) {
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

fn no_dependency<S>(_: &mut World, _: S) -> Option<()> {
    Some(())
}

type MeshDependency = Option<(Handle<MeshAsset>, AssetSlotRevision)>;

fn mesh_dependency(world: &mut World, source: ParticleEmitter3dSource) -> Option<MeshDependency> {
    let Some(reference) = source.mesh else {
        return Some(None);
    };
    let slot = AssetSlot::product(reference);
    let resolved = AssetResolver::<MeshAsset>::resolve(world, Some(&slot));
    if resolved.value.is_none() {
        let _ = AssetResolver::request(world, &slot);
        return None;
    }
    let handle = resolved.handle?;
    let revision = world
        .get_resource::<Assets<MeshAsset>>()?
        .slot_revision(handle);
    Some(Some((handle, revision)))
}

#[derive(Component)]
struct Applied<S: Component, R: Send + Sync + 'static> {
    source: S,
    revision: R,
    owns_component: bool,
}

fn sync_effect<S, T, R>(
    world: &mut World,
    revision: impl Fn(&mut World, S) -> Option<R>,
    mut convert: impl FnMut(&mut World, S, &R) -> Option<T>,
    update: impl Fn(&mut T, T),
) where
    S: Component + Copy + PartialEq,
    T: Component<Mutability = nara_ecs::bevy_ecs::component::Mutable>,
    R: PartialEq + Send + Sync + 'static,
{
    let mut query =
        world.query_filtered::<(Entity, Option<&S>), Or<(With<S>, With<Applied<S, R>>)>>();
    let sources: Vec<_> = query
        .iter(world)
        .map(|(entity, source)| (entity, source.copied()))
        .collect();
    for (entity, source) in sources {
        let Some(source) = source else {
            if let Ok(mut entity) = world.get_entity_mut(entity)
                && entity
                    .take::<Applied<S, R>>()
                    .is_some_and(|applied| applied.owns_component)
            {
                entity.remove::<T>();
            }
            continue;
        };
        let Some(revision) = revision(world, source) else {
            continue;
        };
        if world.get::<T>(entity).is_some()
            && world
                .get::<Applied<S, R>>(entity)
                .is_some_and(|applied| applied.source == source && applied.revision == revision)
        {
            continue;
        }
        if let Some(effect) = convert(world, source, &revision)
            && let Ok(mut entity) = world.get_entity_mut(entity)
        {
            let owns_component = !entity.contains::<T>()
                || entity
                    .get::<Applied<S, R>>()
                    .is_some_and(|applied| applied.owns_component);
            if let Some(mut live) = entity.get_mut::<T>() {
                update(&mut live, effect);
            } else {
                entity.insert(effect);
            }
            entity.insert(Applied {
                source,
                revision,
                owns_component,
            });
        }
    }
}
