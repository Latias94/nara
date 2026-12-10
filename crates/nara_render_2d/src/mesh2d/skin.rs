use std::sync::Arc;

use nara_core::Affine2;
use nara_ecs::{Entity, World};
use nara_scene::{SceneManager, SceneMember, spatial::GlobalTransform2d};

use super::{Bone2d, Mesh2dAsset, MeshSkin2d, Skeleton2d, SkeletonEntity2d};

pub(crate) type SkinPalette = Arc<[Affine2]>;

type RigComponents<'a> = (
    Option<&'a MeshSkin2d>,
    Option<&'a Skeleton2d>,
    Option<&'a Bone2d>,
    Option<&'a GlobalTransform2d>,
    Option<&'a SceneMember>,
);

pub(crate) fn world_palette(
    world: &World,
    owner: Entity,
    host: Affine2,
    mesh: &Mesh2dAsset,
) -> Option<SkinPalette> {
    palette(owner, host, mesh, world.get_resource(), |entity| {
        let entity = world.get_entity(entity).ok()?;
        Some((
            entity.get(),
            entity.get(),
            entity.get(),
            entity.get(),
            entity.get(),
        ))
    })
}

#[cfg(any(
    feature = "picking-input",
    all(feature = "sprite-render", feature = "wgpu")
))]
#[derive(nara_ecs::SystemParam)]
pub(crate) struct SkinScene<'w, 's> {
    entities: nara_ecs::Query<
        'w,
        's,
        RigComponents<'static>,
        nara_ecs::bevy_ecs::query::Allow<nara_ecs::bevy_ecs::entity_disabling::Disabled>,
    >,
    scenes: Option<nara_ecs::Res<'w, SceneManager>>,
}

#[cfg(any(
    feature = "picking-input",
    all(feature = "sprite-render", feature = "wgpu")
))]
impl SkinScene<'_, '_> {
    pub(crate) fn palette(
        &self,
        owner: Entity,
        host: Affine2,
        mesh: &Mesh2dAsset,
    ) -> Option<SkinPalette> {
        palette(owner, host, mesh, self.scenes.as_deref(), |entity| {
            self.entities.get(entity).ok()
        })
    }
}

fn palette<'w>(
    owner: Entity,
    host: Affine2,
    mesh: &Mesh2dAsset,
    scenes: Option<&SceneManager>,
    entity: impl Fn(Entity) -> Option<RigComponents<'w>>,
) -> Option<SkinPalette> {
    let resolve = |reference: SkeletonEntity2d, member: Option<&SceneMember>| {
        if let Some(live) = reference.live {
            return entity(live);
        }
        let member = member?;
        let id = *scenes?.entities(member.0)?.get(&reference.scene?)?;
        entity(id).filter(|target| target.4 == Some(member))
    };
    let owner = entity(owner)?;
    let root = match owner.0?.skeleton {
        Some(reference) => resolve(reference, owner.4)?,
        None => owner,
    };
    let rig = root.1?;
    let joint_count = mesh.required_joint_count();
    let joints = rig.joints.get(..joint_count)?;
    let host = host.as_daffine2();
    if !host.is_finite() || host.matrix2.determinant() == 0.0 {
        return None;
    }
    let mesh_from_world = host.inverse();
    joints
        .iter()
        .map(|&reference| {
            let (_, _, bone, pose, _) = resolve(reference, root.4)?;
            let pose = pose?.affine().as_daffine2();
            let inverse_bind = bone?.inverse_bind().as_daffine2();
            let transform = (mesh_from_world * pose * inverse_bind).as_affine2();
            transform.is_finite().then_some(transform)
        })
        .collect()
}
