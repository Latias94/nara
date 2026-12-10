use std::sync::Arc;

use nara_core::Affine2;
use nara_ecs::{
    Entity, World,
    bevy_ecs::{entity_disabling::Disabled, query::Allow, world::EntityRef},
};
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

type RigFilter = Allow<Disabled>;

pub(crate) fn world_palette(
    world: &World,
) -> impl Fn(Entity, Affine2, &Mesh2dAsset) -> Option<SkinPalette> + '_ {
    let entities = world.try_query_filtered::<EntityRef, RigFilter>();
    let scenes = world.get_resource();
    move |owner, host, mesh| {
        palette(owner, host, mesh, scenes, |entity| {
            let entity = entities.as_ref()?.get_manual(world, entity).ok()?;
            Some((
                entity.get(),
                entity.get(),
                entity.get(),
                entity.get(),
                entity.get(),
            ))
        })
    }
}

#[cfg(any(
    feature = "picking-input",
    all(feature = "sprite-render", feature = "wgpu")
))]
#[derive(nara_ecs::SystemParam)]
pub(crate) struct SkinScene<'w, 's> {
    entities: nara_ecs::Query<'w, 's, RigComponents<'static>, RigFilter>,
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
    let mut palette = vec![Affine2::IDENTITY; joint_count];
    for &joint in mesh.required_joints() {
        let index = usize::from(joint);
        let (_, _, bone, pose, _) = resolve(joints[index], root.4)?;
        let pose = pose?.affine().as_daffine2();
        let inverse_bind = bone?.inverse_bind().as_daffine2();
        let transform = (mesh_from_world * pose * inverse_bind).as_affine2();
        if !transform.is_finite() {
            return None;
        }
        palette[index] = transform;
    }
    Some(palette.into())
}
