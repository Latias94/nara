mod batch;
mod crossing;
mod motion;
pub(crate) use batch::*;
#[cfg(feature = "rollback")]
pub(crate) use crossing::valid_cursor;
pub use crossing::{ActiveOffMeshLink, OffMeshLinkSnapshot};
pub(crate) use crossing::{Binding, Resumed, traversal, validate};
pub(crate) use motion::*;

use crate::OffMeshLinkId;

/// World positions use the current local world basis. Local offsets follow the full hierarchy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavLinkAnchor<V> {
    World(V),
    EntityLocal { entity: nara_ecs::Entity, offset: V },
}

impl<V: Copy> NavLinkAnchor<V> {
    pub fn resolve(self, mut transform: impl FnMut(nara_ecs::Entity, V) -> Option<V>) -> Option<V> {
        match self {
            Self::World(p) => Some(p),
            Self::EntityLocal { entity, offset } => transform(entity, offset),
        }
    }
}

/// Linear spans use navigation steering. Other kinds are owned by a gameplay controller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NavTraversalKind {
    #[default]
    Linear,
    Jump,
    Ladder,
    MovingPlatform,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavTraversalRequest<V> {
    pub link: OffMeshLinkId,
    pub start: V,
    pub end: V,
    pub kind: NavTraversalKind,
    pub progress: f32,
}

/// Distance within which steering consumes a waypoint, including a link entry anchor.
pub(crate) const WAYPOINT_TOLERANCE: f64 = 0.0001;
