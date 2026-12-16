use crate::{NavAreaId, NavQueryError, OffMeshLinkId};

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
        ids: impl Iterator<Item = OffMeshLinkId>,
        matches: impl Fn(&OffMeshLinkId) -> bool,
    ) -> Option<OffMeshLinkId> {
        if bound {
            return Some(self.id);
        }
        if matches(&self.id) {
            return Some(self.id);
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
pub(crate) struct Resumed<V> {
    pub link: ActiveOffMeshLink<V>,
    pub bound: bool,
    pub after_exit: f64,
}

macro_rules! traversal {
    ($agent:ident,$vec:ident,$precise:ident,$as_double:ident,$as_float:ident,$active:ident) => {
        pub type $active = $crate::ActiveOffMeshLink<$vec>;
        impl $agent {
            /// The last committed or externally observed crossing. An agent waiting
            /// at takeoff has not yet entered the link.
            #[must_use]
            pub fn active_off_mesh_link(&self) -> Option<$active> {
                if self.invalidated {
                    return None;
                }
                if let Some(resumed) = &self.resumed {
                    return Some(resumed.link);
                }
                if self.progress == 0. {
                    return None;
                }
                let path = self.path.as_ref()?;
                let marker = path.active_link(self.next)?;
                Some($active {
                    id: marker.id,
                    start: path.points()[self.next - 1],
                    end: path.points()[self.next],
                    progress: self.progress,
                    tag: marker.tag,
                    area: marker.area,
                })
            }

            /// Resume a saved span and keep the current destination for the landing.
            /// Returns the world position to install on the restored transform. A compact
            /// progress record resumes at cruising speed. For precise acceleration and
            /// subpixel continuity use the motion snapshot instead.
            pub fn resume_off_mesh_link(
                &mut self,
                link: $active,
            ) -> Result<$vec, $crate::NavQueryError> {
                let delta = link.end.$as_double() - link.start.$as_double();
                let position = link.start.$as_double() + delta * f64::from(link.progress);
                let velocity =
                    (delta.normalize_or_zero() * $crate::nonnegative(self.speed)).$as_float();
                self.resume_off_mesh_link_snapshot($crate::OffMeshLinkSnapshot {
                    link,
                    position,
                    velocity,
                    after_exit: self
                        .destination()
                        .map_or(0., |goal| goal.$as_double().distance(link.end.$as_double())),
                })
            }

            /// Saves subpixel position and velocity as well as public link progress.
            #[must_use]
            pub fn off_mesh_link_snapshot(
                &self,
            ) -> Option<$crate::OffMeshLinkSnapshot<$vec, $precise>> {
                let link = self.active_off_mesh_link()?;
                let position = self.motion_remainder.map_or_else(
                    || {
                        link.start
                            .$as_double()
                            .lerp(link.end.$as_double(), f64::from(link.progress))
                    },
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
            pub fn resume_off_mesh_link_snapshot(
                &mut self,
                snapshot: $crate::OffMeshLinkSnapshot<$vec, $precise>,
            ) -> Result<$vec, $crate::NavQueryError> {
                let $crate::OffMeshLinkSnapshot {
                    link,
                    position,
                    velocity,
                    after_exit,
                } = snapshot;
                $crate::traversal::validate(link.progress, link.area)?;
                let applied = position.$as_float();
                if !link.start.is_finite()
                    || !link.end.is_finite()
                    || link.start == link.end
                    || !applied.is_finite()
                    || !velocity.is_finite()
                    || !after_exit.is_finite()
                    || after_exit < 0.
                {
                    return Err($crate::NavQueryError::InvalidLinkEndpoints);
                }
                if self.destination().is_none() {
                    self.set_destination(link.end);
                }
                self.reset_route();
                self.retreat = None;
                self.plan = None;
                self.velocity = velocity;
                self.desired_velocity = velocity;
                self.motion_remainder = Some((applied, position - applied.$as_double()));
                self.resumed = Some(Box::new($crate::traversal::Resumed {
                    link,
                    bound: false,
                    after_exit,
                }));
                self.next = 1;
                Ok(applied)
            }

            // Transform steering owns the pose, including the first fixed tick after
            // loading into a world whose transform has not been propagated yet.
            fn restored_position(&self, current: $vec) -> $vec {
                if self.motion_mode == $crate::MotionMode::Transform
                    && self.resumed.as_ref().is_some_and(|r| !r.bound)
                    && let Some((applied, _)) = self.motion_remainder
                {
                    return applied;
                }
                current
            }

            fn track_progress(&mut self, position: $precise) {
                let Some(start) = self.link_entry() else {
                    self.progress = 0.;
                    return;
                };
                let start = $precise::from(start);
                let delta = self.remaining()[0].$as_double() - start;
                let progress = if delta.length_squared() > 0. {
                    ((position - start).dot(delta) / delta.length_squared()).clamp(0., 1.) as f32
                } else {
                    0.
                };
                if let Some(resumed) = &mut self.resumed {
                    resumed.link.progress = progress;
                }
                self.progress = progress;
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
