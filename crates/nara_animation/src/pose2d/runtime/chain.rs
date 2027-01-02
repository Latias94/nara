use super::*;
use nara_scene::spatial::{SpatialAffineOverride, local_affine};

/// One rotating joint plus any fixed relays before the next joint. Factoring
/// rotation out preserves arbitrary authored offsets and reflection signs.
pub(super) struct Link {
    pub entity: Entity,
    pub angle: f32,
    pub axis: Vec2,
    basis: Affine2,
}

// atan2 preserves the tiny angular increments of a settling spring.
pub(super) fn turn(from: Vec2, to: Vec2) -> f32 {
    from.perp_dot(to).atan2(from.dot(to))
}

impl Link {
    pub fn advance(&self, parent: Affine2, angle: f32) -> Affine2 {
        parent * Affine2::from_angle(angle) * self.basis
    }
    pub fn vector(&self, parent: Affine2, angle: f32) -> Vec2 {
        parent.transform_vector2(Vec2::from_angle(angle).rotate(self.axis))
    }
    pub fn aim(&self, parent: Affine2, direction: Vec2) -> f32 {
        turn(self.axis, parent.inverse().transform_vector2(direction))
    }
}

#[derive(Default)]
pub(super) struct Chain {
    pub parent: Affine2,
    pub links: Vec<Link>,
    pub path: Vec<Entity>,
    pub joints: Vec<Entity>,
}

fn local(world: &World, entity: Entity) -> Affine2 {
    let Some(a) = local_affine(world, entity) else {
        return Affine2::IDENTITY;
    };
    Affine2::from_cols(
        a.matrix3.x_axis.truncate(),
        a.matrix3.y_axis.truncate(),
        a.translation.truncate(),
    )
}

fn compose(world: &World, path: &[Entity]) -> Affine2 {
    path.iter()
        .fold(Affine2::IDENTITY, |a, &e| a * local(world, e))
}

pub(super) fn current_into(
    world: &World,
    entity: Entity,
    path: &mut Vec<Entity>,
) -> Option<Affine2> {
    world.get::<Transform>(entity)?;
    if !hierarchy_into(world, entity, path) {
        return None;
    }
    path.reverse();
    let a = compose(world, path);
    a.is_finite().then_some(a)
}

pub(super) fn current(world: &World, entity: Entity) -> Option<Affine2> {
    let mut path = Vec::new();
    current_into(world, entity, &mut path)
}

pub(super) const MAX_JOINTS: usize = 64;

impl Chain {
    pub fn resolve_into(
        &mut self,
        world: &World,
        owner: Entity,
        refs: &[PoseEntity2d],
        tail: f32,
    ) -> Option<()> {
        if !(1..=MAX_JOINTS).contains(&refs.len())
            || !tail.is_finite()
            || (tail <= 0. && refs.len() < 2)
        {
            return None;
        }
        let joints = &mut self.joints;
        joints.clear();
        for joint in refs {
            joints.push(joint.resolve(world, owner)?);
        }
        let path = &mut self.path;
        if !hierarchy_into(world, *joints.last()?, path) {
            return None;
        }
        path.reverse();
        let mut indices = [0; MAX_JOINTS];
        let mut start = 0;
        for (i, &entity) in joints.iter().enumerate() {
            let index = start + path[start..].iter().position(|&e| e == entity)?;
            let t = world.get::<Transform>(entity)?;
            if world.get::<Disabled>(entity).is_some()
                || !t.rotation.is_finite()
                || !t.xy().is_finite()
                || !t.scale.is_finite()
            {
                return None;
            }
            indices[i] = index;
            start = index + 1;
        }
        let mut parent = compose(world, &path[..indices[0]]);
        parent.translation = parent.transform_point2(world.get::<Transform>(joints[0])?.xy());
        if !parent.is_finite() || parent.matrix2.determinant() == 0. {
            return None;
        }
        let indices = &indices[..joints.len()];
        let links = &mut self.links;
        links.clear();
        for (i, &entity) in joints.iter().enumerate() {
            let mut basis = Affine2::from_scale(world.get::<Transform>(entity)?.scale.truncate());
            let offset = if let Some(&next) = indices.get(i + 1) {
                basis *= compose(world, &path[indices[i] + 1..next]);
                local(world, joints[i + 1]).translation
            } else if tail > 0. {
                Vec2::X * tail
            } else {
                break;
            };
            let axis = basis.transform_point2(offset);
            basis.translation = Vec2::ZERO;
            if world.get::<SpatialAffineOverride>(entity).is_some()
                || !basis.is_finite()
                || basis.matrix2.determinant() == 0.
                || axis.try_normalize().is_none()
            {
                return None;
            }
            links.push(Link {
                entity,
                angle: world.get::<Transform>(entity)?.z_angle(),
                axis,
                basis,
            });
        }
        self.parent = parent;
        Some(())
    }

    pub fn target_into(
        &self,
        world: &World,
        owner: Entity,
        target: IkTarget2d,
        path: &mut Vec<Entity>,
    ) -> Option<Vec2> {
        let point = match target {
            IkTarget2d::WorldPosition(p) => p,
            IkTarget2d::Entity(r) => {
                current_into(world, r.resolve(world, owner)?, path)?.translation
            }
        };
        let relative = self
            .parent
            .inverse()
            .transform_vector2(point - self.parent.translation);
        relative.length().is_finite().then_some(relative)
    }
}
