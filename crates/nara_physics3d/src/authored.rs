use std::{collections::BTreeMap, sync::Arc};

use bevy_ecs::{
    change_detection::{DetectChanges, Ref, Tick},
    entity::EntityHashSet,
    prelude::{Bundle, Commands, Component, Entity, Local, Or, Query, Res, ResMut, With},
    query::QueryData,
    system::{EntityCommands, SystemParam},
};
use nara_app::{App, PluginError};
use nara_asset::{
    Asset, AssetAppExt, AssetError, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates,
    Assets,
    convex_hull::{ConvexHullSetAsset, ConvexHullSetLoader, convex_collision_kind},
    model::{
        Material3dAsset, MeshAsset, MeshTopology, ModelAsset, SkeletonAsset,
        register_model_asset_loaders,
    },
};
use nara_core::{Affine3A, Mat3};
use nara_scene::{
    components::{Collider3dSource, MeshCollider3d, ModelScene3dSource, RigidBody3dSource},
    spatial::{ChildOf, GlobalTransform3d, Transform3d},
};

use crate::{
    Collider3d, CompoundCollider3d, RigidBody3d,
    simulation::{SpatialAncestors, composed_pose},
};

pub(super) fn register_asset_loaders(app: &mut App) -> Result<(), PluginError> {
    let Some(server) = app.world().get_resource::<AssetServer>() else {
        return Ok(());
    };
    let registry = server.loader_registry();
    let has_model_loaders = registry.contains::<ModelAsset>()
        || registry.contains::<MeshAsset>()
        || registry.contains::<SkeletonAsset>()
        || registry.contains::<Material3dAsset>();
    let hull = registry.contains::<ConvexHullSetAsset>();
    if !has_model_loaders {
        // Scene activation can preload the model and its linked products during app setup.
        register_model_asset_loaders(app)?;
    }
    if !hull {
        app.register_asset_loader(ConvexHullSetLoader)?;
    }
    Ok(())
}

#[derive(Component)]
pub(super) struct AuthoredBody(RigidBody3d);

type BodySources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static RigidBody3dSource>,
        Option<&'static AuthoredBody>,
    ),
    Or<(With<RigidBody3dSource>, With<AuthoredBody>)>,
>;

pub(super) fn hydrate_bodies(mut commands: Commands, sources: BodySources) {
    for (entity, source, authored) in &sources {
        let Some(source) = source else {
            commands
                .entity(entity)
                .try_remove::<(AuthoredBody, RigidBody3d)>();
            continue;
        };
        let body = match source.mode.as_str() {
            "static" => RigidBody3d::Static,
            "kinematic" => RigidBody3d::Kinematic,
            "dynamic" => RigidBody3d::Dynamic,
            _ => {
                commands
                    .entity(entity)
                    .try_remove::<(AuthoredBody, RigidBody3d)>();
                continue;
            }
        };
        if authored.is_none_or(|applied| applied.0 != body) {
            commands
                .entity(entity)
                .try_insert((body, AuthoredBody(body)));
        }
    }
}

#[derive(Component, PartialEq)]
pub(super) enum AuthoredCollider {
    Inline(Tick),
    Mesh(AssetSlotRevision),
    HullSet(AssetSlotRevision, Mat3),
    Model(ModelColliderStamp),
}

#[derive(PartialEq)]
pub(super) struct ModelColliderStamp {
    model: AssetSlotRevision,
    hulls: Vec<AssetSlotRevision>,
    residual: Mat3,
}

#[derive(QueryData)]
pub(super) struct ColliderInput {
    entity: Entity,
    source: Option<Ref<'static, Collider3dSource>>,
    model: Option<&'static ModelScene3dSource>,
    authored: Option<&'static AuthoredCollider>,
    local: &'static Transform3d,
    global: &'static GlobalTransform3d,
    parent: Option<&'static ChildOf>,
}

type ColliderSources<'w, 's> = Query<
    'w,
    's,
    ColliderInput,
    Or<(
        With<Collider3dSource>,
        With<ModelScene3dSource>,
        With<AuthoredCollider>,
    )>,
>;

impl ColliderInputItem<'_, '_> {
    fn residual(&self, ancestors: &SpatialAncestors, visited: &mut EntityHashSet) -> Option<Mat3> {
        let (rotation, _) =
            composed_pose(self.entity, self.local, self.parent, ancestors, visited).ok()?;
        Some(
            Mat3::from_quat(rotation.normalize().conjugate())
                * Mat3::from(self.global.affine().matrix3),
        )
    }
}

#[derive(SystemParam)]
pub(super) struct ColliderAssets<'w> {
    server: Option<ResMut<'w, AssetServer>>,
    states: Option<Res<'w, AssetStates>>,
    meshes: Option<Res<'w, Assets<MeshAsset>>>,
    hulls: Option<Res<'w, Assets<ConvexHullSetAsset>>>,
    models: Option<Res<'w, Assets<ModelAsset>>>,
}

pub(super) fn hydrate_colliders(
    mut commands: Commands,
    mut assets: ColliderAssets,
    sources: ColliderSources,
    ancestors: SpatialAncestors,
    mut visited: Local<EntityHashSet>,
) {
    for input in &sources {
        let mut entity = commands.entity(input.entity);
        if let Some(source) = &input.source {
            if let Some(reference) = source.convex_hull_product() {
                if let Some(residual) = input.residual(&ancestors, &mut visited) {
                    assets.hydrate_hull_set(entity, reference, residual, input.authored);
                }
            } else {
                assets.hydrate_source(entity, source, input.authored);
            }
            continue;
        }
        if let Some(model) = input.model.filter(|model| model.uses_convex_hull_set()) {
            let Some(residual) = input.residual(&ancestors, &mut visited) else {
                continue;
            };
            if let Some((collider, stamp)) =
                assets.model_collider(model.model, residual, input.authored)
            {
                replace(entity, collider, AuthoredCollider::Model(stamp));
            }
        } else if input.authored.is_some() {
            entity.try_remove::<(
                AuthoredCollider,
                Collider3d,
                MeshCollider3d,
                CompoundCollider3d,
            )>();
        }
    }
}

impl ColliderAssets<'_> {
    fn hydrate_source(
        &mut self,
        mut entity: EntityCommands<'_>,
        source: &Ref<'_, Collider3dSource>,
        authored: Option<&AuthoredCollider>,
    ) {
        if let Some((mode, reference)) = source.mesh_mode().zip(source.mesh) {
            let Some((mesh, revision)) = resident(
                self.server.as_deref_mut(),
                self.states.as_deref(),
                self.meshes.as_deref(),
                reference,
            ) else {
                return;
            };
            let stamp = AuthoredCollider::Mesh(revision);
            if source.is_changed() || authored != Some(&stamp) {
                replace(
                    entity,
                    MeshCollider3d {
                        mesh: Arc::new(mesh.clone()),
                        mode,
                    },
                    stamp,
                );
            }
        } else {
            let stamp = AuthoredCollider::Inline(source.last_changed());
            if !source.is_changed() && authored == Some(&stamp) {
                return;
            }
            if let Some(collider) = Collider3d::from_source(source) {
                replace(entity, collider, stamp);
            } else if authored.is_some() {
                entity.try_remove::<(
                    AuthoredCollider,
                    Collider3d,
                    MeshCollider3d,
                    CompoundCollider3d,
                )>();
            }
        }
    }

    fn hydrate_hull_set(
        &mut self,
        entity: EntityCommands<'_>,
        reference: AssetProductRef,
        residual: Mat3,
        authored: Option<&AuthoredCollider>,
    ) {
        let Some((set, revision)) = resident(
            self.server.as_deref_mut(),
            self.states.as_deref(),
            self.hulls.as_deref(),
            reference,
        ) else {
            return;
        };
        if let Some(AuthoredCollider::HullSet(previous_revision, previous_residual)) = authored
            && *previous_revision == revision
            && previous_residual.abs_diff_eq(residual, 1e-6)
        {
            return;
        }
        if let Ok(collider) =
            CompoundCollider3d::from_hull_sets([(set, Affine3A::from_mat3(residual))])
        {
            replace(
                entity,
                collider,
                AuthoredCollider::HullSet(revision, residual),
            );
        }
    }

    fn model_collider(
        &mut self,
        reference: AssetProductRef,
        residual: Mat3,
        authored: Option<&AuthoredCollider>,
    ) -> Option<(CompoundCollider3d, ModelColliderStamp)> {
        let server = self.server.as_deref_mut()?;
        let states = self.states.as_deref();
        let (model, model_revision) =
            resident(Some(server), states, self.models.as_deref(), reference)?;
        let mut sets = BTreeMap::new();
        for node in model.nodes() {
            let Some(reference) = node.convex_hull_product() else {
                continue;
            };
            // Only triangle meshes have decomposition products. Check the draw topology
            // when the cooked kind index reports no hull, so a missing triangle hull still
            // prevents a partial collider from replacing the authored compound.
            if matches!(
                server.validate_linked_product::<ConvexHullSetAsset>(
                    reference,
                    convex_collision_kind()
                ),
                Err(AssetError::UnknownRuntimeProductKind(_))
            ) && node.primitives.iter().all(|primitive| {
                resident(Some(server), states, self.meshes.as_deref(), primitive.mesh)
                    .is_some_and(|(mesh, _)| mesh.topology() != MeshTopology::TriangleList)
            }) {
                continue;
            }
            sets.entry(reference).or_insert_with(|| {
                resident(Some(server), states, self.hulls.as_deref(), reference)
            });
        }
        let hulls = sets
            .values()
            .map(|set| set.as_ref().map(|(_, revision)| revision.clone()))
            .collect::<Option<Vec<_>>>()?;
        if let Some(AuthoredCollider::Model(stamp)) = authored
            && stamp.model == model_revision
            && stamp.hulls == hulls
            && stamp.residual.abs_diff_eq(residual, 1e-6)
        {
            return None;
        }
        let frames = model_frames(model, Affine3A::from_mat3(residual));
        let parts = model
            .nodes()
            .iter()
            .zip(frames)
            .filter_map(|(node, frame)| {
                Some((sets.get(&node.convex_hull_product()?)?.as_ref()?.0, frame))
            });
        let collider = CompoundCollider3d::from_hull_sets(parts).ok()?;
        Some((
            collider,
            ModelColliderStamp {
                model: model_revision,
                hulls,
                residual,
            },
        ))
    }
}

fn model_frames(model: &ModelAsset, root: Affine3A) -> impl Iterator<Item = Affine3A> {
    let nodes = model.nodes();
    let mut frames = vec![None; nodes.len()];
    let mut path = Vec::new();
    for index in 0..nodes.len() {
        let mut next = Some(index);
        let mut frame = root;
        while let Some(node) = next {
            if let Some(known) = frames[node] {
                frame = known;
                break;
            }
            path.push(node);
            next = nodes[node].parent.map(|index| index as usize);
        }
        for node in path.drain(..).rev() {
            frame *= nodes[node].local_transform;
            frames[node] = Some(frame);
        }
    }
    frames
        .into_iter()
        .map(|frame| frame.expect("validated model hierarchy"))
}

fn resident<'a, T: Asset>(
    server: Option<&mut AssetServer>,
    states: Option<&AssetStates>,
    assets: Option<&'a Assets<T>>,
    reference: AssetProductRef,
) -> Option<(&'a T, AssetSlotRevision)> {
    let handle = server?
        .get_or_load_product(reference, assets, states)
        .ok()?;
    let assets = assets?;
    Some((assets.get(handle)?, assets.slot_revision(handle)))
}

fn replace(mut entity: EntityCommands<'_>, collider: impl Bundle, stamp: AuthoredCollider) {
    entity
        .try_remove::<(Collider3d, MeshCollider3d, CompoundCollider3d)>()
        .try_insert((collider, stamp));
}

impl Collider3d {
    /// Converts an authored local shape. Asset-backed shapes hydrate through the physics plugin.
    #[must_use]
    pub fn from_source(source: &Collider3dSource) -> Option<Self> {
        Some(match source.shape.as_str() {
            "cuboid" => Self::Cuboid {
                half_extents: source.half_extents,
            },
            "sphere" => Self::Sphere {
                radius: source.radius,
            },
            "capsule_y" => Self::CapsuleY {
                radius: source.radius,
                half_height: source.half_height,
            },
            "cylinder_y" => Self::CylinderY {
                radius: source.radius,
                half_height: source.half_height,
            },
            "convex_hull" => Self::ConvexHull {
                points: source.vertices.as_slice().into(),
            },
            "trimesh" => {
                let (indices, remainder) = source.indices.0.as_chunks::<3>();
                if !remainder.is_empty() {
                    return None;
                }
                Self::TriMesh {
                    vertices: source.vertices.as_slice().into(),
                    indices: indices.into(),
                }
            }
            "heightfield" => Self::Heightfield {
                rows: source.heightfield_rows as usize,
                columns: source.heightfield_columns as usize,
                heights: source.heights.0.as_slice().into(),
                scale: source.heightfield_scale,
            },
            _ => return None,
        })
    }
}
