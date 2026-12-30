use super::*;

#[test]
fn wire_boxes_emit_only_unique_nonzero_edges() {
    for (extents, expected) in [
        (Vec3::ONE, 12),
        (Vec3::new(1.0, 1.0, 0.0), 4),
        (Vec3::X, 1),
        (Vec3::ZERO, 0),
    ] {
        let mut lines = Vec::new();
        SpatialDiffPrimitive::Bounds {
            before: None,
            after: Some(SpatialDiffBounds::AxisAligned(
                Aabb3d::new(Vec3::ZERO, extents).unwrap(),
            )),
            status: SpatialDiffStatus::Added,
        }
        .append_lines(&mut lines);
        assert_eq!(lines.len(), expected);
        for (index, &(from, to, _)) in lines.iter().enumerate() {
            assert_ne!(from, to);
            assert!(!lines[..index].iter().any(
                |&(start, end, _)| (start == from && end == to) || (start == to && end == from)
            ));
        }
    }
}

#[test]
fn geometry_preserves_view_key_bounds_displacement_and_anchor() {
    let before = SpatialDiffBounds::AxisAligned(Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap());
    let offset = Vec3::new(3.0, 4.0, 5.0);
    let after = SpatialDiffBounds::Oriented {
        center: offset,
        half_extents: Vec3::new(2.0, 1.0, 0.5),
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
    };
    let packet = SpatialDiffOverlayPacket {
        view: RenderViewId(97),
        primitives: vec![
            SpatialDiffPrimitive::Bounds {
                before: Some(before),
                after: Some(after),
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Displacement {
                from: Vec3::ZERO,
                to: offset,
                status: SpatialDiffStatus::Moved,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: 0.25,
                status: SpatialDiffStatus::Conflict,
            },
            SpatialDiffPrimitive::Anchor {
                point: offset,
                radius: f32::NAN,
                status: SpatialDiffStatus::Conflict,
            },
        ],
    };
    let (view, lines) = packet.into_lines();
    assert_eq!(view, RenderViewId(97));
    assert_eq!(lines.len(), 24 + 5 + 3);
    assert_eq!(
        lines[0],
        (
            -Vec3::ONE,
            Vec3::new(1.0, -1.0, -1.0),
            SpatialDiffStatus::Moved.color(0.5)
        )
    );
    assert!((lines[12].0 - (offset + Vec3::new(1.0, -2.0, -0.5))).length() < 1e-5);
    assert_eq!((lines[24].0, lines[24].1), (Vec3::ZERO, offset));
    assert_eq!(
        (lines[29].0, lines[29].1),
        (offset - Vec3::X * 0.25, offset + Vec3::X * 0.25)
    );
}

fn spatial_entity_id(suffix: u16) -> EntityUuid {
    format!("91c87da8-b82a-4a5f-90d0-ab6ea388{suffix:04x}")
        .parse()
        .unwrap()
}

fn box_entity(
    id: EntityUuid,
    name: &str,
    transform: nara_scene::spatial::Transform,
    half_extents: Vec3,
) -> nara_scene::authoring::SceneEntity {
    use nara_scene::{authoring::SceneEntity, components::Collider3dSource};
    let mut entity = SceneEntity::new(id, name);
    entity.set(&transform).unwrap();
    entity
        .set(&Collider3dSource {
            shape: "cuboid".into(),
            half_extents,
            ..Collider3dSource::default()
        })
        .unwrap();
    entity
}

#[test]
fn raycast_skips_cycles_and_preserves_scene_order_for_equal_hits() {
    use nara_scene::{authoring::SceneDocument, spatial::Transform};

    let mut scene = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839001".parse().unwrap());
    let [child, a, b, first, last] = [1, 2, 3, 4, 5].map(spatial_entity_id);
    for (id, parent) in [
        (child, Some(a)),
        (a, Some(b)),
        (b, Some(a)),
        (first, None),
        (last, None),
    ] {
        let center = if parent.is_some() {
            Vec3::ZERO
        } else {
            Vec3::X * 4.0
        };
        let mut row = box_entity(id, "Box", Transform::from_translation(center), Vec3::ONE);
        row.parent = parent;
        scene.entities.push(row);
    }
    let query = LocalSceneSpatialQuery::default();
    let ray = Ray3d::new(Vec3::NEG_X * 3.0, Vec3::X).unwrap();
    let hit = |ignore| {
        query
            .raycast(&scene, ray, 10.0, ignore)
            .map(|hit| hit.entity)
    };
    assert_eq!(hit(None), Some(last));
    assert_eq!(hit(Some(last)), Some(first));
}

#[test]
fn local_scene_spatial_query_pinpoints_narrow_and_low_doorway_capsule_clearance_failures() {
    use nara_scene::{authoring::SceneDocument, spatial::Transform};

    let query = LocalSceneSpatialQuery::default();
    let left_jamb = spatial_entity_id(1);
    let right_jamb = spatial_entity_id(2);
    let lintel = spatial_entity_id(3);

    // 1. Visually open 0.70m doorway (x in [-0.35, +0.35], height 3.0m) at z = 0:
    // character capsule has radius 0.45m (diameter 0.90m > 0.70m), half_height 0.50m (total 1.90m).
    let mut narrow_doc =
        SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839001".parse().unwrap());
    narrow_doc.entities = vec![
        box_entity(
            left_jamb,
            "LeftJamb",
            Transform::from_translation(Vec3::new(-1.35, 1.5, 0.0)),
            Vec3::new(1.0, 1.5, 0.2),
        ),
        box_entity(
            right_jamb,
            "RightJamb",
            Transform::from_translation(Vec3::new(1.35, 1.5, 0.0)),
            Vec3::new(1.0, 1.5, 0.2),
        ),
    ];

    let doorway_probe = CapsuleProbe3d::standing_at(Vec3::ZERO, 0.50, 0.45);
    let report = query.check_capsule_clearance(&narrow_doc, doorway_probe, None);
    assert!(!report.clear);
    assert_eq!(report.block_kind, Some(ClearanceBlockKind::Radius));
    assert!((report.clearance_deficit - 0.10).abs() < 1e-3);
    assert!(
        report.blocking_entity == Some(left_jamb) || report.blocking_entity == Some(right_jamb)
    );
    let contact = report.contact_point.expect("contact point on jamb");
    assert!((contact.x.abs() - 0.35).abs() < 1e-3);
    let normal = report.contact_normal.expect("outward jamb normal");
    assert!(normal.x.abs() > 0.99 && normal.y.abs() < 1e-3);

    // Sweeping from z = -2.0 (clear room) through z = 0.0 (narrow doorway) to z = +2.0 pinpoints
    // the exact doorway blockage zone rather than start/end rooms.
    let sweep = query.probe_capsule_path(
        &narrow_doc,
        Vec3::new(0.0, 0.95, -2.0),
        Vec3::new(0.0, 0.95, 2.0),
        0.50,
        0.45,
        40,
        None,
    );
    assert!(!sweep.clear);
    assert_eq!(sweep.block_kind, Some(ClearanceBlockKind::Radius));
    assert!(
        sweep.probe_center.z.abs() <= 0.65,
        "expected block near doorway z=0, got {:?}",
        sweep.probe_center
    );

    // 2. Wide 1.20m doorway (x in [-0.60, +0.60]) with a low lintel at y = 1.65m
    // (visually open, but shorter than the 1.90m character capsule!).
    let mut low_doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839002".parse().unwrap());
    low_doc.entities = vec![
        box_entity(
            left_jamb,
            "LeftJamb",
            Transform::from_translation(Vec3::new(-1.60, 1.5, 0.0)),
            Vec3::new(1.0, 1.5, 0.2),
        ),
        box_entity(
            right_jamb,
            "RightJamb",
            Transform::from_translation(Vec3::new(1.60, 1.5, 0.0)),
            Vec3::new(1.0, 1.5, 0.2),
        ),
        box_entity(
            lintel,
            "LowLintel",
            Transform::from_translation(Vec3::new(0.0, 2.15, 0.0)),
            Vec3::new(0.60, 0.50, 0.2),
        ),
    ];

    let low_report = query.check_capsule_clearance(&low_doc, doorway_probe, None);
    assert!(!low_report.clear);
    assert_eq!(low_report.block_kind, Some(ClearanceBlockKind::Headroom));
    assert_eq!(low_report.blocking_entity, Some(lintel));
    assert!((low_report.clearance_deficit - 0.25).abs() < 1e-3);
    let lintel_contact = low_report
        .contact_point
        .expect("contact on lintel underside");
    assert!((lintel_contact.y - 1.65).abs() < 1e-3);
    let lintel_normal = low_report.contact_normal.expect("downward lintel normal");
    assert!(lintel_normal.y < -0.99);

    // Raising the lintel underside to y = 2.05m clears the 1.90m capsule with +0.15m margin.
    low_doc.entities[2]
        .set(&Transform::from_translation(Vec3::new(0.0, 2.55, 0.0)))
        .unwrap();
    let clear_report = query.check_capsule_clearance(&low_doc, doorway_probe, None);
    assert!(clear_report.clear);
    assert_eq!(clear_report.clearance_deficit, 0.0);
    assert!((clear_report.clearance - 0.15).abs() < 1e-3);
}

#[test]
fn local_scene_spatial_query_handles_parent_chains_negative_scale_raycasts_and_missing_nav() {
    use nara_reflect::{ComponentSchemaCatalog, Schema as _};
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Collider3dSource,
        spatial::Transform,
    };

    use crate::{EditorDocument, EditorRegistry, EditorSession};

    let parent_id = spatial_entity_id(10);
    let mirrored_wall_id = spatial_entity_id(11);
    let floor_id = spatial_entity_id(12);
    let actor_id = spatial_entity_id(13);
    let sphere_id = spatial_entity_id(14);
    let capsule_id = spatial_entity_id(15);

    let mut parent = SceneEntity::new(parent_id, "MirroredFrame");
    parent
        .set(&Transform {
            translation: Vec3::ZERO,
            rotation: Quat::IDENTITY,
            scale: Vec3::new(-1.0, 1.0, 1.0),
        })
        .unwrap();

    // Local x = +2.0 under parent scale (-1, 1, 1) places this wall at world x = -2.0!
    let mut mirrored_wall = box_entity(
        mirrored_wall_id,
        "MirroredWall",
        Transform::from_translation(Vec3::new(2.0, 1.0, 0.0)),
        Vec3::new(0.25, 1.0, 1.0),
    );
    mirrored_wall.parent = Some(parent_id);

    let floor = box_entity(
        floor_id,
        "Floor",
        Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        Vec3::new(10.0, 0.5, 10.0),
    );
    let actor = box_entity(
        actor_id,
        "Crate",
        Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
        Vec3::splat(0.5),
    );
    let mut sphere = SceneEntity::new(sphere_id, "Orb");
    sphere
        .set(&Transform::from_translation(Vec3::new(4.0, 1.0, 0.0)))
        .unwrap();
    sphere
        .set(&Collider3dSource {
            shape: "sphere".into(),
            radius: 0.5,
            ..Collider3dSource::default()
        })
        .unwrap();
    let mut pillar = SceneEntity::new(capsule_id, "PillarCapsule");
    pillar
        .set(&Transform::from_translation(Vec3::new(0.0, 1.0, 4.0)))
        .unwrap();
    pillar
        .set(&Collider3dSource {
            shape: "capsule_y".into(),
            half_height: 0.5,
            radius: 0.4,
            ..Collider3dSource::default()
        })
        .unwrap();

    let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839003".parse().unwrap());
    doc.entities = vec![parent, mirrored_wall, floor, actor, sphere, pillar];

    let query = LocalSceneSpatialQuery::default();
    // Ray along -X hits the mirrored wall at x = -1.75 (distance 1.75), NOT at +2.0!
    let hit_wall = query
        .raycast(
            &doc,
            Ray3d::new(Vec3::new(0.0, 1.0, 0.0), Vec3::NEG_X).unwrap(),
            10.0,
            Some(actor_id),
        )
        .expect("mirrored wall raycast hit");
    assert_eq!(hit_wall.entity, mirrored_wall_id);
    assert!((hit_wall.distance - 1.75).abs() < 1e-4);
    assert!(hit_wall.normal.abs_diff_eq(Vec3::X, 1e-4));

    // Ray along +X hits sphere at x = 3.5 (distance 3.5).
    let hit_sphere = query
        .raycast(
            &doc,
            Ray3d::new(Vec3::new(0.0, 1.0, 0.0), Vec3::X).unwrap(),
            10.0,
            Some(actor_id),
        )
        .expect("sphere raycast hit");
    assert_eq!(hit_sphere.entity, sphere_id);
    assert!((hit_sphere.distance - 3.5).abs() < 1e-4);

    // Ray along +Z hits capsule at z = 3.6 (distance 3.6).
    let hit_capsule = query
        .raycast(
            &doc,
            Ray3d::new(Vec3::new(0.0, 1.0, 0.0), Vec3::Z).unwrap(),
            10.0,
            Some(actor_id),
        )
        .expect("capsule raycast hit");
    assert_eq!(hit_capsule.entity, capsule_id);
    assert!((hit_capsule.distance - 3.6).abs() < 1e-4);

    // SpatialQueryProvider checks via EditorSession snapshot:
    // resting actor on floor -> support Clear, overlap Clear, reachability Unknown with explicit reason!
    let registry = EditorRegistry::new(
        [
            Transform::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
        ],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let session = EditorSession::new(EditorDocument::new(doc.clone()).unwrap(), registry);
    let snapshot = session.authoring_snapshot();
    let placement = PlacementQuery {
        entity: snapshot.entity(actor_id).unwrap(),
        before: &snapshot,
        proposed: &snapshot,
        before_scene: &doc,
        proposed_scene: &doc,
    };
    assert_eq!(query.support(placement), SpatialQueryResult::Clear);
    assert_eq!(query.overlap(placement), SpatialQueryResult::Clear);
    assert_eq!(
        query.reachability(placement),
        SpatialQueryResult::Unknown {
            reason: "no navigation mesh provider installed".into(),
        }
    );

    // Move actor into the mirrored wall at (-2.0, 1.0, 0.0) -> overlap Conflict!
    let mut colliding_doc = doc.clone();
    colliding_doc.entities[3]
        .set(&Transform::from_translation(Vec3::new(-2.0, 1.0, 0.0)))
        .unwrap();
    let colliding_snapshot =
        nara_scene::authoring::AuthoringSpatialSnapshot::from_document_without_prefabs(
            colliding_doc.id,
            &colliding_doc,
            session.registry().catalog(),
        );
    let colliding_placement = PlacementQuery {
        entity: colliding_snapshot.entity(actor_id).unwrap(),
        before: &snapshot,
        proposed: &colliding_snapshot,
        before_scene: &doc,
        proposed_scene: &colliding_doc,
    };
    assert!(matches!(
        query.overlap(colliding_placement),
        SpatialQueryResult::Conflict { .. }
    ));
    colliding_doc.entities[3]
        .components
        .remove(&nara_reflect::ComponentTypeId::new(Transform::COMPONENT_ID));
    colliding_doc.entities[3].parent = Some(parent_id);
    let implicit_snapshot =
        nara_scene::authoring::AuthoringSpatialSnapshot::from_document_without_prefabs(
            colliding_doc.id,
            &colliding_doc,
            session.registry().catalog(),
        );
    assert!(
        implicit_snapshot
            .entity(actor_id)
            .unwrap()
            .world_affine
            .is_none()
    );
    assert!(matches!(
        query.overlap(PlacementQuery {
            entity: implicit_snapshot.entity(actor_id).unwrap(),
            before: &snapshot,
            proposed: &implicit_snapshot,
            before_scene: &doc,
            proposed_scene: &colliding_doc,
        }),
        SpatialQueryResult::Conflict { .. }
    ));
}

fn cylinder_entity(
    id: EntityUuid,
    name: &str,
    transform: nara_scene::spatial::Transform,
    half_height: f32,
    radius: f32,
) -> nara_scene::authoring::SceneEntity {
    use nara_scene::{authoring::SceneEntity, components::Collider3dSource};
    let mut entity = SceneEntity::new(id, name);
    entity.set(&transform).unwrap();
    entity
        .set(&Collider3dSource {
            shape: "cylinder_y".into(),
            half_height,
            radius,
            ..Collider3dSource::default()
        })
        .unwrap();
    entity
}

#[test]
fn parallel_axis_cylinder_overlap_uses_exact_radial_and_axial_narrowphase() {
    use nara_reflect::{ComponentSchemaCatalog, Schema as _};
    use nara_scene::{authoring::SceneDocument, components::Collider3dSource, spatial::Transform};

    use crate::{EditorDocument, EditorRegistry, EditorSession};

    let cyl_a = spatial_entity_id(20);
    let cyl_b = spatial_entity_id(21);
    let registry = EditorRegistry::new(
        [
            Transform::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
        ],
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let query = LocalSceneSpatialQuery::default();

    let eval = |ta: Transform, tb: Transform| -> SpatialQueryResult {
        let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839004".parse().unwrap());
        doc.entities = vec![
            cylinder_entity(cyl_a, "ColumnA", ta, 1.0, 1.0),
            cylinder_entity(cyl_b, "ColumnB", tb, 1.0, 1.0),
        ];
        let session =
            EditorSession::new(EditorDocument::new(doc.clone()).unwrap(), registry.clone());
        let snapshot = session.authoring_snapshot();
        let placement = PlacementQuery {
            entity: snapshot.entity(cyl_a).unwrap(),
            before: &snapshot,
            proposed: &snapshot,
            before_scene: &doc,
            proposed_scene: &doc,
        };
        query.overlap(placement)
    };

    // Diagonal offset (1.5, 0.0, 1.5): radial distance sqrt(4.5) ~= 2.1213 > 2.0 (separated!).
    // Bounding OBB SAT would falsely treat these as overlapping 2x2 squares.
    assert_eq!(
        eval(
            Transform::IDENTITY,
            Transform::from_translation(Vec3::new(1.5, 0.0, 1.5)),
        ),
        SpatialQueryResult::Clear
    );

    // Diagonal offset (1.2, 0.0, 1.2): radial distance sqrt(2.88) ~= 1.6971 < 2.0 (overlaps by ~0.303m).
    match eval(
        Transform::IDENTITY,
        Transform::from_translation(Vec3::new(1.2, 0.0, 1.2)),
    ) {
        SpatialQueryResult::Conflict { detail } => {
            assert!(
                detail.contains("0.303m"),
                "expected exact radial penetration ~0.303m, got: {detail}"
            );
        }
        other => panic!("expected cylinder overlap conflict, got {other:?}"),
    }

    // Antiparallel upright cylinders (B flipped 180 deg around X) obey the same exact narrowphase.
    let flipped = Quat::from_rotation_x(std::f32::consts::PI);
    assert_eq!(
        eval(
            Transform::IDENTITY,
            Transform {
                translation: Vec3::new(1.5, 0.0, 1.5),
                rotation: flipped,
                scale: Vec3::ONE,
            },
        ),
        SpatialQueryResult::Clear
    );
    assert!(matches!(
        eval(
            Transform::IDENTITY,
            Transform {
                translation: Vec3::new(1.2, 0.0, 1.2),
                rotation: flipped,
                scale: Vec3::ONE,
            },
        ),
        SpatialQueryResult::Conflict { .. }
    ));

    // Vertically separated collinear cylinders remain clear.
    assert_eq!(
        eval(
            Transform::IDENTITY,
            Transform::from_translation(Vec3::new(0.0, 2.05, 0.0)),
        ),
        SpatialQueryResult::Clear
    );

    // Jointly tilted parallel cylinders (rotated 45 deg around Z) also resolve exact radial separation.
    let tilt = Quat::from_rotation_z(std::f32::consts::FRAC_PI_4);
    assert_eq!(
        eval(
            Transform {
                translation: Vec3::ZERO,
                rotation: tilt,
                scale: Vec3::ONE,
            },
            Transform {
                translation: tilt * Vec3::new(1.5, 0.0, 1.5),
                rotation: tilt,
                scale: Vec3::ONE,
            },
        ),
        SpatialQueryResult::Clear
    );
    assert!(matches!(
        eval(
            Transform {
                translation: Vec3::ZERO,
                rotation: tilt,
                scale: Vec3::ONE,
            },
            Transform {
                translation: tilt * Vec3::new(1.2, 0.0, 1.2),
                rotation: tilt,
                scale: Vec3::ONE,
            },
        ),
        SpatialQueryResult::Conflict { .. }
    ));
}

#[test]
fn sheared_box_bounds_only_produce_an_unknown_overlap() {
    use crate::{EditorDocument, EditorRegistry, EditorSession};
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        spatial::Transform,
    };
    let [parent, id, other] = [41, 42, 43].map(spatial_entity_id);
    let mut root = SceneEntity::new(parent, "Parent");
    root.set(&Transform::from_scale(Vec3::new(3., 1., 1.)))
        .unwrap();
    let mut child = box_entity(
        id,
        "Sheared",
        Transform::from_xyz(0., 1., 0.)
            .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_4)),
        Vec3::ONE,
    );
    child.parent = Some(parent);
    let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839004".parse().unwrap());
    doc.entities = vec![
        root,
        child,
        box_entity(
            other,
            "Outside",
            Transform::from_xyz(3.5, 1., 1.2),
            Vec3::splat(0.1),
        ),
    ];
    let session = EditorSession::new(
        EditorDocument::new(doc.clone()).unwrap(),
        EditorRegistry::default(),
    );
    let cut = session.authoring_snapshot();
    for target in [id, other] {
        let result = LocalSceneSpatialQuery::default().overlap(PlacementQuery {
            entity: cut.entity(target).unwrap(),
            before: &cut,
            proposed: &cut,
            before_scene: &doc,
            proposed_scene: &doc,
        });
        assert!(
            matches!(result, SpatialQueryResult::Unknown { .. }),
            "{result:?}"
        );
    }
}

#[test]
fn invalid_capsule_path_is_blocked_even_in_an_empty_scene() {
    let scene = nara_scene::authoring::SceneDocument::new(
        "3a66a71f-f13a-4d5b-8c0c-b561f7839001".parse().unwrap(),
    );
    let report = LocalSceneSpatialQuery::default().probe_capsule_path(
        &scene,
        Vec3::ZERO,
        Vec3::X,
        1.0,
        f32::NAN,
        3,
        None,
    );
    assert!(!report.clear);
    assert_eq!(report.clearance, f32::NEG_INFINITY);
    assert_eq!(report.clearance_deficit, f32::INFINITY);
}

#[test]
fn cylinder_and_capsule_rays_start_inside_or_hit_the_nearest_wall() {
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Collider3dSource,
        spatial::Transform,
    };
    let query = LocalSceneSpatialQuery::default();
    for shape in ["cylinder_y", "capsule_y"] {
        let mut scene = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7839001".parse().unwrap());
        let mut entity = SceneEntity::new(spatial_entity_id(1), "Pillar");
        entity.set(&Transform::default()).unwrap();
        entity
            .set(&Collider3dSource {
                shape: shape.into(),
                half_height: 2.0,
                radius: 1.0,
                ..Default::default()
            })
            .unwrap();
        scene.entities.push(entity);
        for direction in [Vec3::X, Vec3::Y] {
            let ray = Ray3d::new(Vec3::ZERO, direction).unwrap();
            let hit = query.raycast(&scene, ray, 0.0, None).unwrap();
            assert_eq!(hit.distance, 0.0);
            assert_eq!(hit.point, Vec3::ZERO);
            assert!(hit.normal.is_normalized());
        }
        let ray = Ray3d::new(Vec3::X * 3.0, Vec3::NEG_X).unwrap();
        let hit = query.raycast(&scene, ray, 5.0, None).unwrap();
        assert_eq!(hit.distance, 2.0);
        assert_eq!(hit.normal, Vec3::X);
    }
}
