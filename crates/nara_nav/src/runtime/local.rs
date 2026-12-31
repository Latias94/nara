//! Bounded worker storage for continuous walks and connected neighborhoods.
use super::*;
use hodox::{
    LocalQueryOutcome, SurfaceMotionMode, SurfaceMotionOutcome, SurfaceMotionRequest,
    SurfaceMotionResult, SurfaceVisit, identity::SurfaceKey,
};

/// A continuous surface walk, including the initial face and zero-length crossings.
#[derive(Debug, Clone, PartialEq)]
pub struct NavSurfaceMotion<P> {
    pub position: P,
    pub outcome: SurfaceMotionOutcome,
    pub hit_wall: Option<[P; 2]>,
    pub wall_normal: Option<P>,
    pub remaining_distance: f32,
    pub visited: Vec<SurfaceVisit>,
}
impl<P: Default> Default for NavSurfaceMotion<P> {
    fn default() -> Self {
        Self {
            position: P::default(),
            outcome: SurfaceMotionOutcome::InvalidStart,
            hit_wall: None,
            wall_normal: None,
            remaining_distance: 0.,
            visited: Vec::new(),
        }
    }
}
impl<P> NavSurfaceMotion<P> {
    pub fn surfaces(&self) -> impl ExactSizeIterator<Item = SurfaceKey> + '_ {
        self.visited.iter().map(|visit| visit.surface)
    }
}

/// Closest point on a solid edge of the connected sheet, in world coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NavWallDistance<P> {
    pub distance: f32,
    pub point: P,
    pub normal: P,
    pub surface: SurfaceKey,
}

#[derive(Default)]
struct Local {
    faces: usize,
    scratch: QueryScratch,
    visits: Vec<SurfaceVisit>,
    links: Vec<hodox::identity::LinkCrossingKey>,
}
thread_local! {
    static LOCAL: std::cell::RefCell<Local> = Default::default();
}
fn with_local<T>(query: impl FnOnce(&mut Local) -> T) -> T {
    const RETAIN: usize = 2048;
    LOCAL.with_borrow_mut(|slot| {
        let result = query(slot);
        if slot.faces > RETAIN || slot.links.capacity() > RETAIN || slot.visits.capacity() > RETAIN
        {
            *slot = Local::default();
        }
        result
    })
}
const LIMIT: usize = 1 << 20;
fn neighborhood<T>(
    mut query: impl FnMut(
        &mut QueryScratch,
        &mut Vec<hodox::identity::LinkCrossingKey>,
    ) -> (LocalQueryOutcome, Option<T>),
) -> Option<T> {
    with_local(|slot| {
        loop {
            if slot.faces != 0 {
                match query(&mut slot.scratch, &mut slot.links) {
                    (LocalQueryOutcome::Complete, value) => return value,
                    (LocalQueryOutcome::ScratchTooSmall, _) if slot.faces < LIMIT => (),
                    _ => return None,
                }
            }
            slot.faces = (slot.faces * 2).max(64);
            slot.scratch = QueryScratch::for_sampling(slot.faces);
        }
    })
}
impl<V: SurfacePoint> Runtime<V> {
    pub(crate) fn sample_in_radius(
        &self,
        center: V,
        radius: f32,
        seed: u64,
        filter: &NavQueryFilter,
    ) -> Option<V> {
        if !radius.is_finite() {
            return None;
        }
        let start = self.endpoint(center, radius, filter)?;
        let start = self.sample_origin(start, center, radius, seed, filter)?;
        // Hodox centers the ball on the projection. Preserve the public radius
        // even when the supplied center is above or outside the surface.
        let radius = (f64::from(radius) - (start.point.xyz() - center.xyz()).length()).max(0.);
        let view = self.world.view();
        let f = self.filter(filter);
        neighborhood(|scratch, _| {
            let mut out = [start];
            let result = view.query().sample_reachable_in_radius(
                start,
                radius,
                f,
                QueryBudget(1 << 24),
                scratch,
                seed,
                &mut out,
            );
            (result.outcome, (result.count == 1).then_some(out[0].point))
        })
    }
    // Local balls never cross off-mesh links. Preserve directed sampling by
    // including admitted landings as additional origins, without rejecting
    // random samples or running a path search per candidate.
    fn sample_origin(
        &self,
        start: SurfaceLocation<V>,
        center: V,
        radius: f32,
        seed: u64,
        filter: &NavQueryFilter,
    ) -> Option<SurfaceLocation<V>> {
        if self.ids.is_empty() || radius == 0. {
            return Some(start);
        }
        let view = self.world.view();
        let f = self.filter(filter);
        neighborhood(|scratch, links| {
            // Index the visible directed crossings once. A carved endpoint can
            // have different face identities than the authored anchors.
            links.clear();
            for &id in view.regional_graph().portals().keys() {
                let hodox::PortalId::Link(crossing) = id else {
                    continue;
                };
                let Some(link) = view.link(crossing.link) else {
                    continue;
                };
                let [entry, exit] = if crossing.reverse { [1, 0] } else { [0, 1] };
                if view.policy(crossing.link) == Some(hodox::filter::OffMeshLinkPolicy::Open)
                    && f.admits_link(link.desc.area, link.desc.traversal)
                    && [entry, exit].into_iter().all(|i| {
                        (link.points[i].xyz() - center.xyz()).length() <= f64::from(radius)
                    })
                {
                    links.push(crossing);
                }
            }
            if links.is_empty() {
                return (LocalQueryOutcome::Complete, Some(start));
            }
            links.sort_unstable_by_key(|c| (c.from, c.link, c.reverse, c.to));
            let mut chosen = start;
            let mut choices = 1u64;
            let outcome = view.query().visit_reachable_in_radius(
                start,
                f64::from(radius),
                f,
                QueryBudget(u32::MAX),
                scratch,
                |key, _| {
                    let first = links.partition_point(|c| c.from < key);
                    for c in links[first..].iter().take_while(|c| c.from == key) {
                        let Some(link) = view.link(c.link) else {
                            continue;
                        };
                        let point = link.points[usize::from(!c.reverse)];
                        let exit = SurfaceLocation { key: c.to, point };
                        if let Some(exit) = view.query().validate_location(exit, f) {
                            choices += 1;
                            if seed
                                .wrapping_mul(0x9e3779b97f4a7c15)
                                .rotate_left(choices as u32)
                                .is_multiple_of(choices)
                            {
                                chosen = exit;
                            }
                        }
                    }
                    std::ops::ControlFlow::Continue(())
                },
            );
            (outcome, Some(chosen))
        })
    }
    pub(crate) fn wall(
        &self,
        center: V,
        radius: f32,
        filter: &NavQueryFilter,
    ) -> Option<hodox::WallDistanceResult<V>> {
        let start = self.endpoint(center, 0.001, filter)?;
        let view = self.world.view();
        let f = self.filter(filter);
        neighborhood(|scratch, _| {
            let hit = view.query().distance_to_wall(
                start,
                radius.into(),
                f,
                QueryBudget(u32::MAX),
                scratch,
            );
            (hit.outcome, Some(hit))
        })
    }
    pub(crate) fn walk<T>(
        &self,
        start: SurfaceLocation<V>,
        displacement: V,
        mode: SurfaceMotionMode,
        filter: &NavQueryFilter,
        finish: impl FnOnce(SurfaceMotionResult<V>, &[SurfaceVisit]) -> T,
    ) -> Option<T> {
        let view = self.world.view();
        let request = SurfaceMotionRequest {
            start,
            displacement,
            mode,
            budget: QueryBudget(u32::MAX),
        };
        let f = self.filter(filter);
        with_local(|slot| {
            if slot.visits.is_empty() {
                slot.visits.resize(16, SurfaceVisit::default());
            }
            loop {
                let hit = view.query().move_along_surface(
                    request,
                    f,
                    &mut slot.scratch,
                    &mut slot.visits,
                );
                use SurfaceMotionOutcome::*;
                match hit.outcome {
                    Complete | StoppedAtWall | SlidToStop => {
                        return Some(finish(hit, &slot.visits[..hit.visited_count]));
                    }
                    ScratchTooSmall if slot.visits.len() < LIMIT => slot
                        .visits
                        .resize(slot.visits.len() * 2, SurfaceVisit::default()),
                    _ => return None,
                }
            }
        })
    }
    pub(crate) fn plan_any(
        &self,
        start: SurfaceLocation<V>,
        goals: impl Iterator<Item = Option<SurfaceLocation<V>>>,
        filter: &NavQueryFilter,
    ) -> Option<(usize, Planned<V>)> {
        let (indices, goals): (Vec<_>, Vec<_>) =
            goals.enumerate().filter_map(|(i, g)| Some((i, g?))).unzip();
        if goals.is_empty() {
            return None;
        }
        let view = self.world.view();
        let f = self.filter(filter);
        Workspace::run(V::HAS_ELEVATION, |scratch, n| {
            let mut path = PathOutput::with_capacity(n);
            let result = view.query().find_path_from_to_any(
                start,
                &goals,
                f,
                QueryBudget(u32::MAX),
                scratch,
                &mut path,
            );
            let selected = result.selected_goal.ok_or(result.outcome)?;
            Ok((
                indices[selected],
                Planned {
                    path,
                    #[cfg(feature = "rollback")]
                    recipe: self.recipe(filter),
                },
            ))
        })
        .ok()
    }
}

// Keep the two facades identical, including origin conversion. Directions and
// normals never receive the translation applied to positions.
macro_rules! local_queries {
    ($point:ty, $wide:ident, $narrow:ident, $offset:ident, $path:ty) => {
        #[must_use]
        pub fn random_reachable_point(
            &self,
            center: $point,
            radius: f32,
            seed: u64,
        ) -> Option<$point> {
            self.random_reachable_point_with_filter(center, radius, seed, &self.filter)
        }
        /// Sample reachable ground inside the radius, including admitted directed landings.
        #[must_use]
        pub fn random_reachable_point_with_filter(
            &self,
            center: $point,
            radius: f32,
            seed: u64,
            filter: &NavQueryFilter,
        ) -> Option<$point> {
            let point = self.runtime.sample_in_radius(
                to_h(center.$wide() - self.$offset),
                radius,
                seed,
                filter,
            )?;
            Some((from_h(point) + self.$offset).$narrow())
        }
        /// Walk a displacement from a surface point, spending its length along the sheet.
        /// The returned visit list owns its storage. Steering borrows a worker-local
        /// slice instead. A start farther than 0.001 units from the sheet is invalid.
        #[must_use]
        pub fn move_along_surface(
            &self,
            start: $point,
            displacement: $point,
            mode: hodox::SurfaceMotionMode,
        ) -> Option<crate::NavSurfaceMotion<$point>> {
            self.move_along_surface_with_filter(start, displacement, mode, &self.filter)
        }
        #[must_use]
        pub fn move_along_surface_with_filter(
            &self,
            start: $point,
            displacement: $point,
            mode: hodox::SurfaceMotionMode,
            filter: &NavQueryFilter,
        ) -> Option<crate::NavSurfaceMotion<$point>> {
            let mut output = crate::NavSurfaceMotion::default();
            self.move_along_surface_into(start, displacement, mode, filter, &mut output)?;
            Some(output)
        }
        /// Reuse a walk's visit storage across queries. Once the worker and
        /// output have enough capacity, a walk needs no further allocations.
        /// Invalid requests return `None` and leave the previous walk intact.
        #[must_use]
        pub fn move_along_surface_into<'a>(
            &self,
            start: $point,
            displacement: $point,
            mode: hodox::SurfaceMotionMode,
            filter: &NavQueryFilter,
            output: &'a mut crate::NavSurfaceMotion<$point>,
        ) -> Option<&'a crate::NavSurfaceMotion<$point>> {
            let start = self
                .runtime
                .endpoint(to_h(start.$wide() - self.$offset), 0.001, filter)?;
            let point = |p| (from_h(p) + self.$offset).$narrow();
            self.runtime.walk(
                start,
                to_h(displacement.$wide()),
                mode,
                filter,
                |hit, visits| {
                    output.position = point(hit.location.point);
                    output.outcome = hit.outcome;
                    output.hit_wall = hit.hit_wall.map(|wall| wall.map(point));
                    output.wall_normal = hit.wall_normal.map(|v| from_h(v).$narrow());
                    output.remaining_distance = hit.remaining_distance as f32;
                    output.visited.clear();
                    output.visited.extend_from_slice(visits);
                },
            )?;
            Some(output)
        }
        #[must_use]
        pub fn distance_to_wall(
            &self,
            start: $point,
            max_radius: f32,
        ) -> Option<crate::NavWallDistance<$point>> {
            self.distance_to_wall_with_filter(start, max_radius, &self.filter)
        }
        #[must_use]
        pub fn distance_to_wall_with_filter(
            &self,
            start: $point,
            max_radius: f32,
            filter: &NavQueryFilter,
        ) -> Option<crate::NavWallDistance<$point>> {
            let hit = self
                .runtime
                .wall(to_h(start.$wide() - self.$offset), max_radius, filter)?;
            Some(crate::NavWallDistance {
                distance: hit.distance? as f32,
                point: (from_h(hit.point?) + self.$offset).$narrow(),
                normal: from_h(hit.normal?).$narrow(),
                surface: hit.surface?,
            })
        }
        /// Return the original index and route to the least costly admitted goal.
        #[must_use]
        pub fn find_path_to_any(
            &self,
            start: $point,
            goals: &[$point],
            max_snap_distance: f32,
        ) -> Option<(usize, $path)> {
            self.find_path_to_any_with_filter(start, goals, max_snap_distance, &self.filter)
        }
        /// Relabel authored triangles touching the closed world box, including
        /// masked parents. Return the number changed in this single publication.
        pub fn set_area_in_bounds(
            &mut self,
            min: $point,
            max: $point,
            area: crate::NavAreaId,
        ) -> Result<usize, NavQueryError> {
            let bounds = [min, max].map(|p| to_h(p.$wide() - self.$offset));
            let count = self.runtime.edit_areas(Some((bounds, area)))?;
            if count > 0 {
                self.areas_changed();
            }
            Ok(count)
        }
        /// Restore authored labels, including overrides on inactive variants.
        /// Returns zero without publishing if no faces were overridden.
        pub fn clear_area_overrides(&mut self) -> Result<usize, NavQueryError> {
            let count = self.runtime.edit_areas(None)?;
            if count > 0 {
                self.areas_changed();
            }
            Ok(count)
        }
    };
}
pub(crate) use local_queries;
