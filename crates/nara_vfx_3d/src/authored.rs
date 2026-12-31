use std::collections::HashSet;

use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetLoadSet, AssetResolver, AssetServer, AssetSlot, AssetSlotRevision, AssetSnapshots, Assets,
    Handle,
    image::ImageAsset,
    model::{MeshAsset, register_model_asset_loaders},
};
use nara_ecs::{
    CachedQuery, Component, Entity, IntoScheduleConfigs, Local, World,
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
    crate::effect::install(app)?;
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

fn sync_effects(
    world: &mut World,
    mut meshes: Local<AssetSnapshots<MeshAsset>>,
    mut scratch: Local<Scratch>,
) {
    hydrate_inner(world, &mut meshes, &mut scratch);
    meshes.prune();
}

type Sources<S, R> = CachedQuery<Entity, Or<(With<S>, With<Applied<S, R>>)>>;
#[derive(Component, Copy, Clone, PartialEq)]
struct AuthoredCamera(Option<Entity>);
#[derive(PartialEq)]
pub(crate) struct DecalPbrMarker;
pub(crate) type BladeSockets = (Option<Entity>, Option<Entity>);
#[derive(Default)]
struct Scratch {
    identity_query: CachedQuery<(Entity, &'static nara_scene::EntityIdentity)>,
    families: CachedQuery<(Entity, &'static crate::effect::Family)>,
    blades: Option<Sources<BladeTrail3dSource, BladeSockets>>,
    pbr: Option<Sources<Decal3dSource, DecalPbrMarker>>,
    billboards: Option<Sources<Billboard3dSource, ()>>,
    decals: Option<Sources<Decal3dSource, ()>>,
    particles: Option<Sources<ParticleEmitter3dSource, MeshDependency>>,
    trails: Option<Sources<Trail3dSource, ()>>,
    gpu: CachedQuery<(nara_ecs::EntityRef<'static>, &'static GpuParticleEmitter3d)>,
    textures: TextureQueries,
    effects: Option<crate::effect::EffectQuery>,
    entities: Vec<Entity>,
    images: Vec<AssetSlot<ImageAsset>>,
    meshes: Vec<AssetSlot<MeshAsset>>,
    seen: HashSet<nara_asset::AssetProductRef>,
    identities: std::collections::HashMap<nara_core::EntityUuid, Option<Entity>>,
}
#[cfg(test)]
pub(super) fn hydrate(world: &mut World, meshes: &mut AssetSnapshots<MeshAsset>) {
    hydrate_inner(world, meshes, &mut Scratch::default())
}
fn hydrate_inner(world: &mut World, meshes: &mut AssetSnapshots<MeshAsset>, scratch: &mut Scratch) {
    crate::effect::sync(world, &mut scratch.entities, &mut scratch.effects, meshes);
    scratch.identities.clear();
    for (e, id) in scratch.identity_query.iter(world) {
        scratch
            .identities
            .entry(id.0)
            .and_modify(|old| *old = None)
            .or_insert(Some(e));
    }
    let resolve = |world: &World, e: Entity, id| {
        if let Some(member) = world.get::<nara_scene::SceneMember>(e) {
            let manager = world.get_resource::<nara_scene::SceneManager>()?;
            let mapped = manager.resolve_prefab_target(member.0, e, id);
            return manager.resolve_entity_ref(
                world,
                member.0,
                nara_scene::SceneEntityRef::Local(mapped),
            );
        }
        scratch.identities.get(&id).copied().flatten()
    };
    scratch.entities.clear();
    scratch
        .entities
        .extend(scratch.families.iter(world).map(|(e, _)| e));
    for &e in &scratch.entities {
        let family = *world.get::<crate::effect::Family>(e).unwrap();
        let owner = family.owner;
        let layers = world
            .get::<nara_render_data::RenderLayers>(owner)
            .copied()
            .unwrap_or_default();
        if world
            .get::<nara_render_data::RenderLayers>(e)
            .copied()
            .unwrap_or_default()
            != layers
        {
            world.entity_mut(e).insert(layers);
        }
    }
    scratch.entities.clear();
    let authored_camera = |world: &World, e| {
        let camera = |entity| {
            world
                .get::<crate::ParticleInteractions3d>(entity)
                .and_then(|i| i.collision_camera)
                .map(|id| (entity, id))
        };
        camera(e).or_else(|| {
            world
                .get::<crate::effect::Family>(e)
                .filter(|family| family.depth)
                .and_then(|family| camera(family.owner))
        })
    };
    scratch
        .entities
        .extend(scratch.gpu.iter(world).filter_map(|(e, _)| {
            (e.contains::<AuthoredCamera>() || authored_camera(world, e.id()).is_some())
                .then_some(e.id())
        }));
    for &e in &scratch.entities {
        let previous = world.get::<AuthoredCamera>(e).copied();
        if let Some((owner, id)) = authored_camera(world, e) {
            let camera = resolve(world, owner, id);
            let mut gpu = world.get_mut::<GpuParticleEmitter3d>(e).unwrap();
            if gpu.collision_camera != camera {
                gpu.collision_camera = camera;
            }
            if previous != Some(AuthoredCamera(camera)) {
                world.entity_mut(e).insert(AuthoredCamera(camera));
            }
        } else if let Some(AuthoredCamera(bound)) = previous {
            if let Some(mut gpu) = world.get_mut::<GpuParticleEmitter3d>(e)
                && gpu.collision_camera == bound
            {
                gpu.collision_camera = None;
            }
            world.entity_mut(e).remove::<AuthoredCamera>();
        }
    }
    sync_effect(
        world,
        &mut scratch.entities,
        &mut scratch.blades,
        |world, e, s: BladeTrail3dSource| {
            Some((
                resolve(world, e, s.root_socket),
                resolve(world, e, s.tip_socket),
            ))
        },
        |_, s, b| {
            Some(crate::BladeTrail3d {
                root_socket: b.0,
                tip_socket: b.1,
                lifetime: s.lifetime,
                min_distance: s.min_distance,
                max_angle_radians: s.max_angle_radians,
                teleport_distance: s.teleport_distance,
                max_points: s.max_points as usize,
                color: s.color,
                emitting: s.emitting,
                soft_depth: s.soft_depth,
                blend: s.blend,
                lit: s.lit,
                texture: s.texture.map(Into::into),
            })
        },
        |live, next| *live = next,
    );
    sync_effect(
        world,
        &mut scratch.entities,
        &mut scratch.pbr,
        |_, _, _: Decal3dSource| Some(DecalPbrMarker),
        |_, s, _| {
            Some(crate::DecalPbrMaterial3d {
                albedo_texture: s.albedo_texture.map(Into::into),
                normal_texture: s.normal_texture.map(Into::into),
                normal_rg: false,
                orm_texture: s.orm_texture.map(Into::into),
                roughness: s.roughness,
                metallic: s.metallic,
                normal_strength: s.normal_strength,
                emissive_strength: s.emissive_strength,
                affect_mask: s.affect_mask,
            })
        },
        |live, next| *live = next,
    );

    sync_effect(
        world,
        &mut scratch.entities,
        &mut scratch.billboards,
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
        &mut scratch.entities,
        &mut scratch.decals,
        no_dependency,
        |_, source: Decal3dSource, ()| {
            let feather = source.feather;
            let coverage = if source.ellipse {
                DecalCoverage3d::Ellipse { feather }
            } else {
                DecalCoverage3d::Box { feather }
            };
            Some(Decal3d {
                half_extents: source.half_extents,
                color: source.color,
                coverage,
                order: source.order,
                mode: source.mode,
                uv_rect: source.uv_rect,
                angle_fade: source.angle_fade,
                distance_fade: source.distance_fade,
                flipbook: source.flipbook,
            })
        },
        |live, next| *live = next,
    );
    sync_effect(
        world,
        &mut scratch.entities,
        &mut scratch.particles,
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
        &mut scratch.entities,
        &mut scratch.trails,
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
    let meshes = &mut scratch.meshes;
    let images = &mut scratch.images;
    images.clear();
    meshes.clear();
    for (entity, emitter) in scratch.gpu.iter(world) {
        let mesh = entity.get::<GpuParticleMesh3d>();
        let atlas = entity.get::<GpuParticleAtlas3d>();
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
    request_assets(world, meshes, &mut scratch.seen);
    request_textures(&mut scratch.textures, world, images, &mut scratch.seen);
}

pub(crate) fn particle_slot<T: nara_asset::Asset>(
    runtime: Option<&AssetSlot<T>>,
    product: Option<nara_asset::AssetProductRef>,
) -> Option<AssetSlot<T>> {
    runtime.cloned().or_else(|| product.map(AssetSlot::product))
}

#[derive(Default)]
struct TextureQueries {
    blade: CachedQuery<&'static crate::BladeTrail3d>,
    pbr: CachedQuery<&'static crate::DecalPbrMaterial3d>,
    billboard: CachedQuery<&'static Billboard3d>,
    particle: CachedQuery<&'static ParticleEmitter3d>,
    trail: CachedQuery<&'static Trail3d>,
    decal: CachedQuery<&'static DecalMaterial3d>,
}
fn request_textures(
    queries: &mut TextureQueries,
    world: &mut World,
    textures: &mut Vec<AssetSlot<ImageAsset>>,
    seen: &mut HashSet<nara_asset::AssetProductRef>,
) {
    textures.extend(queries.blade.iter(world).filter_map(|s| s.texture.clone()));
    for m in queries.pbr.iter(world) {
        textures.extend(
            [
                m.albedo_texture.clone(),
                m.normal_texture.clone(),
                m.orm_texture.clone(),
            ]
            .into_iter()
            .flatten(),
        );
    }

    textures.extend(
        queries
            .billboard
            .iter(world)
            .filter_map(|effect| effect.texture.clone()),
    );
    textures.extend(
        queries
            .particle
            .iter(world)
            .filter_map(|effect| effect.settings.texture.clone()),
    );
    textures.extend(
        queries
            .trail
            .iter(world)
            .filter_map(|effect| effect.settings.texture.clone()),
    );
    textures.extend(
        queries
            .decal
            .iter(world)
            .filter_map(|effect| effect.texture.clone()),
    );
    request_assets(world, textures, seen);
}

fn request_assets<T: nara_asset::Asset>(
    world: &mut World,
    slots: &mut Vec<AssetSlot<T>>,
    seen: &mut HashSet<nara_asset::AssetProductRef>,
) {
    seen.clear();
    for slot in slots.drain(..) {
        if let Some(product) = world
            .get_resource::<AssetServer>()
            .and_then(|server| AssetResolver::product_reference(&slot, server))
            && seen.insert(product)
        {
            let _ = AssetResolver::request(world, &slot);
        }
    }
}

fn no_dependency<S>(_: &mut World, _: Entity, _: S) -> Option<()> {
    Some(())
}

pub(crate) type MeshDependency = Option<(Handle<MeshAsset>, AssetSlotRevision)>;

fn mesh_dependency(
    world: &mut World,
    _: Entity,
    source: ParticleEmitter3dSource,
) -> Option<MeshDependency> {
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

// A source owns only the component instance it inserted. Discard runs before
// removal or direct replacement, including a remove/reinsert within one tick.
pub(crate) fn release<S: Component, R: Send + Sync + 'static>(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld<'_>,
    ctx: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    if let Some(mut applied) = world.get_mut::<Applied<S, R>>(ctx.entity) {
        applied.owns_component = false;
    }
}

fn sync_effect<S, T, R>(
    world: &mut World,
    sources: &mut Vec<Entity>,
    query: &mut Option<Sources<S, R>>,
    revision: impl Fn(&mut World, Entity, S) -> Option<R>,
    mut convert: impl FnMut(&mut World, S, &R) -> Option<T>,
    update: impl Fn(&mut T, T),
) where
    S: Component + Copy + PartialEq,
    T: Component<Mutability = nara_ecs::bevy_ecs::component::Mutable>,
    R: PartialEq + Send + Sync + 'static,
{
    let query = query.get_or_insert_with(|| CachedQuery::new_in(world));
    sources.clear();
    sources.extend(query.iter(world));
    for &entity in sources.iter() {
        let source = world.get::<S>(entity).copied();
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
        let Some(revision) = revision(world, entity, source) else {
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
