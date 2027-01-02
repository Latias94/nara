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
type TileBounds<'a, V> = dyn Fn(
        hodox::identity::IslandId,
        hodox::identity::TileCoord,
        hodox::IslandPose<V>,
    ) -> Option<[[f64; 2]; 2]>
    + 'a;
struct Source<'a, V> {
    id: u8,
    bounds: Option<&'a TileBounds<'a, V>>,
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
        dimensions: [usize; 2],
    ) -> Option<[std::ops::Range<usize>; 2]> {
        let [min, max] = bounds?;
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
        source: Source<'_, V>,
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
                let Some(info) = view.island(island) else {
                    full = true;
                    break;
                };
                let Some([columns, rows]) = self.tile_ranges(
                    source
                        .bounds
                        .and_then(|bounds| bounds(island, coord, info.pose)),
                    [cfg.width(), cfg.height()],
                ) else {
                    full = true;
                    break;
                };
                if columns.is_empty() || rows.is_empty() {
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
fn static_grid_tile_bounds(
    grid: &nara_nav::TiledNavMesh3d,
    island: hodox::identity::IslandId,
    coord: hodox::identity::TileCoord,
    pose: hodox::IslandPose<DVec3>,
) -> Option<[[f64; 2]; 2]> {
    if island != hodox::identity::IslandId(0) || pose != hodox::IslandPose::default() {
        return None;
    }
    let b = grid.source_tile_bounds(nara_nav::NavTileCoord::new(coord.0, coord.1))?;
    Some([b.min.as_dvec2().to_array(), b.max.as_dvec2().to_array()])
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
                bounds: Some(&|island, coord, pose| {
                    static_grid_tile_bounds(&g, island, coord, pose)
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
            let ranges = grid.tile_ranges(Some([[0.; 2], max]), [4; 2]).unwrap();
            assert!(ranges.iter().any(|r| r.is_empty()));
        }
        assert_eq!(
            grid.tile_ranges(Some([[0.; 2], [2., 3.]]), [4; 2]),
            Some([0..1, 0..1])
        );
    }

    #[test]
    fn empty_dirty_tile_needs_explicit_coverage_or_full_raster() {
        let grid = NavFlowGridMapping::default();
        let ranges = |bounds| grid.tile_ranges(bounds, [4; 2]);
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

    fn grid_costs(world: &crate::SpatialAiWorld) -> Vec<(bool, u8)> {
        let cfg = world.flow.config();
        let mut out = Vec::with_capacity(usize::from(cfg.floors) * cfg.height() * cfg.width());
        for floor in 0..usize::from(cfg.floors) {
            for y in 0..cfg.height() {
                for x in 0..cfg.width() {
                    let cell = world.flow.local_to_cell(floor, y, x).unwrap();
                    out.push((
                        world.grid.is_open(cell),
                        world.flow.traversal_cost(cell).unwrap(),
                    ));
                }
            }
        }
        out
    }

    #[cfg(feature = "nav-2d")]
    #[test]
    fn planar_carve_shrink_clears_ghost_cells_and_matches_fresh_projection_and_rollback() {
        use nara_nav::{NavMesh2dAsset, NavMesh2dQuery, NavObstacle2d};
        use std::sync::Arc;

        let mapping = NavFlowGridMapping::default();
        let make_runtime = || {
            let mut rt = crate::tests::simple();
            rt.attach_spatial(crate::tests::spatial(1)).unwrap();
            rt.capture().unwrap();
            rt
        };
        let make_query = || {
            let asset = NavMesh2dAsset::new(
                vec![
                    [0.0, 0.0].into(),
                    [16.0, 0.0].into(),
                    [16.0, 16.0].into(),
                    [0.0, 16.0].into(),
                ],
                vec![[0, 1, 2], [0, 2, 3]],
            )
            .unwrap();
            NavMesh2dQuery::new(Arc::new(asset)).unwrap()
        };
        let project = |rt: &mut AiRuntime, tick: u64, nav: &NavMesh2dQuery| {
            mapping
                .project(
                    rt,
                    Tick(tick),
                    Source {
                        id: 1,
                        bounds: None,
                    },
                    nav.view(),
                    nav.view_filter(),
                    nav.publications(),
                )
                .unwrap();
        };

        let mut nav = make_query();
        let mut rt = make_runtime();
        project(&mut rt, 0, &nav);
        rt.step(
            Tick(0),
            &crate::AiReadView::default(),
            &mut crate::AiInputs::default(),
        )
        .unwrap();
        let pre_carve_lease = rt.checkpoint().unwrap();
        let pre_carve_costs = grid_costs(rt.spatial().unwrap());
        assert!(
            pre_carve_costs
                .iter()
                .all(|&(open, cost)| open && cost == 1)
        );

        // Carve the entire right half [8, 16] x [0, 16] so the post-carve polygon AABB shrinks
        // horizontally to x < 8.
        let obstacle = NavObstacle2d::rectangle(nara_core::Vec2::new(4.0, 8.0)).with_carve(true);
        let pose = nara_core::Affine2::from_translation(nara_core::Vec2::new(12.0, 8.0));
        assert!(nav.update_obstacles([(&obstacle, pose)]));
        let last_pub = nav.publications().back().unwrap();
        assert!(!last_pub.2.tile_keys.is_empty());
        assert!(last_pub.2.moved.is_empty());

        project(&mut rt, 1, &nav);
        rt.step(
            Tick(1),
            &crate::AiReadView::default(),
            &mut crate::AiInputs::default(),
        )
        .unwrap();
        let post_carve_costs = grid_costs(rt.spatial().unwrap());
        let post_carve_digest = rt.checkpoint().unwrap().simulation_digest();

        // Compare incremental projection bit-for-bit against a brand-new full projection.
        let mut fresh = make_runtime();
        project(&mut fresh, 1, &nav);
        let fresh_costs = grid_costs(fresh.spatial().unwrap());
        assert_eq!(post_carve_costs, fresh_costs);

        // Verify carved cells outside the shrunken polygon AABB flipped to solid (cost == 0)
        // while uncarved cells remain open (cost == 1).
        let s = rt.spatial().unwrap();
        for y in 0..16 {
            for x in 9..16 {
                let cell = s.flow.local_to_cell(0, y, x).unwrap();
                assert_eq!(
                    s.flow.traversal_cost(cell),
                    Some(0),
                    "ghost cell ({x}, {y})"
                );
                assert!(!s.grid.is_open(cell), "ghost wall ({x}, {y})");
            }
            for x in 0..6 {
                let cell = s.flow.local_to_cell(0, y, x).unwrap();
                assert_eq!(s.flow.traversal_cost(cell), Some(1), "open cell ({x}, {y})");
                assert!(s.grid.is_open(cell));
            }
        }

        // Removing the obstacle restores all cells matching a fresh projection.
        assert!(nav.update_obstacles(std::iter::empty()));
        project(&mut rt, 2, &nav);
        let mut fresh_restored = make_runtime();
        project(&mut fresh_restored, 2, &nav);
        assert_eq!(
            grid_costs(rt.spatial().unwrap()),
            grid_costs(fresh_restored.spatial().unwrap())
        );
        assert_eq!(grid_costs(rt.spatial().unwrap()), pre_carve_costs);

        // Rollback equivalence across the dynamic carve tick: restore to pre-carve anchor,
        // replay the exact carve publication, and confirm identical cells and simulation digest.
        rt.restore(&pre_carve_lease).unwrap();
        assert_eq!(grid_costs(rt.spatial().unwrap()), pre_carve_costs);
        let mut replayed_nav = make_query();
        assert!(replayed_nav.update_obstacles([(&obstacle, pose)]));
        project(&mut rt, 1, &replayed_nav);
        rt.step(
            Tick(1),
            &crate::AiReadView::default(),
            &mut crate::AiInputs::default(),
        )
        .unwrap();
        assert_eq!(grid_costs(rt.spatial().unwrap()), post_carve_costs);
        assert_eq!(
            rt.checkpoint().unwrap().simulation_digest(),
            post_carve_digest
        );
    }

    #[cfg(feature = "nav-3d")]
    #[test]
    fn tiled_3d_static_bounds_ignore_dynamic_islands_and_match_full_projection() {
        use hodox::{
            IslandPose3d, NavWorld,
            identity::{AgentProfile, IslandId, TileCoord, WallClearanceConvention},
            surface::NavTile3d,
        };
        use nara_nav::{
            NavMesh3dAsset, NavMeshTile3d, NavTileConfig, NavTileCoord, TiledNavMesh3d,
        };

        let tile_config = NavTileConfig {
            tile_size: 8.0,
            tile_border: 0.0,
            origin: nara_core::Vec2::ZERO,
            ..Default::default()
        };
        let mut tiled = TiledNavMesh3d::new(tile_config).unwrap();

        // Direct unit check on static_grid_tile_bounds: only IslandId(0) at identity pose gets
        // static grid tile bounds; any dynamic island or non-identity pose returns None.
        let coord0 = TileCoord(0, 0);
        assert_eq!(
            static_grid_tile_bounds(&tiled, IslandId(0), coord0, IslandPose3d::default()),
            Some([[0.0, 0.0], [8.0, 8.0]])
        );
        assert_eq!(
            static_grid_tile_bounds(&tiled, IslandId(1), coord0, IslandPose3d::default()),
            None
        );
        assert_eq!(
            static_grid_tile_bounds(
                &tiled,
                IslandId(0),
                coord0,
                IslandPose3d::new(DVec3::new(8.0, 0.0, 0.0), 0.0).unwrap()
            ),
            None
        );
        assert_eq!(
            static_grid_tile_bounds(
                &tiled,
                IslandId(0),
                coord0,
                IslandPose3d::new(DVec3::ZERO, 0.5).unwrap()
            ),
            None
        );

        let make_runtime = || {
            let mut rt = crate::tests::simple();
            rt.attach_spatial(crate::tests::spatial(1)).unwrap();
            rt.capture().unwrap();
            rt
        };
        let mapping = NavFlowGridMapping::default();

        // 1) Dynamic translated island on a Source backed by TiledNavMesh3d static_grid_tile_bounds:
        //    mounting, shrinking, and unmounting tiles at world [8, 12] x [0, 4] must update the
        //    transformed world cells (never clamping to static TileCoord(0,0) bounds [0, 8]^2).
        let rect_tile = |x0: f64, z0: f64, x1: f64, z1: f64| {
            let verts = vec![
                DVec3::new(x0, 0.0, z0),
                DVec3::new(x1, 0.0, z0),
                DVec3::new(x1, 0.0, z1),
                DVec3::new(x0, 0.0, z1),
            ];
            NavTile3d::from_triangles(
                verts,
                vec![[0, 1, 2], [0, 2, 3]],
                AgentProfile::humanoid_default(),
                WallClearanceConvention::SolidBoundary,
            )
            .unwrap()
        };

        let mut world = NavWorld::<DVec3>::new();
        let mut log = VecDeque::<NavPublication>::new();
        let mut seq = 0u64;
        let commit =
            |world: &mut NavWorld<DVec3>,
             log: &mut VecDeque<NavPublication>,
             seq: &mut u64,
             tick: u64,
             edit: &mut dyn FnMut(&mut hodox::NavTransaction<DVec3>)| {
                let mut tx = world.begin_transaction_at(tick);
                edit(&mut tx);
                let pub_entry = world.commit(tx).unwrap();
                log.push_back((tick, *seq, pub_entry.changes, pub_entry.delta));
                *seq += 1;
            };
        let filter = hodox::filter::NavQueryFilter::all(AgentProfile::humanoid_default());
        let project_world = |rt: &mut AiRuntime,
                             tick: u64,
                             world: &NavWorld<DVec3>,
                             log: &VecDeque<NavPublication>| {
            mapping
                .project(
                    rt,
                    Tick(tick),
                    Source {
                        id: 3,
                        bounds: Some(&|island, coord, pose| {
                            static_grid_tile_bounds(&tiled, island, coord, pose)
                        }),
                    },
                    world.view(),
                    filter,
                    log,
                )
                .unwrap();
        };

        commit(&mut world, &mut log, &mut seq, 0, &mut |tx| {
            tx.mount_tile(coord0, rect_tile(0.0, 0.0, 8.0, 8.0));
        });
        let mut rt = make_runtime();
        project_world(&mut rt, 0, &world, &log);

        // Mount dynamic island IslandId(1) translated by +8 on X and mount a local [0, 4]^2 tile
        // at TileCoord(0, 0) -> world footprint [8, 12] x [0, 4].
        let ship = IslandId(1);
        let ship_pose = IslandPose3d::new(DVec3::new(8.0, 0.0, 0.0), 0.0).unwrap();
        commit(&mut world, &mut log, &mut seq, 1, &mut |tx| {
            tx.mount_island(ship, ship_pose);
            tx.mount_tile_on_island(ship, coord0, rect_tile(0.0, 0.0, 4.0, 4.0));
        });
        project_world(&mut rt, 1, &world, &log);

        let mut fresh = make_runtime();
        project_world(&mut fresh, 1, &world, &log);
        assert_eq!(
            grid_costs(rt.spatial().unwrap()),
            grid_costs(fresh.spatial().unwrap())
        );
        let s = rt.spatial().unwrap();
        for y in 0..4 {
            for x in 8..12 {
                assert_eq!(
                    s.flow
                        .traversal_cost(s.flow.local_to_cell(0, y, x).unwrap()),
                    Some(1),
                    "dynamic island cell ({x}, {y}) should be open"
                );
            }
        }

        // Shrink the dynamic island tile from [0, 4]^2 to [0, 2]^2 (world [8, 10] x [0, 2]):
        // carved cells in [10..12, 0..4] and [8..12, 2..4] must return to 0.
        commit(&mut world, &mut log, &mut seq, 2, &mut |tx| {
            tx.mount_tile_on_island(ship, coord0, rect_tile(0.0, 0.0, 2.0, 2.0));
        });
        project_world(&mut rt, 2, &world, &log);
        let mut fresh_shrunk = make_runtime();
        project_world(&mut fresh_shrunk, 2, &world, &log);
        assert_eq!(
            grid_costs(rt.spatial().unwrap()),
            grid_costs(fresh_shrunk.spatial().unwrap())
        );
        let s = rt.spatial().unwrap();
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 1, 9).unwrap()),
            Some(1)
        );
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 1, 11).unwrap()),
            Some(0)
        );

        // Unmounting the dynamic island must clear all its cells without InvalidConfiguration.
        commit(&mut world, &mut log, &mut seq, 3, &mut |tx| {
            tx.unmount_island(ship);
        });
        project_world(&mut rt, 3, &world, &log);
        let mut fresh_unmounted = make_runtime();
        project_world(&mut fresh_unmounted, 3, &world, &log);
        assert_eq!(
            grid_costs(rt.spatial().unwrap()),
            grid_costs(fresh_unmounted.spatial().unwrap())
        );
        let s = rt.spatial().unwrap();
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 1, 9).unwrap()),
            Some(0)
        );

        // 2) End-to-end TiledNavMesh3d static tile shrink and removal: cells outside shrunken
        //    tile geometry and across removed tiles must clear cleanly matching fresh projection.
        let make_mesh_tile = |x0: f32, z0: f32, x1: f32, z1: f32| {
            NavMeshTile3d::new(
                NavMesh3dAsset::new(
                    vec![
                        nara_core::Vec3::new(x0, 0.0, z0),
                        nara_core::Vec3::new(x1, 0.0, z0),
                        nara_core::Vec3::new(x1, 0.0, z1),
                        nara_core::Vec3::new(x0, 0.0, z1),
                    ],
                    vec![[0, 1, 2], [0, 2, 3]],
                )
                .unwrap(),
            )
        };
        let project_tiled = |rt: &mut AiRuntime, tick: u64, g: &TiledNavMesh3d| {
            mapping
                .project(
                    rt,
                    Tick(tick),
                    Source {
                        id: 3,
                        bounds: Some(&|island, coord, pose| {
                            static_grid_tile_bounds(g, island, coord, pose)
                        }),
                    },
                    g.view(),
                    g.view_filter(),
                    g.publications(),
                )
                .unwrap();
        };

        tiled
            .insert_tile(NavTileCoord::new(0, 0), make_mesh_tile(0.0, 0.0, 8.0, 8.0))
            .unwrap();
        let mut tiled_rt = make_runtime();
        project_tiled(&mut tiled_rt, 0, &tiled);

        // Replace static tile (0, 0) with a smaller polygon [0, 4] x [0, 4].
        tiled
            .insert_tile(NavTileCoord::new(0, 0), make_mesh_tile(0.0, 0.0, 4.0, 4.0))
            .unwrap();
        project_tiled(&mut tiled_rt, 1, &tiled);
        let mut fresh_tiled_shrunk = make_runtime();
        project_tiled(&mut fresh_tiled_shrunk, 1, &tiled);
        assert_eq!(
            grid_costs(tiled_rt.spatial().unwrap()),
            grid_costs(fresh_tiled_shrunk.spatial().unwrap())
        );
        let s = tiled_rt.spatial().unwrap();
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 1, 1).unwrap()),
            Some(1)
        );
        assert_eq!(
            s.flow
                .traversal_cost(s.flow.local_to_cell(0, 6, 6).unwrap()),
            Some(0)
        );

        // Remove static tile (0, 0) completely.
        assert!(tiled.remove_tile(NavTileCoord::new(0, 0)).is_some());
        project_tiled(&mut tiled_rt, 2, &tiled);
        let mut fresh_tiled_empty = make_runtime();
        project_tiled(&mut fresh_tiled_empty, 2, &tiled);
        assert_eq!(
            grid_costs(tiled_rt.spatial().unwrap()),
            grid_costs(fresh_tiled_empty.spatial().unwrap())
        );
        assert!(
            grid_costs(tiled_rt.spatial().unwrap())
                .iter()
                .all(|&(open, cost)| !open && cost == 0)
        );
    }
}
