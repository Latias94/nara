//! Anchor sampling and publication state shared by both query types.
use super::{NavLinkAnchor, NavTraversalKind, OffMeshLinkId};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LinkMotion<V> {
    pub anchors: Option<[NavLinkAnchor<V>; 2]>,
    pub last: Option<[V; 2]>,
    // Occupancy survives failed samples and anchor rebinding. Only a published
    // placement can release a previously reserved dock.
    pub published: Option<[V; 2]>,
    pub kind_overridden: bool,
    pub kind: NavTraversalKind,
    pub revision: u64,
    pub ready: bool,
}

impl<V> Default for LinkMotion<V> {
    fn default() -> Self {
        Self {
            anchors: None,
            last: None,
            published: None,
            kind_overridden: false,
            kind: NavTraversalKind::Linear,
            revision: 0,
            ready: true,
        }
    }
}

pub(crate) type Motions<V> = std::collections::BTreeMap<OffMeshLinkId, LinkMotion<V>>;

pub(crate) type MotionChanges<V> = [(OffMeshLinkId, Option<[V; 2]>)];

// Direction is part of an authored declaration, even for a bidirectional link.
// Consume matching IDs in registration order and rekey each fresh motion once.
pub(crate) fn remap_authored<T, V, K: Eq + std::hash::Hash>(
    old: &std::collections::BTreeMap<OffMeshLinkId, T>,
    fresh: &std::collections::BTreeMap<OffMeshLinkId, T>,
    motions: &mut Motions<V>,
    key: impl Fn(&T) -> K,
) -> std::collections::BTreeMap<OffMeshLinkId, OffMeshLinkId> {
    use std::collections::{HashMap, VecDeque};
    let mut index = HashMap::<K, VecDeque<_>>::new();
    for (&id, spec) in fresh {
        index.entry(key(spec)).or_default().push_back(id);
    }
    let matches = old
        .iter()
        .filter_map(|(&id, spec)| Some((id, index.get_mut(&key(spec))?.pop_front()?)))
        .collect::<std::collections::BTreeMap<_, _>>();
    for (&id, other) in &matches {
        if let Some(motion) = motions.remove(other) {
            motions.insert(id, motion);
        }
    }
    matches
}

impl<V> LinkMotion<V> {
    pub(crate) fn reloaded(mut self, fresh: Option<&Self>) -> Self {
        let declared = fresh.map(|m| m.kind).unwrap_or_default();
        if !self.kind_overridden && self.kind != declared {
            self.kind = declared;
            self.revision += 1;
        }
        self
    }
}

pub(crate) fn effective_policy(
    requested: crate::OffMeshLinkPolicy,
    ready: bool,
) -> crate::OffMeshLinkPolicy {
    if ready {
        requested
    } else {
        crate::OffMeshLinkPolicy::Closed
    }
}

macro_rules! motion_api {
    ($query:ty,$vec:ty,$source:ty,$precise:ident,$publish:ident,$basis:expr $(,$accept:expr)?) => {
        impl $query {
            pub(crate) fn link_motion(
                &self,
                id: $crate::OffMeshLinkId,
            ) -> Option<$crate::traversal::LinkMotion<$source>> {
                self.motions.get(&id).copied()
            }
            // While a platform is between docks its live endpoints have no projection.
            pub(super) fn in_transit(&self, id: $crate::OffMeshLinkId) -> Option<[$source; 2]> {
                let motion = self.motions.get(&id)?;
                if motion.ready || motion.kind != $crate::NavTraversalKind::MovingPlatform {
                    return None;
                }
                Some(motion.last?.map(|p| p + ($basis)(self)))
            }

            /// Bind both endpoints. Entity poses are sampled before each fixed navigation step.
            /// Until the first successful sample the link cannot admit new agents.
            pub fn set_off_mesh_link_anchors(
                &mut self,
                id: $crate::OffMeshLinkId,
                start: $crate::NavLinkAnchor<$vec>,
                end: $crate::NavLinkAnchor<$vec>,
            ) -> bool {
                if self.off_mesh_link_policy(id).is_none() {
                    return false;
                }
                $(if !($accept)(self,id) {return false;})?
                if [start, end].iter().any(|anchor| match anchor {
                    $crate::NavLinkAnchor::World(p) => !p.is_finite(),
                    $crate::NavLinkAnchor::EntityLocal { offset, .. } => !offset.is_finite(),
                }) {
                    return false;
                }
                // Keep world anchors in source space across changes of presentation basis.
                use $crate::NavLinkAnchor::{EntityLocal, World};
                let anchors = [start, end].map(|anchor| match anchor {
                    World(p) => World(p.$precise() - ($basis)(self)),
                    EntityLocal { entity, offset } => EntityLocal {
                        entity,
                        offset: offset.$precise(),
                    },
                });
                if self.motions.get(&id).is_none_or(|motion| motion.anchors != Some(anchors)) {
                    if !self.runtime.set_policy(id, $crate::OffMeshLinkPolicy::Closed) { return false; }
                    let motion = self.motions.entry(id).or_default();
                    motion.anchors = Some(anchors);
                    motion.ready = false;
                    motion.last = None;
                    motion.revision += 1;
                    self.motion_changed(id);
                }
                true
            }
            pub fn set_off_mesh_link_kind(
                &mut self,
                id: $crate::OffMeshLinkId,
                kind: $crate::NavTraversalKind,
            ) -> bool {
                if self.off_mesh_link_policy(id).is_none() {
                    return false;
                }
                let motion = self.motions.entry(id).or_default();
                motion.kind_overridden = true;
                if motion.kind != kind {
                    motion.kind = kind;
                    motion.revision += 1;
                    self.motion_changed(id);
                }
                true
            }
            #[must_use]
            pub fn off_mesh_link_revision(&self, id: $crate::OffMeshLinkId) -> Option<u64> {
                self.off_mesh_link_policy(id)?;
                Some(self.motions.get(&id).map_or(0, |m| m.revision))
            }
            #[must_use]
            pub fn off_mesh_link_kind(
                &self,
                id: $crate::OffMeshLinkId,
            ) -> Option<$crate::NavTraversalKind> {
                self.off_mesh_link_policy(id)?;
                Some(self.motions.get(&id).map_or(Default::default(), |m| m.kind))
            }
            /// Update the routing graph from world-space poses. Returns whether any binding changed.
            pub fn update_link_anchors(
                &mut self,
                mut transform: impl FnMut(nara_ecs::Entity, $vec) -> Option<$vec>,
            ) -> bool {
                let mut changes = Vec::new();
                for (&id, motion) in &self.motions {
                    let Some(anchors) = motion.anchors else {
                        continue;
                    };
                    let [a, b] = anchors.map(|anchor| {
                        anchor.resolve(|entity, offset| {
                            let point = transform(entity, offset.$publish())?;
                            point.is_finite().then(|| point.$precise() - ($basis)(self))
                        })
                    });
                    let points = a.zip(b).map(|(a, b)| [a, b]);
                    if let (Some(previous), Some(current)) = (motion.last, points)
                        && motion.ready
                        && previous
                            .into_iter()
                            .zip(current)
                            .all(|(p, q)| p.distance(q) <= $crate::traversal::WAYPOINT_TOLERANCE)
                    {
                        continue;
                    }
                    changes.push((id, points));
                }
                if changes.is_empty() {
                    return false;
                }
                let Some(moved) = self.move_links(&changes) else { return false; };
                changes.retain(|&(id,points)| {
                    let ready = moved.contains(&id);
                    let motion = self.motions.get_mut(&id).unwrap();
                    if motion.ready == ready && motion.last == points {return false;}
                    if ready { motion.published=points; }
                    motion.last = points;
                    motion.ready = ready;
                    motion.revision += 1;
                    true
                });
                if changes.is_empty() {return false;}
                self.motions_published(&changes);
                true
            }
        }
    };
}
pub(crate) use motion_api;
