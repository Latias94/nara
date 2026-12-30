#![forbid(unsafe_code)]
//! Run with check_digest.py to include the host's optional rollback features.
use nara_app::{App, FixedTime};
use nara_gridmap_3d::prelude::*;
use nara_gridmap_3d_bridge::{GridMap3dPlugins, nav::GridMapNavBridgeConfig};
use nara_input::replay::CanonicalDigest;
use nara_nav::{TiledNavMesh3d, TiledNavMesh3dPlugin, rollback::NavCheckpoint3d};

fn digest() -> [u8; 32] {
    let mut app = App::new();
    let config = GridMapNavBridgeConfig::default();
    app.insert_resource(config.create_grid().unwrap()).unwrap();
    app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
        .unwrap();
    app.add_plugins(GridMap3dPlugins).unwrap();
    let mut map = GridMap3d::default();
    let id = PaletteId::new(1).unwrap();
    map.insert_palette_entry(GridPaletteEntry::new(id, "floor", GridBlockShape::Solid))
        .unwrap();
    GridMap3dPatch::new()
        .set_cell(&map, GridCellCoord::default(), GridCellValue::new(id))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    app.world_mut().unwrap().spawn((map, config));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(app.world().resource::<TiledNavMesh3d>().tile_count(), 1);
    let mut hash = CanonicalDigest::new("gridmap.nav.v1");
    NavCheckpoint3d::write_digest(app.world(), |_| None, &mut hash).unwrap();
    hash.finish()
}

#[test]
fn nav_rollback_digest_ignores_process_local_map_allocations() {
    let a = digest();
    for _ in 0..7 {
        drop(GridMap3d::default());
    }
    assert_eq!(a, digest());
}
