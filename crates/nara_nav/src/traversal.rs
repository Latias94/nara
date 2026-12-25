use crate::{NavAreaId, NavQueryError, OffMeshLinkId};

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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LinkMotion<V> {
    pub anchors: Option<[NavLinkAnchor<V>; 2]>,
    pub last: Option<[V; 2]>,
    pub kind: NavTraversalKind,
    pub revision: u64,
    pub ready: bool,
}

impl<V> Default for LinkMotion<V> {
    fn default() -> Self {
        Self {
            anchors: None,
            last: None,
            kind: NavTraversalKind::Linear,
            revision: 0,
            ready: true,
        }
    }
}

pub(crate) type Motions<V> = std::collections::BTreeMap<OffMeshLinkId, LinkMotion<V>>;

pub(crate) type MotionChanges<V> = [(OffMeshLinkId, Option<[V; 2]>)];

/// Commits a batch of already-unindexed link moves while isolating conflicts.
///
/// Valid moves (including swaps and chains among moving links) succeed even when
/// another link in the batch collides with a stationary link, a face degree cap,
/// or another moving link. Any rejected link is restored to its original `old`
/// placement; if restoring `old` collides with an earlier tentative move in the
/// same batch, tentative moves are retried against the restored placement so
/// unrelated valid moves still commit.
#[cfg(feature = "3d")]
pub(crate) fn commit_link_batch<S, L: Copy, E>(
    state: &mut S,
    batch: &[(OffMeshLinkId, L, L)],
    mut insert: impl FnMut(&mut S, OffMeshLinkId, L) -> Result<(), E>,
    mut remove: impl FnMut(&mut S, OffMeshLinkId),
) -> (
    std::collections::BTreeSet<OffMeshLinkId>,
    Vec<(OffMeshLinkId, E)>,
) {
    let mut active: Vec<usize> = (0..batch.len()).collect();
    let mut rejected = Vec::new();
    loop {
        let mut committed = Vec::with_capacity(active.len());
        let mut next_active = Vec::new();
        let mut restart = false;
        for (pos, &index) in active.iter().enumerate() {
            let (id, old, next) = batch[index];
            match insert(state, id, next) {
                Ok(()) => committed.push(index),
                Err(error) => {
                    rejected.push((id, error));
                    if insert(state, id, old).is_err() {
                        for &done in &committed {
                            remove(state, batch[done].0);
                        }
                        assert!(
                            insert(state, id, old).is_ok(),
                            "original placement for off-mesh link {id:?} must re-insert"
                        );
                        next_active.extend_from_slice(&committed);
                        next_active.extend_from_slice(&active[pos + 1..]);
                        restart = true;
                        break;
                    }
                }
            }
        }
        if !restart {
            let moved = committed.into_iter().map(|index| batch[index].0).collect();
            return (moved, rejected);
        }
        active = next_active;
    }
}

macro_rules! motion_api {
    ($query:ty,$vec:ty,$source:ty,$precise:ident,$publish:ident,$basis:expr) => {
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
                let motion = self.motions.entry(id).or_default();
                if motion.anchors != Some(anchors) {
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
                let moved = self.move_links(&changes);
                let mut changed = false;
                for (id, points) in changes {
                    let ready = moved.contains(&id);
                    let motion = self.motions.get_mut(&id).unwrap();
                    if motion.ready != ready || motion.last != points {
                        motion.last = points;
                        motion.ready = ready;
                        motion.revision += 1;
                        self.motion_changed(id);
                        changed = true;
                    }
                }
                changed
            }
        }
    };
}
pub(crate) use motion_api;

/// Distance within which steering consumes a waypoint, including a link entry anchor.
pub(crate) const WAYPOINT_TOLERANCE: f64 = 0.0001;

/// Directed, projected link anchors and the fraction already traversed. IDs are local
/// to a query. A fresh query can rebind a unique matching direction, tag and area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActiveOffMeshLink<V> {
    pub id: OffMeshLinkId,
    pub start: V,
    pub end: V,
    pub progress: f32,
    pub tag: u32,
    pub area: NavAreaId,
}

impl<V: PartialEq> ActiveOffMeshLink<V> {
    // Query-local IDs must never silently switch to a replacement after binding.
    // During load, accept a unique directed match independent of hash iteration order.
    pub(crate) fn resolve_id(
        &self,
        bound: bool,
        registered: bool,
        ids: impl Iterator<Item = OffMeshLinkId>,
        matches: impl Fn(&OffMeshLinkId) -> bool,
    ) -> Option<OffMeshLinkId> {
        if bound {
            return Some(self.id);
        }
        if registered {
            return matches(&self.id).then_some(self.id);
        }
        let mut candidates = ids.filter(matches);
        let id = candidates.next()?;
        candidates.next().is_none().then_some(id)
    }

    pub(crate) fn matches(
        &self,
        start: V,
        end: V,
        bidirectional: bool,
        tag: u32,
        area: NavAreaId,
    ) -> bool {
        self.tag == tag
            && self.area == area
            && ((self.start == start && self.end == end)
                || (bidirectional && self.start == end && self.end == start))
    }
}

/// A resumed span has no surface route yet. Keep it separate until landing, when
/// the usual budgeted planner can safely project from the exit.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Resumed<V, P> {
    pub link: ActiveOffMeshLink<V>,
    pub reverse: bool,
    pub kind: NavTraversalKind,
    pub ready: bool,
    pub external_pose: Option<P>,
    pub bound: bool,
    pub pending_pose: bool,
    pub launch: P,
    pub start: P,
    pub end: P,
    pub after_exit: f64,
}

pub(crate) struct Binding<P> {
    pub reverse: bool,
    pub id: OffMeshLinkId,
    pub anchors: [P; 2],
    pub allowed: bool,
}

macro_rules! traversal {
    ($agent:ident,$vec:ident,$precise:ident,$as_double:ident,$as_float:ident,$active:ident,$query:ident,$backend:ty) => {
        pub type $active = $crate::ActiveOffMeshLink<$vec>;
        impl $agent {
            /// Active request, including an uncommitted boarding opportunity at zero progress.
            #[must_use]
            pub fn traversal_request(&self) -> Option<$crate::NavTraversalRequest<$vec>> {
                if self.invalidated {
                    return None;
                }
                let (link, kind) = if let Some(span) = &self.resumed {
                    (span.link, span.kind)
                } else {
                    (
                        self.active_off_mesh_link()?,
                        $crate::NavTraversalKind::Linear,
                    )
                };
                Some($crate::NavTraversalRequest {
                    link: link.id,
                    start: link.start,
                    end: link.end,
                    kind,
                    progress: link.progress,
                })
            }

            /// Submit the controller's actual pose and normalized progress. Apply the returned
            /// world pose to the transform. At 1 the pose is the current landing anchor.
            pub fn submit_traversal_progress(
                &mut self,
                query: &$crate::$query,
                id: $crate::OffMeshLinkId,
                progress: f32,
                position: $vec,
            ) -> Result<$vec, $crate::NavQueryError> {
                self.submit_progress(query, id, progress, position)
            }

            fn submit_progress(
                &mut self,
                query: &$backend,
                id: $crate::OffMeshLinkId,
                progress: f32,
                position: $vec,
            ) -> Result<$vec, $crate::NavQueryError> {
                use $crate::NavQueryError;
                let mut span = self
                    .resumed
                    .as_deref()
                    .filter(|s| s.link.id == id && s.kind != $crate::NavTraversalKind::Linear)
                    .ok_or(NavQueryError::UnmatchedLink)?
                    .clone();
                $crate::traversal::validate(progress, span.link.area)?;
                if progress < span.link.progress {
                    return Err(NavQueryError::InvalidLinkProgress);
                }
                if !position.is_finite() {
                    return Err(NavQueryError::InvalidLinkPosition);
                }
                let mut filter = query.filter().clone();
                filter.area_mask.0 &= self.area_mask.0;
                if !Self::bind_crossing(&mut span, query, &filter)?
                    || (progress == 1. && !span.ready)
                {
                    return Err(NavQueryError::LinkUnavailable);
                }
                self.velocity = $vec::ZERO;
                self.desired_velocity = $vec::ZERO;
                self.motion_remainder = None;
                if progress == 1. {
                    if self.finish_crossing(span.end) {
                        self.consume_waypoints(span.end);
                    }
                    return Ok(span.link.end);
                }
                span.pending_pose = false;
                span.external_pose = Some(position.$as_double());
                span.link.progress = progress;
                self.committed_progress = (progress > 0.).then_some(progress);
                **self.resumed.as_mut().unwrap() = span;
                Ok(position)
            }

            // Keep an explicit corridor only when the live exit is its exact next point.
            // The caller consumes that point and advances the tiled landing cursor.
            fn finish_crossing(&mut self, end: $precise) -> bool {
                self.plan = None;
                self.resumed = None;
                if self.target.is_none()
                    && self.path.as_ref().and_then(|path| path.waypoint(self.next)) == Some(end)
                {
                    return true;
                }
                let shifted = self.target.is_none() && self.path.is_some();
                self.reset_route();
                self.invalidated = shifted;
                false
            }

            /// Cancel and return the takeoff pose to restore. A destination requests a fresh route.
            pub fn cancel_traversal(&mut self) -> Option<$vec> {
                let start = match &self.resumed {
                    Some(span) if span.bound => span.launch.$as_float(),
                    _ => self.traversal_request()?.start,
                };
                self.reset_route();
                self.plan = None;
                self.motion_remainder = None;
                self.velocity = $vec::ZERO;
                self.desired_velocity = $vec::ZERO;
                Some(start)
            }

            fn controller_owns_pose(&self) -> bool {
                self.resumed
                    .as_ref()
                    .is_some_and(|s| s.kind != $crate::NavTraversalKind::Linear)
            }

            // Detach a moving crossing from its surface corridor. Its old landing and
            // all remaining waypoints may become stale while the controller owns the pose.
            fn begin_traversal(&mut self, query: &$backend) -> bool {
                if self.resumed.is_some() {
                    return self.controller_owns_pose();
                }
                let Some(marker) = self
                    .path
                    .as_ref()
                    .and_then(|path| path.active_link(self.next))
                    .copied()
                else {
                    return false;
                };
                let Some(motion) = query.link_motion(marker.id) else {
                    return false;
                };
                if motion.kind == $crate::NavTraversalKind::Linear && motion.anchors.is_none() {
                    return false;
                }
                if !motion.ready || marker.revision != motion.revision {
                    return true;
                }
                let Some((start, end)) = self.link_segment() else {
                    return false;
                };
                let link = $active {
                    id: marker.id,
                    start: start.$as_float(),
                    end: end.$as_float(),
                    progress: self.committed_progress.unwrap_or(0.),
                    tag: marker.tag,
                    area: marker.area,
                };
                let after_exit = self.distance_after_exit(link.end);
                if self.target.is_some() {
                    self.path = None;
                    self.plan = None;
                }
                self.resumed = Some(Box::new($crate::traversal::Resumed {
                    link,
                    launch: start,
                    start,
                    end,
                    bound: true,
                    pending_pose: false,
                    after_exit,
                    reverse: marker.reverse,
                    kind: motion.kind,
                    external_pose: None,
                    ready: true,
                }));
                self.controller_owns_pose()
            }

            // A new destination supersedes the route after landing, not an already
            // committed crossing. `after_exit` uses a straight-line distance estimate
            // until the agent reaches the exit and replans on walkable ground.
            pub(crate) fn retarget_route(&mut self, target: $precise) {
                self.plan = None;
                if let Some(active) = self.resumed.as_mut()
                    && self.committed_progress.is_some()
                {
                    // Preserve deferred identity checks and any pending restored pose.
                    active.after_exit = target.distance(active.end);
                    return;
                }
                let reverse = self
                    .path
                    .as_ref()
                    .and_then(|p| p.active_link(self.next))
                    .is_some_and(|m| m.reverse);
                let crossing = self.active_off_mesh_link().zip(self.link_segment());
                self.reset_route();
                if let Some((link, (start, end))) = crossing {
                    self.committed_progress = Some(link.progress);
                    self.next = 1;
                    self.resumed = Some(Box::new($crate::traversal::Resumed {
                        link,
                        launch: start,
                        start,
                        end,
                        bound: true,
                        reverse,
                        kind: Default::default(),
                        ready: true,
                        external_pose: None,
                        pending_pose: false,
                        after_exit: target.distance(end),
                    }));
                }
            }

            /// The last committed or externally observed crossing. An agent waiting
            /// at takeoff has not yet entered the link.
            #[must_use]
            pub fn active_off_mesh_link(&self) -> Option<$active> {
                if self.invalidated {
                    return None;
                }
                let progress = self.committed_progress?;
                if let Some(resumed) = &self.resumed {
                    return Some(resumed.link);
                }
                let path = self.path.as_ref()?;
                let marker = path.active_link(self.next)?;
                Some($active {
                    id: marker.id,
                    start: path.points()[self.next - 1],
                    end: path.points()[self.next],
                    progress,
                    tag: marker.tag,
                    area: marker.area,
                })
            }

            /// Resume a saved span and keep the current destination for the landing.
            /// Returns the world position to install on the restored transform. A compact
            /// progress record resumes at cruising speed. For precise acceleration and
            /// subpixel continuity use the motion snapshot instead. This defers identity
            /// checks to steering. Use [Self::resume_off_mesh_link_on_query] to check
            /// the link before applying the pose, especially after origin shifts.
            pub fn resume_off_mesh_link(
                &mut self,
                link: $active,
            ) -> Result<$vec, $crate::NavQueryError> {
                self.install_crossing(link, None, None)
            }

            /// Atomically validate the saved direction, access policy and agent filter
            /// against the query before changing this agent. Return the pose to install.
            pub fn resume_off_mesh_link_on_query(
                &mut self,
                query: &$crate::$query,
                link: $active,
            ) -> Result<$vec, $crate::NavQueryError> {
                self.install_crossing(link, None, Some(query))
            }

            /// Saves subpixel position and velocity as well as public link progress.
            #[must_use]
            pub fn off_mesh_link_snapshot(
                &self,
            ) -> Option<$crate::OffMeshLinkSnapshot<$vec, $precise>> {
                let link = self.active_off_mesh_link()?;
                let (start, end) = self.link_segment()?;
                let position = self
                    .resumed
                    .as_ref()
                    .and_then(|s| s.external_pose)
                    .unwrap_or_else(|| {
                        self.motion_remainder.map_or_else(
                            || start.lerp(end, f64::from(link.progress)),
                            |(p, r)| p.$as_double() + r,
                        )
                    });
                Some($crate::OffMeshLinkSnapshot {
                    link,
                    traversal_kind: self.resumed.as_ref().map_or(Default::default(), |s| s.kind),
                    launch: self.resumed.as_ref().map_or(start, |s| s.launch),
                    position,
                    velocity: self.velocity,
                    after_exit: self.distance_after_exit(link.end),
                })
            }

            /// Returns the world pose to restore alongside this agent. Restore the same
            /// destination, speed and acceleration settings before calling this method.
            /// For immediate validation against the mesh and its precise anchors use
            /// [Self::resume_off_mesh_link_snapshot_on_query].
            pub fn resume_off_mesh_link_snapshot(
                &mut self,
                snapshot: $crate::OffMeshLinkSnapshot<$vec, $precise>,
            ) -> Result<$vec, $crate::NavQueryError> {
                self.install_crossing(snapshot.link, Some(snapshot), None)
            }

            /// As with the compact query-aware resume, failure leaves all prior state intact.
            pub fn resume_off_mesh_link_snapshot_on_query(
                &mut self,
                query: &$crate::$query,
                snapshot: $crate::OffMeshLinkSnapshot<$vec, $precise>,
            ) -> Result<$vec, $crate::NavQueryError> {
                self.install_crossing(snapshot.link, Some(snapshot), Some(query))
            }

            fn install_crossing(
                &mut self,
                link: $active,
                snapshot: Option<$crate::OffMeshLinkSnapshot<$vec, $precise>>,
                query: Option<&$backend>,
            ) -> Result<$vec, $crate::NavQueryError> {
                $crate::traversal::validate(link.progress, link.area)?;
                if !link.start.is_finite() || !link.end.is_finite() {
                    return Err($crate::NavQueryError::InvalidLinkEndpoints);
                }
                let mut span = $crate::traversal::Resumed {
                    link,
                    bound: false,
                    reverse: false,
                    launch: snapshot.map_or(link.start.$as_double(), |s| s.launch),
                    kind: snapshot.map_or(Default::default(), |s| s.traversal_kind),
                    ready: true,
                    external_pose: None,
                    pending_pose: true,
                    after_exit: 0.,
                    start: link.start.$as_double(),
                    end: link.end.$as_double(),
                };
                if let Some(query) = query {
                    let mut filter = query.filter().clone();
                    filter.area_mask.0 &= self.area_mask.0;
                    let allowed = Self::bind_crossing(&mut span, query, &filter)?;
                    if link.progress < 1. && !allowed {
                        return Err($crate::NavQueryError::LinkUnavailable);
                    }
                }
                if span.start == span.end || !span.launch.$as_float().is_finite() {
                    return Err($crate::NavQueryError::InvalidLinkEndpoints);
                }
                // Reconstruct compact records only after binding. Public f32 anchors
                // can lose the entire subpixel offset of a rebased link.
                let expected = span.start.lerp(span.end, f64::from(link.progress));
                let (position, velocity, after_exit) = match snapshot {
                    Some(s) => (s.position, s.velocity, s.after_exit),
                    None => (
                        expected,
                        ((span.end - span.start).normalize_or_zero()
                            * $crate::nonnegative(self.speed))
                        .$as_float(),
                        self.destination()
                            .map_or(0., |goal| goal.$as_double().distance(span.end)),
                    ),
                };
                let applied = position.$as_float();
                if !applied.is_finite()
                    || !velocity.is_finite()
                    || !after_exit.is_finite()
                    || after_exit < 0.
                {
                    return Err($crate::NavQueryError::InvalidLinkEndpoints);
                }
                span.after_exit = after_exit;
                // Compare each axis separately so a large world X cannot hide a bad Y.
                // Allow rounding in the published endpoints and normalized fraction, plus
                // the waypoint-arrival offset carried from an oblique link entry toward end.
                let span_delta = span.end - span.start;
                let span_len = span_delta.length();
                let remaining = (1. - f64::from(link.progress)).clamp(0., 1.);
                let scale = span.start.abs().max(span.end.abs()).max($precise::ONE);
                let rounding = (scale * (2. * f64::from(f32::EPSILON)))
                    .min($precise::splat(span_len * 1e-3))
                    + span_delta.abs() * f64::from(f32::EPSILON);
                let entry_slack = if link.progress < 1. {
                    let ratio = $crate::traversal::WAYPOINT_TOLERANCE / span_len;
                    let factor = if ratio >= 1. {
                        1.
                    } else {
                        (remaining / (1. - ratio)).min(1.)
                    };
                    $crate::traversal::WAYPOINT_TOLERANCE * factor
                } else {
                    0.
                };
                let tolerance = rounding + $precise::splat(entry_slack);
                if span.kind != $crate::NavTraversalKind::Linear && link.progress < 1. {
                    span.external_pose = Some(position);
                } else if (position - expected).abs().cmpgt(tolerance).any() {
                    return Err($crate::NavQueryError::InvalidLinkPosition);
                }
                self.reset_route();
                self.retreat = None;
                self.plan = None;
                self.velocity = velocity;
                self.desired_velocity = velocity;
                self.motion_remainder = Some((applied, position - applied.$as_double()));
                // Landing is already complete. Never let a later closure pull it back.
                if link.progress < 1. {
                    self.committed_progress = (link.progress > 0.).then_some(link.progress);
                    self.resumed = Some(Box::new(span));
                    self.next = 1;
                }
                Ok(applied)
            }

            // Resolve identity separately from permission. Only a verified span can
            // supply the retreat anchor if policy changes before the next step.
            fn bind_crossing(
                span: &mut $crate::traversal::Resumed<$vec, $precise>,
                query: &$backend,
                filter: &$crate::NavQueryFilter,
            ) -> Result<bool, $crate::NavQueryError> {
                let mut binding = query
                    .resolve_crossing(&span.link, span.bound, filter)
                    .ok_or($crate::NavQueryError::UnmatchedLink)?;
                let motion = query.link_motion(binding.id).unwrap_or_default();
                if !span.bound {
                    if span.external_pose.is_some() && span.kind != motion.kind {
                        return Err($crate::NavQueryError::UnmatchedLink);
                    }
                    span.reverse = binding.reverse;
                    span.link.id = binding.id;
                    span.kind = motion.kind;
                    span.bound = true;
                }
                if binding.reverse != span.reverse {
                    binding.anchors.reverse();
                }
                if span.link.progress == 0.
                    && span.start.$as_float() != binding.anchors[0].$as_float()
                {
                    return Ok(false);
                }
                span.ready = motion.ready;
                if !motion.ready
                    && (span.kind != $crate::NavTraversalKind::MovingPlatform
                        || motion.last.is_none()
                        || span.link.progress == 0.)
                {
                    return Ok(false);
                }
                [span.start, span.end] = binding.anchors;
                span.link.start = span.start.$as_float();
                span.link.end = span.end.$as_float();
                Ok(binding.allowed
                    && query
                        .off_mesh_link_policy(binding.id)
                        .is_some_and(|policy| policy.permits(span.link.progress > 0.)))
            }

            fn permits_link_step(&mut self, query: &$backend) -> bool {
                if let Some(span) = &mut self.resumed {
                    let mut filter = query.filter().clone();
                    filter.area_mask.0 &= self.area_mask.0;
                    return match Self::bind_crossing(span, query, &filter) {
                        Ok(allowed) => allowed,
                        Err(_) => {
                            self.invalidated = true;
                            false
                        }
                    };
                }
                self.path
                    .as_ref()
                    .and_then(|path| path.active_link(self.next))
                    .is_none_or(|marker| {
                        query.link_motion(marker.id).unwrap_or_default().revision == marker.revision
                            && query.off_mesh_link_policy(marker.id).is_some_and(|policy| {
                                policy.permits(self.committed_progress.is_some())
                            })
                    })
            }

            // Transform steering owns the pose, including the first fixed tick after
            // loading into a world whose transform has not been propagated yet.
            fn restored_position(&mut self, current: $vec, query: &$backend) -> $vec {
                if let Some(span) = &mut self.resumed
                    && span.pending_pose
                    && self.motion_mode != $crate::MotionMode::Manual
                {
                    if !span.bound && Self::bind_crossing(span, query, query.filter()).is_err() {
                        self.stop();
                        self.invalidated = true;
                        return current;
                    }
                    span.pending_pose = false;
                    if self.motion_mode == $crate::MotionMode::Transform
                        && let Some((applied, _)) = self.motion_remainder
                    {
                        return applied;
                    }
                }
                current
            }

            // Called only when motion along the current link has been applied. Consuming
            // a surface waypoint or publishing a velocity alone cannot commit entry.
            fn commit_link_motion(&mut self, position: $precise, external: bool) {
                let Some((start, end)) = self.link_segment() else {
                    return;
                };
                let delta = end - start;
                if delta.length_squared() == 0. {
                    return;
                }
                let t = ((position - start).dot(delta) / delta.length_squared()).clamp(0., 1.);
                if t == 0. {
                    self.committed_progress = None;
                    if let Some(span) = &mut self.resumed {
                        span.link.progress = 0.;
                    }
                    return;
                }
                if external
                    && self.committed_progress.is_none()
                    && (Self::within_entry_tolerance(start, position - start)
                        || !Self::within_entry_tolerance(start, position - start.lerp(end, t)))
                {
                    return;
                }
                let progress = (t as f32).clamp(f32::MIN_POSITIVE, 1_f32.next_down());
                if let Some(resumed) = &mut self.resumed {
                    resumed.link.progress = progress;
                }
                self.committed_progress = Some(progress);
            }
        }
    };
}
pub(crate) use traversal;

/// Save record for a crossing with acceleration and subpixel movement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffMeshLinkSnapshot<V, P> {
    pub link: ActiveOffMeshLink<V>,
    pub traversal_kind: NavTraversalKind,
    /// Grounded launch position, independent of later platform motion.
    pub launch: P,
    pub position: P,
    pub velocity: V,
    /// Length after landing used by the braking and arrival speed limits.
    pub after_exit: f64,
}

pub(crate) fn validate(progress: f32, area: NavAreaId) -> Result<(), NavQueryError> {
    if !(0.0..=1.0).contains(&progress) {
        return Err(NavQueryError::InvalidLinkProgress);
    }
    if !crate::NavAreaMask::ALL.contains(area) {
        return Err(NavQueryError::InvalidArea(area));
    }
    Ok(())
}

#[cfg(all(test, feature = "3d"))]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Slot {
        dock: u32,
        face: u32,
    }

    #[derive(Default)]
    struct MockTable {
        entries: BTreeMap<OffMeshLinkId, Slot>,
        max_per_face: usize,
    }

    impl MockTable {
        fn new(max_per_face: usize) -> Self {
            Self {
                entries: BTreeMap::new(),
                max_per_face,
            }
        }

        fn insert(&mut self, id: OffMeshLinkId, slot: Slot) -> Result<(), NavQueryError> {
            if self.entries.values().any(|other| other.dock == slot.dock) {
                return Err(NavQueryError::DuplicateLink);
            }
            if self
                .entries
                .values()
                .filter(|other| other.face == slot.face)
                .count()
                >= self.max_per_face
            {
                return Err(NavQueryError::LinkDegree(slot.face));
            }
            self.entries.insert(id, slot);
            Ok(())
        }

        fn remove(&mut self, id: OffMeshLinkId) {
            self.entries.remove(&id);
        }
    }

    #[test]
    fn commit_link_batch_isolates_simple_and_chained_conflicts_while_preserving_swaps() {
        let a = OffMeshLinkId::allocate().unwrap();
        let b = OffMeshLinkId::allocate().unwrap();
        let c = OffMeshLinkId::allocate().unwrap();
        let stationary = OffMeshLinkId::allocate().unwrap();

        // 1. Atomic swap between two links succeeds without conflict.
        let mut table = MockTable::new(4);
        let s1 = Slot { dock: 1, face: 0 };
        let s2 = Slot { dock: 2, face: 0 };
        let batch = [(a, s1, s2), (b, s2, s1)];
        let (moved, rejected) =
            commit_link_batch(&mut table, &batch, MockTable::insert, MockTable::remove);
        assert_eq!(moved, BTreeSet::from([a, b]));
        assert!(rejected.is_empty());
        assert_eq!(table.entries[&a], s2);
        assert_eq!(table.entries[&b], s1);

        // 2. Chain conflict: `c` moves cleanly (10 -> 11), `a` tries to take `b`'s old dock (1 -> 3),
        //    and `b` tries to take `stationary`'s dock (3 -> 4). Only `a` and `b` revert; `c` commits.
        let mut table = MockTable::new(4);
        let s4 = Slot { dock: 4, face: 0 };
        let s3 = Slot { dock: 3, face: 0 };
        let s10 = Slot { dock: 10, face: 1 };
        let s11 = Slot { dock: 11, face: 1 };
        table.insert(stationary, s4).unwrap();
        let batch = [(c, s10, s11), (a, s1, s3), (b, s3, s4)];
        let (moved, rejected) =
            commit_link_batch(&mut table, &batch, MockTable::insert, MockTable::remove);
        assert_eq!(moved, BTreeSet::from([c]));
        assert_eq!(
            rejected,
            vec![
                (b, NavQueryError::DuplicateLink),
                (a, NavQueryError::DuplicateLink),
            ]
        );
        assert_eq!(table.entries[&c], s11);
        assert_eq!(table.entries[&a], s1);
        assert_eq!(table.entries[&b], s3);
        assert_eq!(table.entries[&stationary], s4);

        // 3. Face degree cap rejects only the overflowing move while committing the unrelated move.
        let mut table = MockTable::new(1);
        table
            .insert(stationary, Slot { dock: 99, face: 2 })
            .unwrap();
        let batch = [
            (a, Slot { dock: 1, face: 0 }, Slot { dock: 2, face: 0 }),
            (b, Slot { dock: 3, face: 1 }, Slot { dock: 4, face: 2 }),
        ];
        let (moved, rejected) =
            commit_link_batch(&mut table, &batch, MockTable::insert, MockTable::remove);
        assert_eq!(moved, BTreeSet::from([a]));
        assert_eq!(rejected, vec![(b, NavQueryError::LinkDegree(2))]);
        assert_eq!(table.entries[&a], Slot { dock: 2, face: 0 });
        assert_eq!(table.entries[&b], Slot { dock: 3, face: 1 });
    }
}
