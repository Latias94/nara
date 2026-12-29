use std::sync::Arc;
use std::time::Duration;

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
    spatial::{SpatialPlugin, Transform},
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
    let old_revision = binding.last_accepted_revision.unwrap();
    let old_path = query.find_path(TAKEOFF, GOAL, 0.0).unwrap();
    let old_link = old_path.links()[0];
    assert_eq!(old_link.tag, 10);

    let other_query = NavMesh3dQuery::new(Arc::new(initial)).unwrap();
    assert!(!other_query.is_path_current(&old_path));
    assert_ne!(
        other_query.find_path(TAKEOFF, GOAL, 0.0).unwrap().links()[0].id,
        old_link.id
    );

    let replacement = islands(20);
    let mut bad_link = replacement.bundle().clone();
    bad_link.links.values_mut().next().unwrap().start[0] = 100.;
    let bad_link = bad_link.encode().unwrap();
    let replacement = replacement.encode_cooked();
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
            Transform::from_translation(TAKEOFF),
            NavAgent3d::autonomous(GOAL).with_auto_repath(false),
        ))
        .id();
    let step = Duration::from_millis(50);
    app.step_fixed(step).unwrap();
    let crossed = app.world().get::<Transform>(walker).unwrap().translation;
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
        app.world().get::<Transform>(walker).unwrap().translation,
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
        .unwrap();
    assert!(query.set_carves(vec![Carve {
        local: false,
        center: LANDING.as_dvec3() + glam::DVec3::Y * 0.5,
        half: glam::DVec3::new(0.2, 0.5, 0.2),
        yaw: None,
        island: Default::default()
    }]));
    assert!(!query.is_path_current(&old_path));
    assert!(query.pull_funnel(&old_path).is_none());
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
    app.add_plugin(SpatialPlugin).unwrap();
    let shift = Vec3::new(50_000.0, 6.0, 0.0);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_translation(shift)));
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

#[test]
fn platform_docks_drains_and_retains_identity_across_reload_and_rebase() {
    use crate::{NavLinkAnchor, NavTraversalKind, OffMeshLinkPolicy};
    let product = product();
    let (mut app, _) = bound_app(product, &islands(10));
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let platform = world.spawn(Transform::from_translation(LANDING)).id();
    let rider = world
        .spawn((
            Transform::from_translation(TAKEOFF),
            NavAgent3d::autonomous(GOAL)
                .with_radius(0.)
                .with_max_snap_distance(0.1),
        ))
        .id();
    let mut nav = world.resource_mut::<NavMesh3dQuery>();
    let id = nav.off_mesh_link_ids()[0];
    nav.set_off_mesh_link_kind(id, NavTraversalKind::MovingPlatform);
    nav.set_off_mesh_link_anchors(
        id,
        NavLinkAnchor::World(TAKEOFF),
        NavLinkAnchor::EntityLocal {
            entity: platform,
            offset: Vec3::Z * 0.25,
        },
    );
    assert!(nav.find_path(TAKEOFF, GOAL, 0.).is_none());
    let step = Duration::from_millis(50);
    let agent = |app: &App| app.world().get::<NavAgent3d>(rider).unwrap().clone();
    let submit = |app: &mut App, progress, point| {
        app.world_mut()
            .unwrap()
            .resource_scope(|world, nav: Mut<NavMesh3dQuery>| {
                let result = world
                    .get_mut::<NavAgent3d>(rider)
                    .unwrap()
                    .submit_traversal_progress(&nav, id, progress, point)?;
                world.get_mut::<Transform>(rider).unwrap().translation = result;
                Ok::<_, NavQueryError>(result)
            })
    };
    app.step_fixed(step).unwrap();
    let request = agent(&app).traversal_request().unwrap();
    assert_eq!(
        (request.kind, request.progress),
        (NavTraversalKind::MovingPlatform, 0.)
    );
    assert_eq!(request.end, LANDING + Vec3::Z * 0.25);
    let version = app
        .world()
        .resource::<NavMesh3dQuery>()
        .off_mesh_link_revision(id);
    assert_eq!(submit(&mut app, 0.1, TAKEOFF), Ok(TAKEOFF));
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<NavMesh3dQuery>()
        .set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    world.get_mut::<Transform>(platform).unwrap().translation.x += 0.00001;
    let waiter = world
        .spawn((
            Transform::from_translation(TAKEOFF),
            NavAgent3d::autonomous(GOAL).with_radius(0.),
        ))
        .id();
    app.step_fixed(step).unwrap();
    assert_eq!(
        version,
        app.world()
            .resource::<NavMesh3dQuery>()
            .off_mesh_link_revision(id)
    );
    let between = Vec3::new(3., 2., 0.5);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .translation = between;
    app.step_fixed(step).unwrap();
    assert_eq!(
        agent(&app).traversal_request().unwrap().end,
        between + Vec3::Z * 0.25
    );
    assert_eq!(submit(&mut app, 0.5, between), Ok(between));
    let snapshot = agent(&app).off_mesh_link_snapshot().unwrap();
    let mut restored = NavAgent3d::autonomous(GOAL);
    assert_eq!(
        restored.resume_off_mesh_link_snapshot_on_query(app.world().resource(), snapshot),
        Ok(between)
    );
    assert_eq!(
        restored.traversal_request(),
        agent(&app).traversal_request()
    );
    assert_eq!(
        submit(&mut app, 1., between),
        Err(NavQueryError::LinkUnavailable)
    );
    assert!(
        app.world()
            .get::<NavAgent3d>(waiter)
            .unwrap()
            .traversal_request()
            .is_none()
    );
    let dock = LANDING + Vec3::X * 0.5;
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(platform)
        .unwrap()
        .translation = dock;
    app.step_fixed(step).unwrap();
    let exit = dock + Vec3::Z * 0.25;
    assert_eq!(agent(&app).traversal_request().unwrap().end, exit);
    let revision = app
        .world()
        .resource::<NavMesh3dQuery>()
        .off_mesh_link_revision(id);
    assert!(revision > version);
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    let shift = Vec3::new(50_000., 0., 0.);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(step).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(
        nav.off_mesh_link_policy(id),
        Some(OffMeshLinkPolicy::DrainOnly)
    );
    assert_eq!(nav.off_mesh_link_revision(id), revision);
    let crossing = agent(&app).traversal_request().unwrap();
    assert_eq!(
        (crossing.start, crossing.end, crossing.progress),
        (TAKEOFF - shift, exit - shift, 0.5)
    );
    assert_eq!(
        agent(&app).off_mesh_link_snapshot().unwrap().position,
        (between - shift).as_dvec3()
    );
    assert_eq!(submit(&mut app, 1., between - shift), Ok(exit - shift));
    app.step_fixed(step).unwrap();
    assert!(agent(&app).traversal_request().is_none());
    assert!(app.world().get::<Transform>(rider).unwrap().translation.x > (exit - shift).x);
}

fn shifted_bridge(spec: OffMeshLink3d) -> OffMeshLink3d {
    OffMeshLink3d {
        start: spec.start + Vec3::Z,
        end: spec.end + Vec3::Z,
        ..spec
    }
}

#[test]
fn repeated_conflicting_moves_keep_unavailable_and_policy_until_recovery() {
    use crate::{NavLinkAnchor::World, OffMeshLinkPolicy};
    let mesh = islands(12);
    let other = shifted_bridge(mesh.off_mesh_links().next().unwrap());
    let mut nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let id = nav.off_mesh_link_ids()[0];
    let occupied = nav.add_off_mesh_link(other, 0.).unwrap();
    nav.set_off_mesh_link_policy(occupied, OffMeshLinkPolicy::Closed);
    nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::DrainOnly);
    nav.set_off_mesh_link_anchors(id, World(other.start), World(other.end));
    assert!(nav.update_link_anchors(|_, _| None));
    assert_eq!(
        nav.off_mesh_link_policy(id),
        Some(OffMeshLinkPolicy::DrainOnly)
    );
    nav.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open);
    for _ in 0..3 {
        assert!(!nav.update_link_anchors(|_, _| None));
        assert!(nav.find_path(TAKEOFF, GOAL, 0.).is_none());
    }
    nav.remove_off_mesh_link(occupied);
    assert!(nav.update_link_anchors(|_, _| None));
    assert_eq!(
        nav.find_path(other.start, other.end, 0.).unwrap().links()[0].id,
        id
    );
}

#[test]
fn standalone_identical_links_exchange_docks_in_one_sample() {
    use crate::NavLinkAnchor::World;
    let mesh = islands(14);
    let original = mesh.off_mesh_links().next().unwrap();
    let other = shifted_bridge(original);
    let mut nav = NavMesh3dQuery::new(Arc::new(mesh)).unwrap();
    let a = nav.off_mesh_link_ids()[0];
    let b = nav.add_off_mesh_link(other, 0.).unwrap();
    for (id, spec) in [(a, other), (b, original)] {
        nav.set_off_mesh_link_anchors(id, World(spec.start), World(spec.end));
    }
    assert!(nav.update_link_anchors(|_, _| None));
    for (id, spec) in [(a, other), (b, original)] {
        assert_eq!(
            nav.find_path(spec.start, spec.end, 0.).unwrap().links()[0].id,
            id
        );
    }
}

#[test]
fn reload_restores_moving_baked_dock_before_runtime_registration() {
    use crate::{NavLinkAnchor::World, OffMeshLinkPolicy};
    let mesh = islands(13);
    let original = mesh.off_mesh_links().next().unwrap();
    let moved = shifted_bridge(original);
    let product = product();
    let (mut app, _) = bound_app(product, &mesh);
    let (baked, runtime) = {
        let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
        let baked = nav.off_mesh_link_ids()[0];
        nav.set_off_mesh_link_anchors(baked, World(moved.start), World(moved.end));
        nav.update_link_anchors(|_, _| None);
        let runtime = nav.add_off_mesh_link(original, 0.).unwrap();
        nav.set_off_mesh_link_policy(runtime, OffMeshLinkPolicy::DrainOnly);
        (baked, runtime)
    };
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(nav.off_mesh_link_ids(), [baked, runtime]);
    assert_eq!(
        nav.off_mesh_link_policy(runtime),
        Some(OffMeshLinkPolicy::DrainOnly)
    );
    assert_eq!(
        nav.find_path(moved.start, moved.end, 0.).unwrap().links()[0].id,
        baked
    );
}

#[cfg(feature = "rollback")]
#[test]
fn world_anchors_keep_source_precision_and_participate_in_checkpoint_equality() {
    use crate::NavLinkAnchor::World;
    use glam::DVec3;
    let mut nav = NavMesh3dQuery::new(Arc::new(islands(11))).unwrap();
    let id = nav.off_mesh_link_ids()[0];
    let [start, end] = [TAKEOFF, LANDING].map(|p| p + Vec3::X * 0.002);
    nav.set_off_mesh_link_anchors(id, World(start), World(end));
    nav.update_link_anchors(|_, _| None);
    let expected = nav.clone();
    let before = nav.find_path(start, end, 0.).unwrap();
    for x in [-16_777_216., 0., 50_000., 0.] {
        nav.set_source_to_local(DVec3::X * x);
        assert!(!nav.update_link_anchors(|_, _| None));
    }
    assert_eq!(
        nav.find_path(start, end, 0.).unwrap().points(),
        before.points()
    );
    assert!(nav.checkpoint_eq(&expected));
    nav.motions.get_mut(&id).unwrap().last = None;
    assert!(!nav.checkpoint_eq(&expected));
}

#[test]
fn reload_never_revives_a_retired_authored_handle() {
    let product = product();
    let (mut app, _) = bound_app(product, &islands(13));
    let retired = app.world().resource::<NavMesh3dQuery>().off_mesh_link_ids()[0];
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<NavMesh3dQuery>()
            .remove_off_mesh_link(retired)
    );
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert_eq!(nav.off_mesh_link_policy(retired), None);
    assert_ne!(
        nav.find_path(TAKEOFF, GOAL, 0.).unwrap().links()[0].id,
        retired
    );
}

#[test]
fn standalone_manual_linear_refreshes_exit_before_spending_distance() {
    use crate::NavLinkAnchor::World;
    let mut nav = NavMesh3dQuery::new(Arc::new(islands(12))).unwrap();
    let id = nav.off_mesh_link_ids()[0];
    nav.set_off_mesh_link_anchors(id, World(TAKEOFF), World(LANDING));
    nav.update_link_anchors(|_, _| None);
    let mut agent = NavAgent3d::default();
    agent.follow_path(nav.find_path(TAKEOFF, GOAL, 0.).unwrap());
    let mid = agent.advance_with_query(&nav, TAKEOFF, 2.);
    let live = LANDING + Vec3::Z;
    nav.set_off_mesh_link_anchors(id, World(TAKEOFF), World(live));
    nav.update_link_anchors(|_, _| None);
    let step = agent.advance_with_query(&nav, mid, 0.5);
    assert!(step.abs_diff_eq(mid + (live - mid).normalize() * 0.5, 1e-6));
    assert_eq!(agent.advance_with_query(&nav, step, 10.), live);
    assert_eq!(agent.path_status(), crate::NavPathStatus::Invalidated);
}

#[test]
fn suspended_baked_dock_keeps_its_occupancy_and_reload_conflicts_reject_atomically() {
    use crate::NavLinkAnchor::World;
    let mesh = islands(13);
    let original = mesh.off_mesh_links().next().unwrap();
    let moved = shifted_bridge(original);
    let product = product();
    let (mut app, _) = bound_app(product, &mesh);
    let (baked, runtime) = {
        let mut nav = app.world_mut().unwrap().resource_mut::<NavMesh3dQuery>();
        let baked = nav.off_mesh_link_ids()[0];
        nav.set_off_mesh_link_anchors(baked, World(moved.start), World(moved.end));
        assert!(nav.update_link_anchors(|_, _| None));
        let runtime = nav.add_off_mesh_link(original, 0.).unwrap();
        nav.set_off_mesh_link_anchors(baked, World(Vec3::splat(50.)), World(Vec3::splat(51.)));
        nav.update_link_anchors(|_, _| None);
        (baked, runtime)
    };
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert!(nav.last_reload_error().is_none());
    assert_eq!(nav.off_mesh_link_ids(), [baked, runtime]);
    assert_eq!(
        nav.find_path(TAKEOFF, LANDING, 0.).unwrap().links()[0].id,
        runtime
    );
    let revision = nav.asset_binding().unwrap().last_accepted_revision;
    let replacement =
        NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
    app.set_asset_source(source(product, &replacement.encode_cooked()))
        .unwrap();
    reload_asset_product_sync::<NavMesh3dAsset>(app.world_mut().unwrap(), product).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let nav = app.world().resource::<NavMesh3dQuery>();
    assert!(nav.last_reload_error().is_some());
    assert_eq!(
        nav.asset_binding().unwrap().last_accepted_revision,
        revision
    );
    assert_eq!(nav.off_mesh_link_ids(), [baked, runtime]);
}
