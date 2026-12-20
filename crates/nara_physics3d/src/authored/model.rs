use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_asset::{
    AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets, LoadState,
    model::{MeshAsset, ModelAsset},
};
use nara_core::EntityUuid;
use nara_ecs::{
    Component, Entity, Local, Resource, World,
    bevy_ecs::query::{Or, QueryState, With},
};
use nara_scene::{
    Name,
    components::{MeshCollider3d, MeshColliderMode, ModelScene3dSource},
    spatial::{ChildOf, Transform3d},
};

/// Selects which subsystem instantiates node transforms and primitive `MeshCollider3d` components
/// for `ModelScene3dSource` entities using `bounds` or `trimesh` collider modes.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelColliderProvider {
    /// `Physics3dPlugin` instantiates minimal CPU-only model node transforms and `MeshCollider3d`
    /// primitives without materials, images, cameras, or `render-3d`.
    #[default]
    Headless,
    /// An external model scene instantiator (such as `Render3dCorePlugin` or `ModelScene3dPlugin`)
    /// owns model hierarchy and primitive `MeshCollider3d` instantiation.
    External,
}

/// Stable node identity attached to CPU-only headless model collision hierarchy nodes.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadlessModelNode3d(pub EntityUuid);

/// Latest failure encountered while instantiating headless CPU model colliders for an entity.
/// Any previously published collision hierarchy remains active until fixed, retired, or removed.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct ModelColliderFailure3d {
    pub message: String,
}

#[derive(Component)]
struct OwnedHeadlessModelColliders {
    roots: Vec<Entity>,
    stamp: HeadlessModelColliderStamp,
}

#[derive(Clone, PartialEq, Eq)]
struct HeadlessModelColliderStamp {
    model_ref: AssetProductRef,
    mode: MeshColliderMode,
    model: AssetSlotRevision,
    meshes: Vec<(AssetProductRef, AssetSlotRevision)>,
    mount: u64,
}

struct PreparedNode {
    id: EntityUuid,
    name: String,
    parent: Option<usize>,
    pose: Transform3d,
    primitives: Vec<Arc<MeshAsset>>,
}

struct PreparedCollisionModel {
    nodes: Vec<PreparedNode>,
    mode: MeshColliderMode,
    stamp: HeadlessModelColliderStamp,
}

enum PrepareOutcome {
    Current,
    Pending,
    Ready(PreparedCollisionModel),
    Failed(String),
}

type HydrateCandidateQuery = QueryState<
    (Entity, Option<&'static ModelScene3dSource>),
    Or<(
        With<ModelScene3dSource>,
        With<OwnedHeadlessModelColliders>,
        With<ModelColliderFailure3d>,
    )>,
>;

type RetireOwnedQuery = QueryState<
    Entity,
    Or<(
        With<OwnedHeadlessModelColliders>,
        With<ModelColliderFailure3d>,
    )>,
>;

#[derive(Default)]
pub(crate) struct HydrateModelQueryCache {
    candidates: Option<HydrateCandidateQuery>,
    retire: Option<RetireOwnedQuery>,
}

pub(crate) fn hydrate_model_mesh_colliders(
    world: &mut World,
    mut cache: Local<HydrateModelQueryCache>,
) {
    let provider = world
        .get_resource::<ModelColliderProvider>()
        .copied()
        .unwrap_or_default();
    if provider == ModelColliderProvider::External {
        retire_all(world, &mut cache.retire);
        return;
    }

    if world.component_id::<ModelScene3dSource>().is_none()
        && world
            .component_id::<OwnedHeadlessModelColliders>()
            .is_none()
        && world.component_id::<ModelColliderFailure3d>().is_none()
    {
        return;
    }

    let query = cache
        .candidates
        .get_or_insert_with(|| world.query_filtered());
    if query.iter(world).next().is_none() {
        return;
    }
    let candidates: Vec<_> = query
        .iter(world)
        .map(|(entity, source)| (entity, source.cloned()))
        .collect();

    for (root, source) in candidates {
        if world.get_entity(root).is_err() {
            continue;
        }
        let Some(source) = source else {
            retire(world, root);
            world.entity_mut(root).remove::<ModelColliderFailure3d>();
            continue;
        };
        let mode = match source.collider_mode() {
            Ok(Some(mode)) => mode,
            Ok(None) => {
                retire(world, root);
                world.entity_mut(root).remove::<ModelColliderFailure3d>();
                continue;
            }
            Err(error) => {
                world.entity_mut(root).insert(ModelColliderFailure3d {
                    message: error.to_string(),
                });
                continue;
            }
        };

        let existing = world
            .get::<OwnedHeadlessModelColliders>(root)
            .map(|owned| owned.stamp.clone());
        match prepare_model(world, source.model, mode, existing.as_ref()) {
            PrepareOutcome::Current => {
                if world.get::<ModelColliderFailure3d>(root).is_some() {
                    world.entity_mut(root).remove::<ModelColliderFailure3d>();
                }
            }
            PrepareOutcome::Pending => {}
            PrepareOutcome::Ready(prepared) => publish(world, root, prepared),
            PrepareOutcome::Failed(message) => {
                world
                    .entity_mut(root)
                    .insert(ModelColliderFailure3d { message });
            }
        }
    }
}

fn prepare_model(
    world: &mut World,
    model_ref: AssetProductRef,
    mode: MeshColliderMode,
    existing: Option<&HeadlessModelColliderStamp>,
) -> PrepareOutcome {
    let Some(mount) = world
        .get_resource::<AssetServer>()
        .map(AssetServer::runtime_source_generation)
    else {
        return PrepareOutcome::Failed(
            "AssetServer is unavailable; install AssetPlugin to load ModelScene3dSource colliders"
                .to_owned(),
        );
    };
    if world.get_resource::<Assets<ModelAsset>>().is_none()
        || world.get_resource::<Assets<MeshAsset>>().is_none()
    {
        return PrepareOutcome::Failed(
            "ModelAsset and MeshAsset loaders are unavailable for headless ModelScene3dSource colliders"
                .to_owned(),
        );
    }

    let model_handle = world.resource_scope(|world, mut server: nara_ecs::Mut<AssetServer>| {
        let models = world.get_resource::<Assets<ModelAsset>>();
        let states = world.get_resource::<AssetStates>();
        server.get_or_load_product::<ModelAsset>(model_ref, models, states)
    });
    let model_handle = match model_handle {
        Ok(handle) => handle,
        Err(error) => {
            return PrepareOutcome::Failed(format!(
                "failed to request model product {model_ref}: {error}"
            ));
        }
    };

    if let Some(LoadState::Failed { message }) = world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(model_handle.id()))
        .map(|state| state.load_state())
    {
        return PrepareOutcome::Failed(format!(
            "model product {model_ref} failed to load: {message}"
        ));
    }

    let Some((model, model_revision)) =
        world
            .get_resource::<Assets<ModelAsset>>()
            .and_then(|models| {
                models
                    .get(model_handle)
                    .map(|model| (model.clone(), models.slot_revision(model_handle)))
            })
    else {
        return PrepareOutcome::Pending;
    };

    let unique_meshes: BTreeSet<AssetProductRef> = model
        .nodes()
        .iter()
        .flat_map(|node| node.primitives.iter().map(|primitive| primitive.mesh))
        .collect();

    if let Some(previous) = existing
        && previous.model_ref == model_ref
        && previous.mode == mode
        && previous.model == model_revision
        && previous.mount == mount
        && previous.meshes.len() == unique_meshes.len()
        && meshes_match_stamp(world, &previous.meshes)
    {
        return PrepareOutcome::Current;
    }

    let mut mesh_handles = Vec::with_capacity(unique_meshes.len());
    let request_result = world.resource_scope(|world, mut server: nara_ecs::Mut<AssetServer>| {
        let meshes = world.get_resource::<Assets<MeshAsset>>();
        let states = world.get_resource::<AssetStates>();
        for &mesh_ref in &unique_meshes {
            let handle = server
                .get_or_load_product::<MeshAsset>(mesh_ref, meshes, states)
                .map_err(|error| {
                    format!(
                        "failed to request mesh product {mesh_ref} for model {model_ref}: {error}"
                    )
                })?;
            mesh_handles.push((mesh_ref, handle));
        }
        Ok::<(), String>(())
    });
    if let Err(message) = request_result {
        return PrepareOutcome::Failed(message);
    }

    let states = world.get_resource::<AssetStates>();
    let meshes = world.resource::<Assets<MeshAsset>>();
    let mut resident_meshes = BTreeMap::new();
    let mut mesh_stamps = Vec::with_capacity(mesh_handles.len());
    let mut pending = false;
    for (mesh_ref, handle) in mesh_handles {
        if let Some(LoadState::Failed { message }) = states
            .and_then(|states| states.state(handle.id()))
            .map(|state| state.load_state())
        {
            return PrepareOutcome::Failed(format!(
                "mesh product {mesh_ref} failed to load: {message}"
            ));
        }
        if let Some(mesh) = meshes.get(handle) {
            mesh_stamps.push((mesh_ref, meshes.slot_revision(handle)));
            resident_meshes.insert(mesh_ref, Arc::new(mesh.clone()));
        } else {
            pending = true;
        }
    }
    if pending {
        return PrepareOutcome::Pending;
    }

    let mut nodes = Vec::with_capacity(model.nodes().len());
    for node in model.nodes() {
        let Some(pose) = Transform3d::try_from_affine(node.local_transform) else {
            return PrepareOutcome::Failed(format!(
                "model node {} cannot be represented by a finite local TRS",
                node.id
            ));
        };
        let primitives = node
            .primitives
            .iter()
            .map(|primitive| Arc::clone(&resident_meshes[&primitive.mesh]))
            .collect();
        nodes.push(PreparedNode {
            id: node.id,
            name: node.name.clone(),
            parent: node.parent.map(|parent| parent as usize),
            pose,
            primitives,
        });
    }

    PrepareOutcome::Ready(PreparedCollisionModel {
        nodes,
        mode,
        stamp: HeadlessModelColliderStamp {
            model_ref,
            mode,
            model: model_revision,
            meshes: mesh_stamps,
            mount,
        },
    })
}

fn meshes_match_stamp(world: &World, stamp: &[(AssetProductRef, AssetSlotRevision)]) -> bool {
    let Some(server) = world.get_resource::<AssetServer>() else {
        return false;
    };
    let Some(meshes) = world.get_resource::<Assets<MeshAsset>>() else {
        return false;
    };
    stamp.iter().all(|&(reference, revision)| {
        server
            .get_product_handle::<MeshAsset>(reference)
            .is_some_and(|handle| {
                meshes.contains_id(handle.id()) && meshes.slot_revision(handle) == revision
            })
    })
}

fn publish(world: &mut World, root: Entity, prepared: PreparedCollisionModel) {
    retire(world, root);
    let objects: Vec<_> = prepared
        .nodes
        .iter()
        .map(|node| {
            world
                .spawn((
                    HeadlessModelNode3d(node.id),
                    Name::new(node.name.clone()),
                    node.pose,
                ))
                .id()
        })
        .collect();
    let mut roots = Vec::new();
    for (node, &entity) in prepared.nodes.into_iter().zip(&objects) {
        let parent = node.parent.map_or(root, |parent| objects[parent]);
        if parent == root {
            roots.push(entity);
        }
        world.entity_mut(entity).insert(ChildOf(parent));
        for mesh in node.primitives {
            world.spawn((
                MeshCollider3d {
                    mode: prepared.mode,
                    mesh,
                },
                Transform3d::IDENTITY,
                ChildOf(entity),
            ));
        }
    }
    world
        .entity_mut(root)
        .insert(OwnedHeadlessModelColliders {
            roots,
            stamp: prepared.stamp,
        })
        .remove::<ModelColliderFailure3d>();
}

fn retire(world: &mut World, root: Entity) {
    let Ok(mut entity) = world.get_entity_mut(root) else {
        return;
    };
    if let Some(ownership) = entity.take::<OwnedHeadlessModelColliders>() {
        for child in ownership.roots {
            if world.get_entity(child).is_ok() {
                world.despawn(child);
            }
        }
    }
}

fn retire_all(world: &mut World, cache: &mut Option<RetireOwnedQuery>) {
    if world
        .component_id::<OwnedHeadlessModelColliders>()
        .is_none()
        && world.component_id::<ModelColliderFailure3d>().is_none()
    {
        return;
    }
    let query = cache.get_or_insert_with(|| world.query_filtered());
    if query.iter(world).next().is_none() {
        return;
    }
    let owned: Vec<_> = query.iter(world).collect();
    for root in owned {
        retire(world, root);
        if let Ok(mut entity) = world.get_entity_mut(root) {
            entity.remove::<ModelColliderFailure3d>();
        }
    }
}
