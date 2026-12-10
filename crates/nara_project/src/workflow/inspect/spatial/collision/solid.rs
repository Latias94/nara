use std::collections::BTreeMap;

use nara_asset::model::{MeshTopology, ModelAsset};
use nara_core::{Affine3A, EntityUuid, Mat3, Quat};
use nara_physics3d::{
    Collider3d, CompoundCollider3d, GravityScale3d, PhysicsPose3d,
    stateless::{compound_collider, mesh_collider, rapier::prelude::Collider, shape_collider},
};
use nara_reflect::Schema;
use nara_scene::{
    authoring::SceneEntity,
    components::{
        Collider3dSource, MeshCollider3d, ModelScene3dSource, RigidBody3dSource, Sensor3d,
    },
    spatial::Transform3d,
};

use super::{
    Geometry, GeometryProblem, MeshSources, Motion, SpatialScene, has, typed, world_frames,
};
use crate::workflow::diagnostics::Diagnostic;

#[derive(Clone, Copy)]
pub(in super::super) struct World3d {
    pub(in super::super) affine: Affine3A,
    rotation: Quat,
}

impl World3d {
    const IDENTITY: Self = Self {
        affine: Affine3A::IDENTITY,
        rotation: Quat::IDENTITY,
    };

    fn compose(self, local: Transform3d) -> Option<Self> {
        let affine = self.affine * local.affine();
        affine.is_finite().then(|| Self {
            affine,
            rotation: self.rotation * local.orientation(),
        })
    }

    fn residual(self) -> Affine3A {
        Affine3A::from_mat3(
            Mat3::from_quat(self.rotation.normalize().conjugate())
                * Mat3::from(self.affine.matrix3),
        )
    }
}

pub(in super::super) fn frames_3d(scene: &SpatialScene) -> BTreeMap<EntityUuid, Option<World3d>> {
    world_frames(scene, World3d::IDENTITY, |parent, row| {
        match row.local_transform_3d {
            Some(local) => parent.compose(local),
            None if row
                .component_types
                .iter()
                .any(|id| id == Transform3d::COMPONENT_ID) =>
            {
                None
            }
            None => Some(parent),
        }
    })
}

pub(in super::super) fn model_frames(model: &ModelAsset, frame: World3d) -> Option<Vec<World3d>> {
    let nodes = model.nodes();
    let mut frames = vec![None; nodes.len()];
    let mut chain = Vec::new();
    for index in 0..nodes.len() {
        let mut next = Some(index);
        let mut parent = frame;
        while let Some(index) = next {
            if let Some(known) = frames[index] {
                parent = known;
                break;
            }
            chain.push(index);
            next = nodes[index].parent.map(|index| index as usize);
        }
        for index in chain.drain(..).rev() {
            parent = parent.compose(Transform3d::try_from_affine(nodes[index].local_transform)?)?;
            frames[index] = Some(parent);
        }
    }
    frames.into_iter().collect()
}

pub(in super::super) fn has_3d_geometry(row: &SceneEntity) -> bool {
    has::<Collider3dSource>(row) || has::<RigidBody3dSource>(row) || has::<ModelScene3dSource>(row)
}

pub(in super::super) fn gather_3d(
    scene: &SpatialScene,
    meshes: &mut MeshSources<'_>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Geometry<Collider> {
    let frames = frames_3d(scene);
    let mut result = Geometry::new(
        scene,
        &[
            Transform3d::COMPONENT_ID,
            Collider3dSource::COMPONENT_ID,
            ModelScene3dSource::COMPONENT_ID,
            RigidBody3dSource::COMPONENT_ID,
            GravityScale3d::COMPONENT_ID,
            Sensor3d::COMPONENT_ID,
        ],
    );
    for row in &scene.document().entities {
        let frame = frames.get(&row.id).copied().flatten();
        let mut compound_model = None;
        match typed::<ModelScene3dSource>(row) {
            Ok(Some(model)) if model.uses_convex_hull_set() => compound_model = Some(model),
            Ok(Some(model)) => result.generated(
                scene,
                diagnostics,
                row.id,
                model_colliders(meshes, &model, frame),
            ),
            Ok(None) => {}
            Err(problem) => result.generated(scene, diagnostics, row.id, Err(problem)),
        }
        if !(has::<Collider3dSource>(row)
            || has::<RigidBody3dSource>(row)
            || compound_model.is_some())
        {
            continue;
        }
        match typed::<Sensor3d>(row) {
            Ok(Some(_)) => continue,
            Ok(None) => {}
            Err(problem) => {
                result.missing_motion(scene, diagnostics, row.id, problem);
                continue;
            }
        }
        let motion = match motion(row) {
            Ok(motion) => motion,
            Err(problem) => {
                result.missing_motion(scene, diagnostics, row.id, problem);
                continue;
            }
        };
        match typed::<Collider3dSource>(row) {
            Ok(Some(source)) => result.record(
                scene,
                diagnostics,
                row.id,
                motion,
                build_collider(meshes, &source, frame, motion),
            ),
            Ok(None) if let Some(source) = compound_model => result.record(
                scene,
                diagnostics,
                row.id,
                motion,
                model_compound(meshes, &source, frame),
            ),
            Ok(None) if matches!(motion, Motion::Static) => {}
            Ok(None) => result.problem(
                scene,
                diagnostics,
                row.id,
                motion,
                GeometryProblem::unavailable::<Collider3dSource>(
                    "Moving body has no authored 3D collider.",
                ),
            ),
            Err(problem) => result.problem(scene, diagnostics, row.id, motion, problem),
        }
    }
    result
}

fn motion(row: &SceneEntity) -> Result<Motion, GeometryProblem> {
    let source = typed::<RigidBody3dSource>(row)?.unwrap_or_default();
    Ok(match source.mode.as_str() {
        "static" => Motion::Static,
        "kinematic" => Motion::Kinematic,
        "dynamic" => {
            if row.parent.is_some() {
                return Err(GeometryProblem::invalid::<RigidBody3dSource>(
                    "A dynamic 3D body must be a scene root.",
                ));
            }
            let gravity = typed::<GravityScale3d>(row)?.unwrap_or_default().0;
            Motion::Dynamic { gravity }
        }
        _ => {
            return Err(GeometryProblem::invalid::<RigidBody3dSource>(
                "Unknown 3D body mode.",
            ));
        }
    })
}

fn build_collider(
    meshes: &mut MeshSources<'_>,
    source: &Collider3dSource,
    frame: Option<World3d>,
    motion: Motion,
) -> Result<Collider, GeometryProblem> {
    source
        .validate()
        .map_err(GeometryProblem::invalid::<Collider3dSource>)?;
    let frame = frame.ok_or_else(|| {
        GeometryProblem::invalid::<Transform3d>("Cannot resolve the collider's world pose.")
    })?;
    let pose = PhysicsPose3d::new(frame.affine.translation.into(), frame.rotation);
    if let Some(reference) = source.convex_hull_product() {
        let set = meshes
            .hull_set(reference)
            .map_err(GeometryProblem::mesh_source::<Collider3dSource>)?;
        let shape = CompoundCollider3d::from_hull_sets([(set.as_ref(), frame.residual())])
            .map_err(GeometryProblem::invalid::<Collider3dSource>)?;
        return compound_collider(&shape, pose)
            .map_err(GeometryProblem::invalid::<Collider3dSource>);
    }
    if let Some((mode, reference)) = source.mesh_mode().zip(source.mesh) {
        if matches!(motion, Motion::Dynamic { .. }) {
            return Err(GeometryProblem::invalid::<Collider3dSource>(
                "A mesh collider requires a static or kinematic body.",
            ));
        }
        let mesh = meshes
            .mesh(reference)
            .map_err(GeometryProblem::mesh_source::<Collider3dSource>)?;
        return mesh_collider(&MeshCollider3d { mesh, mode }, frame.affine, frame.rotation)
            .map_err(GeometryProblem::invalid::<Collider3dSource>);
    }
    let shape = Collider3d::from_source(source).ok_or_else(|| {
        GeometryProblem::invalid::<Collider3dSource>("Cannot build the authored local shape.")
    })?;
    let collider =
        shape_collider(&shape, pose).map_err(GeometryProblem::invalid::<Collider3dSource>)?;
    if matches!(motion, Motion::Dynamic { .. }) && !collider.shape().is_convex() {
        return Err(GeometryProblem::invalid::<Collider3dSource>(
            "A dynamic collider must have a convex shape.",
        ));
    }
    Ok(collider)
}

fn model_compound(
    meshes: &mut MeshSources<'_>,
    source: &ModelScene3dSource,
    frame: Option<World3d>,
) -> Result<Collider, GeometryProblem> {
    let frame = frame.ok_or_else(|| {
        GeometryProblem::invalid::<ModelScene3dSource>(
            "Cannot resolve the model collision transforms.",
        )
    })?;
    let model = meshes
        .model(source.model)
        .map_err(GeometryProblem::mesh_source::<ModelScene3dSource>)?;
    let pose = PhysicsPose3d::new(frame.affine.translation.into(), frame.rotation);
    let frames = model_frames(
        &model,
        World3d {
            affine: frame.residual(),
            ..World3d::IDENTITY
        },
    )
    .ok_or_else(|| {
        GeometryProblem::invalid::<ModelScene3dSource>(
            "Cannot resolve the model collision transforms.",
        )
    })?;
    let mut parts = Vec::new();
    for (node, frame) in model.nodes().iter().zip(frames) {
        let Some(reference) = node.convex_hull_product() else {
            continue;
        };
        match meshes.hull_set(reference) {
            Ok(set) => parts.push((set, frame.affine)),
            Err(_)
                if node.primitives.iter().all(|primitive| {
                    meshes
                        .mesh(primitive.mesh)
                        .is_ok_and(|mesh| mesh.topology() != MeshTopology::TriangleList)
                }) => {}
            Err(error) => return Err(GeometryProblem::mesh_source::<ModelScene3dSource>(error)),
        }
    }
    let shape =
        CompoundCollider3d::from_hull_sets(parts.iter().map(|(set, frame)| (set.as_ref(), *frame)))
            .map_err(GeometryProblem::invalid::<ModelScene3dSource>)?;
    compound_collider(&shape, pose).map_err(GeometryProblem::invalid::<ModelScene3dSource>)
}

fn model_colliders(
    meshes: &mut MeshSources<'_>,
    source: &ModelScene3dSource,
    frame: Option<World3d>,
) -> Result<Vec<Collider>, GeometryProblem> {
    let Some(mode) = source
        .collider_mode()
        .map_err(GeometryProblem::invalid::<ModelScene3dSource>)?
    else {
        return Ok(Vec::new());
    };
    let model = meshes
        .model(source.model)
        .map_err(GeometryProblem::mesh_source::<ModelScene3dSource>)?;
    let frames = frame
        .and_then(|frame| model_frames(&model, frame))
        .ok_or_else(|| {
            GeometryProblem::invalid::<ModelScene3dSource>(
                "Cannot resolve the model collision transforms.",
            )
        })?;
    model
        .nodes()
        .iter()
        .zip(frames)
        .flat_map(|(node, frame)| {
            node.primitives
                .iter()
                .map(move |primitive| (primitive.mesh, frame))
        })
        .map(|(reference, frame)| {
            let mesh = meshes
                .mesh(reference)
                .map_err(GeometryProblem::mesh_source::<ModelScene3dSource>)?;
            mesh_collider(&MeshCollider3d { mesh, mode }, frame.affine, frame.rotation)
                .map_err(GeometryProblem::invalid::<ModelScene3dSource>)
        })
        .collect()
}
