use std::sync::Arc;
use std::{mem::size_of, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, Handle, ImportedProductId, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource, load_asset_product_sync, reload_asset_product_sync,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::Vec3;
use nara_ecs::Mut;
use nara_scene::{
    FloatingOrigin3d,
    spatial::{Spatial3dPlugin, Transform3d},
};

use super::*;
use crate::{
    Nav3dPlugin, NavAgent3d, NavAreaId, NavQueryError, OffMeshLink3d,
    filter::DEFAULT_AREA_COSTS,
    query::{Carve, LinkDeclaration},
};

const TAKEOFF: Vec3 = Vec3::new(1.5, 0.0, 0.5);
const LANDING: Vec3 = Vec3::new(5.5, 0.0, 0.5);
const GOAL: Vec3 = Vec3::new(6.5, 0.0, 0.5);

fn product() -> AssetProductRef {
    AssetProductRef::new(
        "0193a100-1111-7000-8000-000000000041".parse().unwrap(),
        ImportedProductId::parse_subproduct("011a8cc0-343a-4b95-8adb-3aa6d81977ed").unwrap(),
    )
}

fn islands(tag: u32) -> NavMesh3dAsset {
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
    NavMesh3dAsset::new(vertices, vec![[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]])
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
        [(product, NpakEntryKind::NavMesh3d)],
    )
}

fn bound_app(product: AssetProductRef, mesh: &NavMesh3dAsset) -> (App, Handle<NavMesh3dAsset>) {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.set_asset_source(source(product, &mesh.encode_cooked()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<NavMesh3dAsset>(world, product).unwrap();
    world.resource_scope(|world, mut query: Mut<NavMesh3dQuery>| {
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<NavMesh3dAsset>>();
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
    let query = app.world().resource::<NavMesh3dQuery>();
    let binding = query.asset_binding().unwrap();
    assert_eq!(binding.target, NavBindingTarget::Product(product));
    let old_revision = binding.last_accepted_revision.clone().unwrap();
    let old_path = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    let old_link = old_path.links()[0];
    assert_eq!(old_link.tag, 10);

    let other_query = NavMesh3dQuery::new(Arc::new(initial)).unwrap();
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
        reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap_err();
    assert!(error.to_string().contains("off-mesh link 0"), "{error}");
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(
        query
            .asset_binding()
            .unwrap()
            .last_accepted_revision
            .as_ref(),
        Some(&old_revision)
    );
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
        reload_asset_product_sync::<NavMesh3dAsset>(world, product).unwrap(),
        handle
    );
    let new_revision = world
        .resource::<Assets<NavMesh3dAsset>>()
        .slot_revision(handle);
    assert_ne!(old_revision, new_revision);
    app.step_fixed(step).unwrap();
    assert_eq!(
        app.world().get::<Transform3d>(walker).unwrap().translation,
        crossed
    );
    assert!(!app.world().get::<NavAgent3d>(walker).unwrap().has_path());

    let world = app.world_mut().unwrap();
    let mut query = world.resource_mut::<NavMesh3dQuery>();
    assert_eq!(
        query
            .asset_binding()
            .unwrap()
            .last_accepted_revision
            .as_ref(),
        Some(&new_revision)
    );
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
    let mut query = world.resource_mut::<NavMesh3dQuery>();
    let mut filter = query.filter().clone();
    filter.set_area_cost(NavAreaId(4), 2.0).unwrap();
    query.set_filter(filter.clone());
    let old_path = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    let old_revision = query
        .asset_binding()
        .unwrap()
        .last_accepted_revision
        .as_ref()
        .unwrap()
        .clone();
    assert!(query.set_carves(vec![Carve {
        base: LANDING.as_dvec3(),
        radius: 0.2,
        height: 1.0
    }]));
    let removed = world
        .resource_mut::<Assets<NavMesh3dAsset>>()
        .remove(handle)
        .unwrap();
    world.resource_scope(|world, mut query: Mut<NavMesh3dQuery>| {
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<NavMesh3dAsset>>();
        assert!(matches!(
            query.refresh_from_assets(product, server, assets),
            Err(NavMeshError::NotResident(reference)) if reference == product
        ));
        assert_eq!(
            query
                .asset_binding()
                .unwrap()
                .last_accepted_revision
                .as_ref(),
            Some(&old_revision)
        );
    });
    world
        .resource_mut::<Assets<NavMesh3dAsset>>()
        .insert(handle, removed);
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMesh3dQuery>();
    let new_revision = query
        .asset_binding()
        .unwrap()
        .last_accepted_revision
        .as_ref()
        .unwrap();
    assert!(!old_revision.same_generation(new_revision));
    assert!(!query.is_path_current(&old_path));
    assert_eq!(query.filter(), &filter);
    assert!(query.find_path(TAKEOFF, GOAL, 0.0).is_none());
}

#[test]
fn binding_a_new_query_and_reloading_at_an_existing_offset_are_idempotent() {
    let product = product();
    let (mut app, _) = bound_app(product, &islands(10));
    app.add_plugin(Spatial3dPlugin).unwrap();
    let shift = Vec3::new(50_000.0, 6.0, 0.0);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform3d::from_translation(shift)));
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    world.insert_resource(NavMesh3dQuery::default());
    world.resource_scope(|world, mut query: Mut<NavMesh3dQuery>| {
        let server = world.resource::<AssetServer>();
        let assets = world.resource::<Assets<NavMesh3dAsset>>();
        assert!(query.refresh_from_assets(product, server, assets).unwrap());
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMesh3dQuery>();
    let path = query.find_path(TAKEOFF - shift, GOAL - shift, 0.0).unwrap();
    assert_eq!(path.links()[0].tag, 10);

    app.set_asset_source(source(product, &islands(20).encode_cooked()))
        .unwrap();
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let query = app.world().resource::<NavMesh3dQuery>();
    let updated = query.find_path(TAKEOFF - shift, GOAL - shift, 0.0).unwrap();
    assert_eq!(updated.points().last(), Some(&(GOAL - shift)));
    assert_eq!(updated.links()[0].tag, 20);
    assert!(!query.is_path_current(&path));
}

#[test]
fn a_published_link_declaration_round_trips_as_a_duplicate_after_rebasing() {
    let mesh = islands(10);
    let link = OffMeshLink3d {
        start: TAKEOFF + Vec3::X * 0.002,
        end: LANDING + Vec3::X * 0.002,
        bidirectional: true,
        ..mesh.off_mesh_links().next().unwrap()
    };
    let mesh = mesh
        .with_navigation(
            vec![NavAreaId(0); 4],
            DEFAULT_AREA_COSTS,
            vec![LinkDeclaration {
                link,
                max_snap_distance: 0.01,
            }],
        )
        .unwrap();
    let mut query = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    query.set_source_to_local(glam::DVec3::new(-50_000.0, 0.0, 0.0));
    let published = query.mesh().unwrap().off_mesh_links().next().unwrap();
    assert_ne!(published.start.x + 50_000.0, link.start.x);
    assert_eq!(
        query.add_off_mesh_link(published, 0.01),
        Err(NavQueryError::DuplicateLink)
    );
    let reversed = OffMeshLink3d {
        start: published.end,
        end: published.start,
        ..published
    };
    assert_eq!(
        query.add_off_mesh_link(reversed, 0.01),
        Err(NavQueryError::DuplicateLink)
    );
    let different_tag = OffMeshLink3d {
        tag: 11,
        ..published
    };
    let added = query.add_off_mesh_link(different_tag, 0.01).unwrap();
    assert!(query.remove_off_mesh_link(added));
    assert!(query.add_off_mesh_link(different_tag, 0.01).is_ok());
}
