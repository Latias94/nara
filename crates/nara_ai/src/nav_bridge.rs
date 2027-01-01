//! Fixed projection of the committed navigation surface. The AI snapshot owns the cursor.
use crate::{AI_PLUGIN_ID, AiError, AiRuntime, AiSet, SpatialEdit};
use krisix::prelude::*;
use nara_app::{
    App, CoreStage, FixedSimSet, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, RollbackCompatibility,
};
use nara_ecs::{BevyError, IntoScheduleConfigs, Res, ResMut, Resource};
use nara_nav::{
    NavPublication,
    hodox::{self, NavView, SurfacePoint, verim::DVec3},
};
use std::{
    collections::{BTreeSet, VecDeque},
    num::NonZeroU16,
};

/// Fixed match configuration. Origin is the corner of cell (0,0) at the first
/// floor's elevation in source XYZ. Planar maps use XZ for XY. The attached
/// FlowConfig supplies width, height and floor count. Install one bridge per field.
#[derive(Resource, Clone, Copy, Debug)]
pub struct NavFlowGridMapping {
    pub origin: [f64; 3],
    pub cell_size: f64,
    pub floor_height: f64,
    pub open_cost: u8,
    pub portal_cost: NonZeroU16,
}
impl Default for NavFlowGridMapping {
    fn default() -> Self {
        Self {
            origin: [0.; 3],
            cell_size: 1.,
            floor_height: 3.,
            open_cost: 1,
            portal_cost: NonZeroU16::MIN,
        }
    }
}
type TileBounds<'a> = dyn Fn(hodox::identity::TileCoord) -> Option<[[f64; 2]; 2]> + 'a;
struct Source<'a> {
    id: u8,
    bounds: Option<&'a TileBounds<'a>>,
}
impl NavFlowGridMapping {
    fn cell(&self, s: &SpatialEdit<'_>, p: DVec3) -> Option<CellKey> {
        let [floor, row, col] = self.indices(p)?;
        s.flow.local_to_cell(floor, row, col)
    }

    fn indices(&self, p: DVec3) -> Option<[usize; 3]> {
        if !p.is_finite() {
            return None;
        }
        let [x, y, z] = self.origin;
        let (floor, row, col) = (
            ((p.y - y) / self.floor_height).round(),
            ((p.z - z) / self.cell_size).floor(),
            ((p.x - x) / self.cell_size).floor(),
        );
        const MAX_USIZE_EXCLUSIVE: f64 = (1u128 << usize::BITS) as f64;
        let indices = [floor, row, col];
        indices
            .iter()
            .all(|v| v.is_finite() && *v >= 0. && *v < MAX_USIZE_EXCLUSIVE)
            .then(|| indices.map(|v| v as usize))
    }

    // None requires a full raster. An empty range is known to miss the grid.
    fn tile_ranges(
        &self,
        bounds: Option<[[f64; 2]; 2]>,
        vertices: impl Iterator<Item = DVec3>,
        dimensions: [usize; 2],
    ) -> Option<[std::ops::Range<usize>; 2]> {
        let [min, max] = if let Some(bounds) = bounds {
            bounds
        } else {
            let mut min = [f64::INFINITY; 2];
            let mut max = [f64::NEG_INFINITY; 2];
            for p in vertices {
                if !p.is_finite() {
                    return None;
                }
                for (i, v) in [p.x, p.z].into_iter().enumerate() {
                    min[i] = min[i].min(v);
                    max[i] = max[i].max(v);
                }
            }
            [min, max]
        };
        let mut ranges = [0..0, 0..0];
        for (i, origin) in [self.origin[0], self.origin[2]].into_iter().enumerate() {
            let lo = min[i] - origin;
            let hi = max[i] - origin;
            if !lo.is_finite() || !hi.is_finite() || lo > hi {
                return None;
            }
            if hi >= 0. {
                const MAX_USIZE_EXCLUSIVE: f64 = (1u128 << usize::BITS) as f64;
                let index = |v: f64| {
                    let q = (v / self.cell_size).floor();
                    if !q.is_finite() || q >= MAX_USIZE_EXCLUSIVE {
                        usize::MAX
                    } else {
                        q.max(0.) as usize
                    }
                };
                let start = index(lo.max(0.)).min(dimensions[i]);
                let end = index(hi).saturating_add(1).min(dimensions[i]).max(start);
                ranges[i] = start..end;
            }
        }
        Some(ranges)
    }

    fn traversal_cost(&self, rate: f64) -> u8 {
        if !rate.is_finite() || rate <= 0. {
            return self.open_cost;
        }
        (f64::from(self.open_cost) * rate).round().clamp(1., 255.) as u8
    }

    fn project<V: SurfacePoint>(
        &self,
        rt: &mut AiRuntime,
        tick: Tick,
        source: Source<'_>,
        view: NavView<V>,
        filter: hodox::filter::NavQueryFilter,
        log: &VecDeque<NavPublication>,
    ) -> Result<(), AiError> {
        let Some(s) = rt.spatial() else { return Ok(()) };
        let cfg = s.flow.config();
        if !(self.origin.iter().all(|x| x.is_finite())
            && self.cell_size.is_finite()
            && self.cell_size > 0.
            && self.floor_height.is_finite()
            && self.floor_height > 0.
            && self.open_cost > 0
            && (V::HAS_ELEVATION || cfg.floors == 1))
        {
            return Err(AiError::InvalidConfiguration);
        }
        let next = log.back().map_or(0, |p| p.1 + 1);
        let cursor = s.nav_pub_next_seq();
        let mut full = s.navigation.source != source.id
            || cursor > next
            || log.front().is_some_and(|p| p.1 > cursor);
        if !full && cursor == next {
            return Ok(());
        }
        let _fp = verim::fp_guard::DeterministicFpGuard::enter();
        let mut tiles = BTreeSet::new();
        let mut links = false;
        for (_, _, changes, delta) in log.iter().filter(|p| p.1 >= cursor) {
            // Retired products, origin shifts and moved islands need their old coverage cleared too.
            full |= !changes.moved.is_empty()
                || (changes.tile_keys.is_empty() && changes.links.is_empty());
            tiles.extend(changes.tile_keys.iter().copied());
            links |= !delta.is_empty() || !changes.links.is_empty();
        }
        let mut s = rt.edit_spatial(tick)?;
        let [ox, oy, oz] = self.origin;
        let mut cells = BTreeSet::new();
        if !full {
            for (island, coord) in tiles {
                let Some(tile) = view.tile_on_island(island, coord) else {
                    full = true;
                    break;
                };
                let pose = view
                    .island(island)
                    .ok_or(AiError::InvalidConfiguration)?
                    .pose;
                let Some([columns, rows]) = self.tile_ranges(
                    source.bounds.and_then(|bounds| bounds(coord)),
                    tile.vertices()
                        .iter()
                        .map(|&v| pose.local_to_world(v).xyz()),
                    [cfg.width(), cfg.height()],
                ) else {
                    full = true;
                    break;
                };
                if columns.is_empty() {
                    continue;
                }
                for y in rows {
                    for x in columns.clone() {
                        cells.insert((y, x));
                    }
                }
            }
        }
        // Resolve the touched batch against the final directed graph, so removed,
        // masked and DrainOnly links cannot survive, even for coincident projections.
        if full || links || !cells.is_empty() {
            let mut portals = std::collections::BTreeMap::new();
            for id in view.regional_graph().portals().keys() {
                let hodox::PortalId::Link(crossing) = *id else {
                    continue;
                };
                let key = crossing.link;
                if view.policy(key) != Some(hodox::filter::OffMeshLinkPolicy::Open) {
                    continue;
                }
                let Some(link) = view.link(key) else { continue };
                let mut points = link.points;
                if crossing.reverse {
                    points.reverse();
                }
                if !filter.areas.contains(link.desc.area)
                    || ![crossing.from, crossing.to]
                        .into_iter()
                        .zip(points)
                        .all(|(key, point)| {
                            view.query()
                                .validate_location(hodox::SurfaceLocation { key, point }, filter)
                                .is_some()
                        })
                {
                    continue;
                }
                let [Some(a), Some(b)] = points.map(|v| self.cell(&s, v.xyz())) else {
                    continue;
                };
                if a != b {
                    portals.insert((a, b), self.portal_cost);
                }
            }
            s.replace_portals(portals)?;
        }
        let extent = V::from_xyz(DVec3::new(0., self.floor_height * 0.499999, 0.));
        let mut raster = |y: usize, x: usize| -> Result<(), AiError> {
            for layer in 0..usize::from(cfg.floors) {
                let point = V::from_xyz(DVec3::new(
                    ox + (x as f64 + 0.5) * self.cell_size,
                    oy + layer as f64 * self.floor_height,
                    oz + (y as f64 + 0.5) * self.cell_size,
                ));
                let cost = view
                    .query()
                    .nearest_surface(point, extent, filter)
                    .and_then(|hit| view.resolve_surface(hit.key))
                    .map_or(0, |face| {
                        // Zero is solid. Quantize the effective cooked or overridden
                        // cost in units of the configured open-cell price.
                        let rate = filter.effective_cost(face.area, face.tile.cooked_costs());
                        self.traversal_cost(rate)
                    });
                let cell = s
                    .flow
                    .local_to_cell(layer, y, x)
                    .ok_or(AiError::InvalidConfiguration)?;
                s.set_cost(cell, cost)?;
            }
            Ok(())
        };
        if full {
            for y in 0..cfg.height() {
                for x in 0..cfg.width() {
                    raster(y, x)?;
                }
            }
        } else {
            for (y, x) in cells {
                raster(y, x)?;
            }
        }
        // AiSet calls SpatialAiWorld::stage once, after these edits and before capture.
        s.consumed(source.id, next);
        Ok(())
    }
}
macro_rules! bridge {
    ($name:ident,$id:literal,$system:ident) => {
        #[derive(Default, Clone, Copy)]
        pub struct $name;
        impl Plugin for $name {
            fn declaration() -> &'static PluginDeclaration {
                static DECL: PluginDeclaration =
                    PluginDeclaration::new(PluginId::new($id), PluginCategory::Runtime)
                        .requires_plugins(&[AI_PLUGIN_ID])
                        .with_rollback_compatibility(RollbackCompatibility::Deterministic);
                &DECL
            }
            fn build(&self, app: &mut App) -> Result<(), PluginError> {
                app.init_resource::<NavFlowGridMapping>()?.add_systems(
                    CoreStage::FixedUpdate,
                    $system.after(FixedSimSet::NavPlan).before(AiSet),
                )?;
                Ok(())
            }
        }
    };
}
#[cfg(feature = "nav-2d")]
bridge!(NavSpatialBridge2dPlugin, "nara.ai.nav2d", project2);
#[cfg(feature = "nav-2d")]
fn project2(
    mapping: Res<NavFlowGridMapping>,
    time: Res<FixedTime>,
    rt: Option<ResMut<AiRuntime>>,
    nav: Res<nara_nav::NavMesh2dQuery>,
) -> Result<(), BevyError> {
    if let Some(mut rt) = rt {
        mapping
            .project(
                &mut rt,
                Tick(time.tick()),
                Source {
                    id: 1,
                    bounds: None,
                },
                nav.view(),
                nav.view_filter(),
                nav.publications(),
            )
            .map_err(BevyError::error)?
    }
    Ok(())
}
#[cfg(feature = "nav-3d")]
bridge!(NavSpatialBridge3dPlugin, "nara.ai.nav3d", project3);
#[cfg(feature = "nav-3d")]
fn project3(
    mapping: Res<NavFlowGridMapping>,
    time: Res<FixedTime>,
    rt: Option<ResMut<AiRuntime>>,
    nav: Option<Res<nara_nav::NavMesh3dQuery>>,
    grid: Option<Res<nara_nav::TiledNavMesh3d>>,
) -> Result<(), BevyError> {
    let Some(mut rt) = rt else { return Ok(()) };
    let tick = Tick(time.tick());
    if let Some(g) = grid
        .filter(|g| g.tile_count() > 0 || nav.as_ref().is_none_or(|q| q.view().tiles().is_empty()))
    {
        mapping.project(
            &mut rt,
            tick,
            Source {
                id: 3,
                bounds: Some(&|coord| {
                    let b = g.source_tile_bounds(nara_nav::NavTileCoord::new(coord.0, coord.1))?;
                    Some([b.min.as_dvec2().to_array(), b.max.as_dvec2().to_array()])
                }),
            },
            g.view(),
            g.view_filter(),
            g.publications(),
        )
    } else if let Some(q) = nav {
        mapping.project(
            &mut rt,
            tick,
            Source {
                id: 2,
                bounds: None,
            },
            q.view(),
            q.view_filter(),
            q.publications(),
        )
    } else {
        Err(AiError::InvalidConfiguration)
    }
    .map_err(BevyError::error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portal_endpoints_must_have_finite_nonnegative_indices() {
        let grid = NavFlowGridMapping::default();
        assert_eq!(grid.indices(DVec3::ZERO), Some([0; 3]));
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -3.] {
            for p in [
                DVec3::new(v, 0., 0.),
                DVec3::new(0., v, 0.),
                DVec3::new(0., 0., v),
            ] {
                assert_eq!(grid.indices(p), None);
            }
        }
        let tiny = NavFlowGridMapping {
            cell_size: 0.5,
            ..grid
        };
        assert_eq!(tiny.indices(DVec3::splat(f64::MAX)), None);
    }

    #[test]
    fn tiles_before_either_origin_axis_do_not_touch_cell_zero() {
        let grid = NavFlowGridMapping {
            origin: [2., 0., 3.],
            ..Default::default()
        };
        for max in [[1.9, 4.], [3., 2.9]] {
            let ranges = grid
                .tile_ranges(Some([[0.; 2], max]), std::iter::empty(), [4; 2])
                .unwrap();
            assert!(ranges.iter().any(|r| r.is_empty()));
        }
        assert_eq!(
            grid.tile_ranges(Some([[0.; 2], [2., 3.]]), std::iter::empty(), [4; 2]),
            Some([0..1, 0..1])
        );
    }

    #[test]
    fn empty_dirty_tile_needs_explicit_coverage_or_full_raster() {
        let grid = NavFlowGridMapping::default();
        let ranges = |bounds| grid.tile_ranges(bounds, std::iter::empty(), [4; 2]);
        assert_eq!(ranges(None), None);
        assert_eq!(ranges(Some([[1.; 2], [2.; 2]])), Some([1..3, 1..3]));
        assert_eq!(ranges(Some([[-2.; 2], [-1., f64::NAN]])), None);
    }

    #[test]
    fn invalid_surface_rates_keep_the_open_cost() {
        let grid = NavFlowGridMapping {
            open_cost: 7,
            ..Default::default()
        };
        for rate in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0., -1.] {
            assert_eq!(grid.traversal_cost(rate), 7);
        }
        assert_eq!(grid.traversal_cost(0.5), 4);
        assert_eq!(grid.traversal_cost(f64::MAX), 255);
    }
}
