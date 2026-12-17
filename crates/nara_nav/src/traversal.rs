use crate::{NavAreaId, NavQueryError, OffMeshLinkId};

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
    pub bound: bool,
    pub pending_pose: bool,
    pub start: P,
    pub end: P,
    pub after_exit: f64,
}

pub(crate) struct Binding<P> {
    pub id: OffMeshLinkId,
    pub anchors: [P; 2],
    pub allowed: bool,
}

macro_rules! traversal {
    ($agent:ident,$vec:ident,$precise:ident,$as_double:ident,$as_float:ident,$active:ident,$query:ident) => {
        pub type $active = $crate::ActiveOffMeshLink<$vec>;
        impl $agent {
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
                let crossing = self.active_off_mesh_link().zip(self.link_segment());
                self.reset_route();
                if let Some((link, (start, end))) = crossing {
                    self.committed_progress = Some(link.progress);
                    self.next = 1;
                    self.resumed = Some(Box::new($crate::traversal::Resumed {
                        link,
                        start,
                        end,
                        bound: true,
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
                let position = self.motion_remainder.map_or_else(
                    || start.lerp(end, f64::from(link.progress)),
                    |(p, r)| p.$as_double() + r,
                );
                Some($crate::OffMeshLinkSnapshot {
                    link,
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
                query: Option<&$crate::$query>,
            ) -> Result<$vec, $crate::NavQueryError> {
                $crate::traversal::validate(link.progress, link.area)?;
                if !link.start.is_finite() || !link.end.is_finite() {
                    return Err($crate::NavQueryError::InvalidLinkEndpoints);
                }
                let mut span = $crate::traversal::Resumed {
                    link,
                    bound: false,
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
                if span.start == span.end {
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
                if (position - expected).abs().cmpgt(tolerance).any() {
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
                query: &$crate::$query,
                filter: &$crate::NavQueryFilter,
            ) -> Result<bool, $crate::NavQueryError> {
                let binding = query
                    .resolve_crossing(&span.link, span.bound, filter)
                    .ok_or($crate::NavQueryError::UnmatchedLink)?;
                if !span.bound {
                    span.link.id = binding.id;
                    [span.start, span.end] = binding.anchors;
                    span.bound = true;
                }
                Ok(binding.allowed
                    && query
                        .off_mesh_link_policy(binding.id)
                        .is_some_and(|policy| policy.permits(span.link.progress > 0.)))
            }

            fn permits_link_step(&mut self, query: &$crate::$query) -> bool {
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
                        query
                            .off_mesh_link_policy(marker.id)
                            .is_some_and(|policy| policy.permits(self.committed_progress.is_some()))
                    })
            }

            // Transform steering owns the pose, including the first fixed tick after
            // loading into a world whose transform has not been propagated yet.
            fn restored_position(&mut self, current: $vec, query: &$crate::$query) -> $vec {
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
                if external && self.committed_progress.is_none() {
                    let margin = self.entry_tolerance(start);
                    if start.distance(position) <= margin
                        || start.lerp(end, t).distance(position) > margin
                    {
                        return;
                    }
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
