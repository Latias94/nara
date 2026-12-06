use std::{mem::size_of, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, Handle, ImportedProductId, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource, load_asset_product_sync, reload_asset_product_sync,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::Vec3;
use nara_ecs::Mut;
use nara_scene::spatial::Transform3d;

use super::*;
use crate::{
    Nav3dPlugin, NavAgent3d, NavAreaId, OffMeshLink3d,
    query::{Carve, DEFAULT_AREA_COSTS, LinkDeclaration},
};

const TAKEOFF: Vec3 = Vec3::new(1.5, 0.0, 0.5);
const LANDING: Vec3 = Vec3::new(5.5, 0.0, 0.5);
const GOAL: Vec3 = Vec3::new(6.5, 0.0, 0.5);

fn product() -> AssetProductRef {
    AssetProductRef::new(
        "0193a100-1111-7000-8000-000000000041".parse().unwrap(),
        ImportedProductId::parse_subproduct("011a8cc0-343a-4b95-8adb-3aa6d81977ed").unwrap(),
    )
    .unwrap()
}

fn islands(tag: u32) -> NavMeshAsset {
    let vertices = [0.0, 5.0]
        .into_iter()
        .flat_map(|x| {
            [
                Vec3::new(x, 0.0, 0.0),
                Vec3::new(x + 2.0, 0.0, 0.0),
                Vec3::new(x + 2.0, 0.0, 2.0),
                Vec3::new(x, 0.0, 2.0),
            ]
        })
        .collect();
    NavMeshAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]])
        .unwrap()
        .with_navigation(
            vec![NavAreaId(0); 4],
            DEFAULT_AREA_COSTS,
            vec![LinkDeclaration {
                link: OffMeshLink3d {
                    start: TAKEOFF,
                    end: LANDING,
                    bidirectional: false,
                    area: NavAreaId(4),
                    cost_multiplier: 1.0,
                    tag,
                },
                max_snap_distance: 0.0,
            }],
        )
        .unwrap()
}

fn source(product: AssetProductRef, bytes: &[u8]) -> RuntimeAssetSource {
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_product_path(product), bytes).unwrap();
    RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Cooked,
        files,
        [(product, NpakEntryKind::NavMesh)],
    )
}

fn bound_app(product: AssetProductRef, mesh: &NavMeshAsset) -> (App, Handle<NavMeshAsset>) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.set_asset_source(source(product, &mesh.encode_cooked()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<NavMeshAsset>(world, product).unwrap();
    world.resource_scope(|world, mut query: Mut<NavMeshQuery>| {
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<NavMeshAsset>>();
        assert!(query.refresh_from_assets(product, server, assets).unwrap());
        assert!(!query.refresh_from_assets(product, server, assets).unwrap());
    });
    (app, handle)
}

#[test]
fn runtime_reload_preserves_last_good_link_and_invalidates_handles_on_commit() {
    let product = product();
    let initial = islands(10);
    let (mut app, handle) = bound_app(product, &initial);
    let query = app.world().resource::<NavMeshQuery>();
    let (bound_product, old_revision) = query.asset_binding().unwrap();
    assert_eq!(bound_product, product);
    let old_revision = old_revision.clone();
    let old_path = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    let old_link = old_path.links()[0];
    assert_eq!(old_link.tag, 10);

    let other_query = NavMeshQuery::new(Arc::new(initial)).unwrap();
    assert!(!other_query.is_path_current(&old_path));
    assert_ne!(
        other_query.find_path(TAKEOFF, GOAL, 0.0).unwrap().links()[0].id,
        old_link.id
    );

    let replacement = islands(20).encode_cooked();
    let mut bad_link = replacement.clone();
    let start_x = bad_link.len() - 11 * size_of::<u32>();
    bad_link[start_x..start_x + 4].copy_from_slice(&100.0_f32.to_le_bytes());
    app.set_asset_source(source(product, &bad_link)).unwrap();
    let error =
        reload_asset_product_sync::<NavMeshAsset>(app.world_mut().unwrap(), product).unwrap_err();
    assert!(error.to_string().contains("off-mesh link 0"), "{error}");
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMeshQuery>();
    assert_eq!(query.asset_binding(), Some((product, &old_revision)));
    assert!(query.is_path_current(&old_path));

    let walker = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_translation(TAKEOFF),
            NavAgent3d::autonomous(GOAL).with_auto_repath(false),
        ))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    let crossed = app.world().get::<Transform3d>(walker).unwrap().translation;
    assert!(crossed.x > TAKEOFF.x);
    assert!(app.world().get::<NavAgent3d>(walker).unwrap().has_path());

    app.set_asset_source(source(product, &replacement)).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        reload_asset_product_sync::<NavMeshAsset>(world, product).unwrap(),
        handle
    );
    let new_revision = world
        .resource::<Assets<NavMeshAsset>>()
        .slot_revision(handle);
    assert_ne!(old_revision, new_revision);
    app.step_fixed(step).unwrap();
    assert_eq!(
        app.world().get::<Transform3d>(walker).unwrap().translation,
        crossed
    );
    assert!(!app.world().get::<NavAgent3d>(walker).unwrap().has_path());

    let world = app.world_mut().unwrap();
    let mut query = world.resource_mut::<NavMeshQuery>();
    assert_eq!(query.asset_binding(), Some((product, &new_revision)));
    assert!(!query.is_path_current(&old_path));
    assert!(!query.remove_off_mesh_link(old_link.id));
    let current = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    assert!(query.is_path_current(&current));
    assert_eq!(current.links()[0].tag, 20);
    assert_ne!(current.links()[0].id, old_link.id);
    assert!(query.remove_off_mesh_link(current.links()[0].id));
    assert!(!query.is_path_current(&current));
}

#[test]
fn reinserted_slot_reapplies_carves_and_preserves_filter_overrides() {
    let product = product();
    let initial = islands(10);
    let (mut app, handle) = bound_app(product, &initial);
    let world = app.world_mut().unwrap();
    let mut query = world.resource_mut::<NavMeshQuery>();
    let mut filter = query.filter().clone();
    filter.set_area_cost(NavAreaId(4), 2.0).unwrap();
    query.set_filter(filter.clone());
    let old_path = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    let old_revision = query.asset_binding().unwrap().1.clone();
    assert!(query.set_carves(vec![Carve {
        base: LANDING,
        radius: 0.2,
        height: 1.0
    }]));
    let removed = world
        .resource_mut::<Assets<NavMeshAsset>>()
        .remove(handle)
        .unwrap();
    world.resource_scope(|world, mut query: Mut<NavMeshQuery>| {
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<NavMeshAsset>>();
        assert!(matches!(
            query.refresh_from_assets(product, server, assets),
            Err(NavMeshError::NotResident(reference)) if reference == product
        ));
        assert_eq!(query.asset_binding(), Some((product, &old_revision)));
    });
    world
        .resource_mut::<Assets<NavMeshAsset>>()
        .insert(handle, removed);
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMeshQuery>();
    let new_revision = query.asset_binding().unwrap().1;
    assert!(!old_revision.same_generation(new_revision));
    assert!(!query.is_path_current(&old_path));
    assert_eq!(query.filter(), &filter);
    assert!(query.find_path(TAKEOFF, GOAL, 0.0).is_none());
}
