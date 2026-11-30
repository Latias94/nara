use std::sync::Arc;

use bevy_ecs::{
    change_detection::{DetectChanges, Ref},
    prelude::{Commands, Component, Entity, Or, Query, Res, ResMut, With},
};
use nara_asset::{
    AssetServer, AssetSlotRevision, AssetStates, Assets, LoadState, model::MeshAsset,
};
use nara_scene::components::{Collider3dSource, MeshCollider3d, RigidBody3dSource};

use crate::{Collider3d, RigidBody3d};

#[derive(Component)]
pub(super) struct AuthoredBody;

type BodySources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, RigidBody3dSource>>,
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
        if authored.is_some() && !source.is_changed() {
            continue;
        }
        let body = match source.mode.as_str() {
            "static" => RigidBody3d::Static,
            "kinematic" => RigidBody3d::Kinematic,
            "dynamic" => RigidBody3d::Dynamic,
            _ => continue,
        };
        commands.entity(entity).try_insert((body, AuthoredBody));
    }
}

#[derive(Component)]
pub(super) struct AuthoredCollider(Option<AssetSlotRevision>);

type ColliderSources<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<Ref<'static, Collider3dSource>>,
        Option<&'static AuthoredCollider>,
    ),
    Or<(With<Collider3dSource>, With<AuthoredCollider>)>,
>;

pub(super) fn hydrate_colliders(
    mut commands: Commands,
    mut server: Option<ResMut<AssetServer>>,
    states: Option<Res<AssetStates>>,
    meshes: Option<Res<Assets<MeshAsset>>>,
    sources: ColliderSources,
) {
    for (entity, source, authored) in &sources {
        let Some(source) = source else {
            commands
                .entity(entity)
                .try_remove::<(AuthoredCollider, Collider3d, MeshCollider3d)>();
            continue;
        };
        if let Some(mode) = source.mesh_mode() {
            let (Some(reference), Some(server)) = (source.mesh, server.as_deref_mut()) else {
                continue;
            };
            let handle = server.get_product_handle::<MeshAsset>(reference);
            if let Some((meshes, handle, mesh)) = meshes
                .as_deref()
                .zip(handle)
                .and_then(|(meshes, handle)| meshes.get(handle).map(|mesh| (meshes, handle, mesh)))
            {
                let revision = meshes.slot_revision(handle);
                if source.is_changed()
                    || authored.and_then(|stamp| stamp.0.as_ref()) != Some(&revision)
                {
                    commands
                        .entity(entity)
                        .try_remove::<Collider3d>()
                        .try_insert((
                            MeshCollider3d {
                                mesh: Arc::new(mesh.clone()),
                                mode,
                            },
                            AuthoredCollider(Some(revision)),
                        ));
                }
            } else if handle.is_none_or(|handle| {
                states
                    .as_deref()
                    .and_then(|states| states.state(handle.id()))
                    .is_none_or(|state| matches!(state.load_state(), LoadState::Removed))
            }) {
                let _ = server.load_product::<MeshAsset>(reference);
            }
        } else if (source.is_changed() || authored.is_none())
            && let Some(collider) = primitive(&source)
        {
            commands
                .entity(entity)
                .try_remove::<MeshCollider3d>()
                .try_insert((collider, AuthoredCollider(None)));
        }
    }
}

fn primitive(source: &Collider3dSource) -> Option<Collider3d> {
    Some(match source.shape.as_str() {
        "cuboid" => Collider3d::Cuboid {
            half_extents: source.half_extents,
        },
        "sphere" => Collider3d::Sphere {
            radius: source.radius,
        },
        "capsule_y" => Collider3d::CapsuleY {
            radius: source.radius,
            half_height: source.half_height,
        },
        "cylinder_y" => Collider3d::CylinderY {
            radius: source.radius,
            half_height: source.half_height,
        },
        "convex_hull" => Collider3d::ConvexHull {
            points: source.vertices.as_slice().into(),
        },
        "trimesh" => {
            let (indices, remainder) = source.indices.0.as_chunks::<3>();
            if !remainder.is_empty() {
                return None;
            }
            Collider3d::TriMesh {
                vertices: source.vertices.as_slice().into(),
                indices: indices.into(),
            }
        }
        "heightfield" => Collider3d::Heightfield {
            rows: source.heightfield_rows as usize,
            columns: source.heightfield_columns as usize,
            heights: source.heights.0.as_slice().into(),
            scale: source.heightfield_scale,
        },
        _ => return None,
    })
}
