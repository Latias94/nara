use std::sync::Arc;

use nara_core::Affine2;
use nara_ecs::{
    Entity, World,
    bevy_ecs::{entity_disabling::Disabled, query::Allow, world::EntityRef},
};
use nara_scene::{SceneManager, SceneMember, spatial::GlobalTransform};

use super::{Bone2d, Mesh2dAsset, MeshSkin2d, Skeleton2d, SkeletonEntity2d};

pub type SkinPalette = Arc<[Affine2]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SkinError {
    #[error("weighted mesh requires MeshSkin2d")]
    MissingSkin,
    #[error("the skin's Skeleton2d is missing or could not be resolved")]
    MissingSkeleton,
    #[error("Skeleton2d joint {0} is missing or could not be resolved")]
    MissingJoint(u16),
    #[error("joint {0} requires Bone2d and GlobalTransform")]
    MissingBone(u16),
    #[error("joint {0} produces a non-finite skin transform")]
    InvalidBoneTransform(u16),
    #[error("the mesh transform must be finite and invertible")]
    InvalidMeshTransform,
}

type RigComponents<'a> = (
    Option<&'a MeshSkin2d>,
    Option<&'a Skeleton2d>,
    Option<&'a Bone2d>,
    Option<&'a GlobalTransform>,
    Option<&'a SceneMember>,
);

type RigFilter = Allow<Disabled>;

pub fn world_palette(
    world: &World,
) -> impl Fn(Entity, Affine2, &Mesh2dAsset) -> Option<SkinPalette> + '_ {
    let entities = world.try_query_filtered::<EntityRef, RigFilter>();
    let scenes = world.get_resource();
    move |owner, host, mesh| {
        let mut scratch = Vec::new();
        palette_into(
            owner,
            host,
            mesh,
            scenes,
            |entity| {
                let entity = entities.as_ref()?.get_manual(world, entity).ok()?;
                Some((
                    entity.get(),
                    entity.get(),
                    entity.get(),
                    entity.get(),
                    entity.get(),
                ))
            },
            &mut scratch,
        )
        .ok()
    }
}

#[derive(nara_ecs::SystemParam)]
pub struct SkinScene<'w, 's> {
    entities: nara_ecs::Query<'w, 's, RigComponents<'static>, RigFilter>,
    scenes: Option<nara_ecs::Res<'w, SceneManager>>,
}

impl SkinScene<'_, '_> {
    pub fn palette(
        &self,
        owner: Entity,
        host: Affine2,
        mesh: &Mesh2dAsset,
    ) -> Result<SkinPalette, SkinError> {
        let mut scratch = Vec::new();
        self.palette_into(owner, host, mesh, &mut scratch)
    }

    pub(crate) fn palette_into(
        &self,
        owner: Entity,
        host: Affine2,
        mesh: &Mesh2dAsset,
        scratch: &mut Vec<Affine2>,
    ) -> Result<SkinPalette, SkinError> {
        palette_into(
            owner,
            host,
            mesh,
            self.scenes.as_deref(),
            |entity| self.entities.get(entity).ok(),
            scratch,
        )
    }
}

fn palette_into<'w>(
    owner: Entity,
    host: Affine2,
    mesh: &Mesh2dAsset,
    scenes: Option<&SceneManager>,
    entity: impl Fn(Entity) -> Option<RigComponents<'w>>,
    scratch: &mut Vec<Affine2>,
) -> Result<SkinPalette, SkinError> {
    let host = host.as_daffine2();
    if !host.is_finite() || host.matrix2.determinant() == 0.0 {
        return Err(SkinError::InvalidMeshTransform);
    }
    let resolve = |reference: SkeletonEntity2d, member: Option<&SceneMember>| {
        if let Some(live) = reference.live {
            return entity(live);
        }
        let member = member?;
        let id = *scenes?.entities(member.0)?.get(&reference.scene?)?;
        entity(id).filter(|target| target.4 == Some(member))
    };
    let owner = entity(owner).ok_or(SkinError::MissingSkin)?;
    let skin = owner.0.ok_or(SkinError::MissingSkin)?;
    let root = match skin.skeleton {
        Some(reference) => resolve(reference, owner.4).ok_or(SkinError::MissingSkeleton)?,
        None => owner,
    };
    let rig = root.1.ok_or(SkinError::MissingSkeleton)?;
    let joint_count = mesh.required_joint_count();
    let mesh_from_world = host.inverse();
    scratch.clear();
    scratch.resize(joint_count, Affine2::IDENTITY);
    for &joint in mesh.required_joints() {
        let index = usize::from(joint);
        let (_, _, bone, pose, _) = rig
            .joints
            .get(index)
            .and_then(|&reference| resolve(reference, root.4))
            .ok_or(SkinError::MissingJoint(joint))?;
        let (bone, pose) = bone.zip(pose).ok_or(SkinError::MissingBone(joint))?;
        let pose = crate::finite_xy_affine(pose).ok_or(SkinError::InvalidBoneTransform(joint))?;
        let transform =
            (mesh_from_world * pose.as_daffine2() * bone.inverse_bind().as_daffine2()).as_affine2();
        if !transform.is_finite() {
            return Err(SkinError::InvalidBoneTransform(joint));
        }
        scratch[index] = transform;
    }
    Ok(Arc::from(scratch.as_slice()))
}
