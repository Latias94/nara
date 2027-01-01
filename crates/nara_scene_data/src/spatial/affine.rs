use super::{DAffine3, GlobalTransform, SpatialAffineOverride, Transform, hierarchy_into};
use nara_core::Affine3A;
use nara_ecs::{Entity, World};

enum LocalPose<'a> {
    Trs(&'a Transform),
    Exact(&'a SpatialAffineOverride),
}

impl<'a> LocalPose<'a> {
    fn new(local: Option<&'a Transform>, exact: Option<&'a SpatialAffineOverride>) -> Option<Self> {
        let local = local?;
        Some(exact.map_or(Self::Trs(local), Self::Exact))
    }

    fn propagate(self, parent: Affine3A) -> Affine3A {
        match self {
            Self::Trs(local) => parent * local.affine(),
            Self::Exact(exact) => (parent.as_daffine3() * exact.0).as_affine3a(),
        }
    }
}

pub(super) fn compose(
    parent: Affine3A,
    local: Option<&Transform>,
    exact: Option<&SpatialAffineOverride>,
) -> Affine3A {
    LocalPose::new(local, exact).map_or(parent, |pose| pose.propagate(parent))
}

// Both consumers walk the same validated leaf-to-root path. Only the rounding
// boundary differs between published globals and solver calculations.
fn resolve<T: Copy>(
    world: &World,
    path: &[Entity],
    identity: T,
    mut step: impl FnMut(T, LocalPose<'_>, &[Entity]) -> T,
) -> Option<T> {
    let mut pose = None;
    for (index, &node) in path.iter().enumerate().rev() {
        if let Some(local) = LocalPose::new(world.get(node), world.get(node)) {
            pose = Some(step(pose.unwrap_or(identity), local, &path[index + 1..]));
        }
    }
    pose
}

/// Reproduces propagation on a path from hierarchy_into. None means no local pose.
pub fn affine_in_path(world: &World, path: &[Entity]) -> Option<Affine3A> {
    resolve(world, path, Affine3A::IDENTITY, |parent, local, _| {
        local.propagate(parent)
    })
}

/// Composes a TRS without rounding the rotation basis to single precision.
#[must_use]
pub fn double_trs(local: Transform) -> DAffine3 {
    DAffine3::from_scale_rotation_translation(
        local.scale.as_dvec3(),
        local.orientation().as_dquat().normalize(),
        local.translation.as_dvec3(),
    )
}

/// Solver pose on a previously validated path from hierarchy_into.
pub fn daffine_in_path(world: &World, path: &[Entity]) -> DAffine3 {
    let published = |node: &Entity| {
        world
            .get::<GlobalTransform>(*node)
            .map(|g| g.affine().as_daffine3())
    };
    resolve(
        world,
        path,
        DAffine3::IDENTITY,
        |parent, local, ancestors| match local {
            LocalPose::Trs(local) => parent * double_trs(*local),
            // Attachment offsets are authored relative to the published parent.
            LocalPose::Exact(exact) => {
                ancestors.iter().find_map(published).unwrap_or(parent) * exact.0
            }
        },
    )
    .or_else(|| path.first().and_then(published))
    .unwrap_or(DAffine3::IDENTITY)
}

/// Rejects cycles, missing ancestors and non-finite results.
pub fn resolve_world_daffine(
    world: &World,
    entity: Entity,
    scratch: &mut Vec<Entity>,
) -> Option<DAffine3> {
    if !hierarchy_into(world, entity, scratch) {
        return None;
    }
    let affine = daffine_in_path(world, scratch);
    affine.is_finite().then_some(affine)
}
