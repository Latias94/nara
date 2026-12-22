use nara_core::Affine3A;
use nara_ecs::{Entity, Resource, bevy_ecs::entity::EntityHashMap};
use nara_scene::spatial::GlobalTransform;

/// A renderer-owned view producer that cannot serve as a gameplay observer.
#[derive(nara_ecs::Component, Debug, Clone, Copy)]
pub struct InternalViewProducer;

/// Unshaken presentation poses of directed cameras and their descendants.
/// Simulation and physics continue to use canonical spatial transforms.
#[derive(Default, Resource)]
pub struct CameraPresentationPoses {
    directors: EntityHashMap<Affine3A>,
    poses: EntityHashMap<Affine3A>,
}

impl CameraPresentationPoses {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.poses.is_empty()
    }

    pub fn clear_directors(&mut self) {
        self.directors.clear();
    }

    pub fn insert_director(&mut self, entity: Entity, pose: Affine3A) {
        if pose.is_finite() {
            self.directors.insert(entity, pose);
        }
    }

    pub fn director_entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.directors.keys().copied()
    }

    #[must_use]
    pub fn get_director(&self, entity: Entity) -> Option<Affine3A> {
        self.directors.get(&entity).copied()
    }

    pub fn clear_poses(&mut self) {
        self.poses.clear();
    }

    pub fn insert_pose(&mut self, entity: Entity, pose: Affine3A) {
        if pose.is_finite() {
            self.poses.insert(entity, pose);
        }
    }

    #[must_use]
    pub fn contains_pose(&self, entity: Entity) -> bool {
        self.poses.contains_key(&entity)
    }

    #[must_use]
    pub fn get(&self, entity: Entity) -> Option<Affine3A> {
        self.poses.get(&entity).copied()
    }

    #[must_use]
    pub fn resolve(&self, entity: Entity, canonical: &GlobalTransform) -> Affine3A {
        self.get(entity).unwrap_or_else(|| canonical.affine())
    }
}
