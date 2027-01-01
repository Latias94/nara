use super::{Arc, DVec3, OffMeshLinkId, Vec3, from_h};
use crate::tiled::{NavTileRevision, query::TiledCorridor};

/// Terrain-height waypoints and any off-mesh crossings between them.
#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3d {
    pub(super) points: Vec<Vec3>,
    pub(super) source_points: Arc<[DVec3]>,
    pub(super) suffix_lengths: Arc<[f64]>,
    pub(super) source_to_local: DVec3,
    pub(super) links: Vec<NavPathLink3d>,
    #[cfg(feature = "rollback")]
    pub(crate) recipe: Option<crate::runtime::Recipe<hodox::verim::DVec3>>,
    pub(crate) corridor: crate::runtime::LiveCorridor,
    pub(crate) sequence: u64,
    pub(super) surface_generation: Arc<()>,
    pub(super) tile_corridor: Vec<NavTileRevision>,
    pub(super) tiled: Option<TiledCorridor>,
}

impl NavPath3d {
    /// Convert a retained path into the new local coordinate basis after a world rebase.
    pub fn translate_origin(&mut self, translation: Vec3) {
        self.source_to_local += translation.as_dvec3();
        for (point, source) in self.points.iter_mut().zip(self.source_points.iter()) {
            *point = (*source + self.source_to_local).as_vec3();
        }
    }

    #[must_use]
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    pub(crate) fn first_face(&self) -> Option<hodox::identity::SurfaceKey> {
        self.corridor.current_surface()
    }

    pub(crate) fn waypoint(&self, index: usize) -> Option<DVec3> {
        self.source_points
            .get(index)
            .map(|&point| point + self.source_to_local)
    }

    pub(crate) fn active_link(&self, next: usize) -> Option<&NavPathLink3d> {
        let entry = next.checked_sub(1)?;
        let index = self
            .links
            .binary_search_by_key(&entry, |link| link.start_index)
            .ok()?;
        self.links.get(index)
    }

    pub(crate) fn route_distance(&self, next: usize, position: DVec3) -> f64 {
        self.source_points.get(next).map_or(0.0, |&point| {
            (position - self.source_to_local).distance(point) + self.suffix_lengths[next]
        })
    }

    /// The off-mesh segments, in travel order. Each uses two consecutive waypoints.
    #[must_use]
    pub fn links(&self) -> &[NavPathLink3d] {
        &self.links
    }

    /// Published revisions of the distinct tiles along the corridor, in first-visit order.
    #[must_use]
    pub fn tile_corridor(&self) -> &[NavTileRevision] {
        &self.tile_corridor
    }

    #[cfg(all(test, feature = "rollback"))]
    pub(crate) fn tiled(
        source_points: Vec<DVec3>,
        source_to_local: DVec3,
        identity: Arc<()>,
        corridor: Vec<NavTileRevision>,
        tiled: TiledCorridor,
        links: Vec<NavPathLink3d>,
    ) -> Self {
        Self {
            points: local_waypoints(&source_points, source_to_local),
            suffix_lengths: suffix_lengths(&source_points),
            source_points: source_points.into(),
            source_to_local,
            links,
            #[cfg(feature = "rollback")]
            recipe: None,
            corridor: Default::default(),
            sequence: 0,
            surface_generation: identity,
            tile_corridor: corridor,
            tiled: Some(tiled),
        }
    }

    pub(crate) fn belongs_to(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.surface_generation, identity)
    }

    pub(crate) fn tiled_corridor(&self) -> Option<&TiledCorridor> {
        self.tiled.as_ref()
    }
}

/// A directed off-mesh crossing in a returned path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPathLink3d {
    pub id: OffMeshLinkId,
    pub tag: u32,
    pub area: crate::NavAreaId,
    /// Index of the entry waypoint in [`NavPath3d::points`]. The exit is the next waypoint.
    pub start_index: usize,
    pub reverse: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3dResult {
    pub path: NavPath3d,
    /// The last waypoint is the closest reachable position to the requested goal.
    pub is_partial: bool,
}

impl NavPath3d {
    pub(crate) fn from_output(
        runtime: &crate::runtime::Runtime<hodox::verim::DVec3>,
        output: crate::runtime::Planned<hodox::verim::DVec3>,
        source_to_local: DVec3,
        surface_generation: Arc<()>,
        revision: impl Fn(OffMeshLinkId) -> Option<u64>,
    ) -> Option<Self> {
        let mut points = Vec::new();
        let mut links = Vec::new();
        for step in output.path.steps {
            match step {
                hodox::NavPathStep::Surface(p) => {
                    let p = from_h(p);
                    // A live pull can start a fraction of a float ULP before a turn.
                    // Merge only projection noise, preserving that last precise step.
                    if points
                        .last()
                        .is_none_or(|q: &DVec3| q.as_vec3() != p.as_vec3() || q.distance(p) > 1e-9)
                    {
                        points.push(p)
                    }
                }
                hodox::NavPathStep::OffMeshLink {
                    id: key,
                    start,
                    end,
                    tag,
                    ..
                } => {
                    let (id, reverse, area) = runtime.marker(key, start)?;
                    let p = from_h(start);
                    if points.last() != Some(&p) {
                        points.push(p);
                    }
                    links.push(NavPathLink3d {
                        id,
                        tag,
                        area,
                        reverse,
                        revision: revision(id)?,
                        start_index: points.len() - 1,
                    });
                    points.push(from_h(end));
                }
            }
        }
        Some(Self {
            points: local_waypoints(&points, source_to_local),
            suffix_lengths: suffix_lengths(&points),
            source_points: points.into(),
            source_to_local,
            links,
            #[cfg(feature = "rollback")]
            recipe: Some(output.recipe),
            corridor: output.path.corridor.into(),
            sequence: runtime.history.seq,
            surface_generation,
            tile_corridor: Vec::new(),
            tiled: None,
        })
    }
    pub(crate) fn set_tiles(&mut self, revisions: Vec<NavTileRevision>, corridor: TiledCorridor) {
        self.tile_corridor = revisions;
        self.tiled = Some(corridor);
    }
}

pub(super) fn suffix_lengths(points: &[DVec3]) -> Arc<[f64]> {
    let mut lengths = vec![0.0; points.len()];
    for (index, pair) in points.windows(2).enumerate().rev() {
        lengths[index] = pair[0].distance(pair[1]) + lengths[index + 1];
    }
    lengths.into()
}

pub(super) fn local_waypoints(points: &[DVec3], source_to_local: DVec3) -> Vec<Vec3> {
    points
        .iter()
        .map(|point| (*point + source_to_local).as_vec3())
        .collect()
}
