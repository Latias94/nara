#![cfg(feature = "wgpu-capture")]
use nara_dev_capture::*;

#[test]
fn sheet_preserves_each_rect_and_draws_headers() {
    let rgba = [237, 88, 9, 255].repeat(15);
    let inputs = [
        CaptureAovKind::Color,
        CaptureAovKind::Depth,
        CaptureAovKind::Normal,
        CaptureAovKind::EntityId,
    ]
    .map(|aov| ContactSheetTileInput {
        camera_name: "cam_a",
        aov,
        width: 5,
        height: 3,
        rgba: &rgba,
    });
    let sheet = compose_contact_sheet(&inputs, 3).unwrap();
    assert_eq!(&sheet.png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
    let m = &sheet.manifest;
    assert_eq!(
        serde_json::from_slice::<ContactSheetManifest>(&serde_json::to_vec(m).unwrap()).unwrap(),
        *m
    );
    assert_eq!((m.columns, m.rows, m.tiles.len()), (3, 2, 4));
    assert_eq!(m.tiles[0].label, "cam_a | Color");
    assert_eq!(sheet.png[16..20], m.width.to_be_bytes());
    assert_eq!(sheet.png[20..24], m.height.to_be_bytes());
    for tile in &m.tiles {
        assert!(tile.x + tile.width < m.width && tile.y + tile.height < m.height);
        let at = |x, y| ((y * m.width + x) * 4) as usize;
        for y in tile.y..tile.y + tile.height {
            assert_eq!(&sheet.rgba[at(tile.x, y)..at(tile.x + 5, y)], &rgba[..20]);
        }
        for y in tile.y - 10..tile.y - 3 {
            assert!(
                sheet.rgba[at(tile.x, y)..at(tile.x + 80, y)]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[0] > 200)
            );
        }
    }
}
#[test]
fn sheet_composites_straight_alpha_over_opaque_slate() {
    let sheet = compose_contact_sheet(
        &[ContactSheetTileInput {
            camera_name: "cam",
            aov: CaptureAovKind::Color,
            width: 2,
            height: 1,
            rgba: &[255, 255, 255, 0, 212, 116, 22, 128],
        }],
        1,
    )
    .unwrap();
    let tile = &sheet.manifest.tiles[0];
    let offset = ((tile.y * sheet.manifest.width + tile.x) * 4) as usize;
    assert_eq!(
        &sheet.rgba[offset..offset + 8],
        &[12, 16, 22, 255, 112, 66, 22, 255]
    );
}

#[test]
fn sheet_rejects_invalid_layout_and_payload() {
    assert!(compose_contact_sheet(&[], 1).is_err());
    let input = [ContactSheetTileInput {
        camera_name: "a",
        aov: CaptureAovKind::Color,
        width: u32::MAX,
        height: u32::MAX,
        rgba: &[],
    }];
    assert!(compose_contact_sheet(&input, 0).is_err());
    assert!(compose_contact_sheet(&input, 1).is_err());
}
#[test]
fn black_screen_cases() {
    use BlackScreenClassification::*;
    for (pixel, draws, inside, reason) in [
        ([255, 0, 0, 255], 0, false, NotBlack),
        ([100, 0, 0, 0], 1, false, AllZeroAlpha),
        ([12, 14, 16, 255], 1, false, ClearColorOnly),
        ([0, 0, 0, 255], 1, false, UnlitOrZeroExposure),
        ([0, 0, 0, 255], 1, true, CameraInsideGeometry),
        ([12, 14, 16, 255], 0, false, NoDrawsSubmitted),
    ] {
        assert_eq!(
            classify_black_screen(&pixel, [12, 14, 16, 255], draws, inside),
            reason
        );
    }
}

#[cfg(feature = "3d")]
mod scene {
    use super::*;
    use nara_asset::model::{AlphaMode, Material3dAsset, Material3dDescriptor};
    use nara_core::{Affine3A, Color, Vec3};
    use nara_ecs::World;
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::{
        Mesh3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, StandardMaterial,
    };
    use nara_scene::{
        EntityIdentity, SceneInstanceId, SceneMember,
        spatial::{GlobalTransform, Visibility},
    };
    fn uuid(i: u32) -> String {
        format!("00000000-0000-4000-8000-{i:012}")
    }
    fn identity(i: u32) -> EntityIdentity {
        EntityIdentity(uuid(i).parse().unwrap())
    }
    fn pos(p: Vec3) -> GlobalTransform {
        GlobalTransform::from_affine(Affine3A::from_translation(p))
    }
    fn cube() -> Mesh3d {
        Mesh3d::from_mesh(nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap())
    }
    fn camera() -> DiagnosticCameraSpec {
        DiagnosticCameraSpec {
            name: "A".into(),
            width: 64,
            height: 64,
            projection: DiagnosticProjection::Perspective3d {
                fov_y_degrees: 90.,
                near: 1.,
                far: 10.,
            },
            position: [0.; 3],
            target: [0., 0., -1.],
            up: [0., 1., 0.],
            layer_mask: Some(1),
        }
    }
    #[test]
    fn depth_occlusion_takes_priority_over_transparent_winner() {
        let mut world = World::new();
        let material = Material3dAsset::new(Material3dDescriptor {
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            identity(1),
            cube(),
            pos(Vec3::NEG_Z * 2.),
            StandardMaterial::from_asset(material),
        ));
        world.spawn((identity(2), cube(), pos(Vec3::NEG_Z * 6.)));
        let snap = FrozenCaptureSnapshot::extract(&world, 1);
        let diagnose = |depth: Option<&[f32]>| {
            diagnose_why_invisible(&snap, &camera(), Some(&[1; 4096]), depth, None, &[uuid(2)])
                .remove(0)
                .reasons
        };
        assert_eq!(diagnose(None), [WhyInvisibleReason::TransparentOverlay]);
        assert_eq!(
            diagnose(Some(&[0.4; 4096])),
            [WhyInvisibleReason::OccludedByDepth]
        );
    }
    #[test]
    fn every_visibility_reason_and_frozen_bounds() {
        use WhyInvisibleReason::*;
        let mut world = World::new();
        let p = pos(Vec3::NEG_Z * 4.);
        let live = world.spawn((identity(1), cube(), p)).id();
        world.spawn((identity(2), cube(), pos(Vec3::Z * 3.)));
        world.spawn((identity(3), cube(), pos(Vec3::new(20., 0., -4.))));
        world.spawn((identity(4), cube(), pos(Vec3::NEG_Z * 18.)));
        world.spawn((
            identity(5),
            cube(),
            GlobalTransform::from_affine(
                Affine3A::from_translation(Vec3::NEG_Z * 4.)
                    * Affine3A::from_scale(Vec3::splat(0.001)),
            ),
        ));
        world.spawn((identity(6), cube(), p, Visibility::Hidden));
        world.spawn((identity(7), cube(), p, RenderLayers::layer(1)));
        for (i, alpha_mode) in [
            (8, AlphaMode::Blend(nara_asset::BlendMode::Straight)),
            (9, AlphaMode::Mask { cutoff: 0.5 }),
        ] {
            let material = Material3dAsset::new(Material3dDescriptor {
                base_color: Color::TRANSPARENT,
                alpha_mode,
                ..Default::default()
            })
            .unwrap();
            world.spawn((
                identity(i),
                cube(),
                p,
                StandardMaterial::from_asset(material),
            ));
        }
        world.spawn((identity(10), cube(), p));
        let snapshot = FrozenCaptureSnapshot::extract(&world, 7);
        world.entity_mut(live).insert(pos(Vec3::Z));
        let mut camera = camera();
        let ids = vec![1; 4096];
        let reports = diagnose_why_invisible(
            &snapshot,
            &camera,
            Some(&ids),
            Some(&[0.; 4096]),
            Some(&[0, 0, 0, 255].repeat(4096)),
            &(1..=11).map(uuid).collect::<Vec<_>>(),
        );
        for (report, expected) in reports.iter().zip([
            Visible,
            BehindCamera,
            OutsideFrustum,
            NearFarClipped,
            ZeroAreaOrSubpixel,
            HiddenVisibility,
            LayerMismatch,
            MaterialCulledOrTransparent,
            AlphaCutoutDiscarded,
            OccludedByDepth,
            NotSubmitted,
        ]) {
            assert_eq!(report.reasons, [expected], "{report:?}");
        }
        assert_eq!(reports[0].world_bounds_min, Some([-0.5, -0.5, -4.5]));
        assert_eq!(reports[0].visible_pixels, 4096);
        assert!(reports[0].screen_rect.unwrap()[2] > 8.);
        camera.width = 16_777_219;
        camera.height = 1;
        assert_eq!(
            diagnose_why_invisible(
                &snapshot,
                &camera,
                Some(&vec![0; 16_777_219]),
                None,
                None,
                &[uuid(1)]
            )[0]
            .reasons,
            [InvalidBuffer]
        );
        camera.width = 0;
        assert_eq!(
            diagnose_why_invisible(&snapshot, &camera, None, None, None, &[uuid(1)])[0].reasons,
            [NoActiveCamera]
        );
    }
    #[test]
    fn keys_are_sorted_across_scenes_instances_epochs_and_revisions() {
        let mut world = World::new();
        let mesh = nara_render_3d::geometry::cuboid(Vec3::ONE).unwrap();
        let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 3]).unwrap();
        let revision = instances.revision();
        let mut entities = Vec::new();
        for scene in [12, 4] {
            entities.push(
                world
                    .spawn((
                        identity(1),
                        SceneMember(SceneInstanceId::from_raw(scene)),
                        pos(Vec3::ZERO),
                        MultiMesh3d::from_mesh(mesh.clone(), instances.clone()),
                    ))
                    .id(),
            );
        }
        let snapshot = FrozenCaptureSnapshot::extract(&world, 42);
        assert_eq!(snapshot.ids().len(), 6);
        for (i, (key, &id)) in snapshot.ids().iter().enumerate() {
            assert_eq!(id, i as u32 + 1);
            assert_eq!(key.address.scene_instance_id, if i < 3 { 4 } else { 12 });
            assert_eq!(key.instance_index, i as u32 % 3);
            assert_eq!(key.instance_revision, revision);
            assert_eq!(key.session_epoch, 42);
        }
        assert_eq!(
            snapshot.ids(),
            FrozenCaptureSnapshot::extract(&world, 42).ids()
        );
        assert_ne!(
            snapshot.ids(),
            FrozenCaptureSnapshot::extract(&world, 43).ids()
        );
        world
            .get_mut::<MultiMesh3d>(entities[0])
            .unwrap()
            .instances
            .set_transform_if_changed(1, Affine3A::from_translation(Vec3::X))
            .unwrap();
        assert_ne!(
            snapshot.ids(),
            FrozenCaptureSnapshot::extract(&world, 42).ids()
        );
    }

    #[test]
    fn orthographic_negative_near_and_high_layer_masks_round_trip() {
        let mut cam = camera();
        cam.projection = DiagnosticProjection::Orthographic3d {
            half_height: 2.,
            near: -3.,
            far: 5.,
        };
        for layer in [31, 32, 63] {
            let mut world = World::new();
            world.spawn((
                identity(1),
                cube(),
                pos(Vec3::Z),
                RenderLayers::layer(layer),
            ));
            world.spawn((
                identity(2),
                cube(),
                pos(Vec3::Z * 4.),
                RenderLayers::layer(layer),
            ));
            cam.layer_mask = Some(1u64 << layer);
            let decoded = serde_json::from_slice(&serde_json::to_vec(&cam).unwrap()).unwrap();
            let snap = FrozenCaptureSnapshot::extract(&world, 1);
            let reports =
                diagnose_why_invisible(&snap, &decoded, None, None, None, &[uuid(1), uuid(2)]);
            assert_eq!(reports[0].reasons, [WhyInvisibleReason::Visible]);
            assert_eq!(reports[1].reasons, [WhyInvisibleReason::NearFarClipped]);
        }
    }
    #[test]
    fn malformed_readbacks_and_transparent_clear_are_distinct() {
        use BlackScreenClassification as B;
        let mut world = World::new();
        world.spawn((identity(1), cube(), pos(Vec3::NEG_Z * 3.)));
        let snapshot = FrozenCaptureSnapshot::extract(&world, 0);
        for len in [0, 4095, 4097] {
            let reports = diagnose_why_invisible(
                &snapshot,
                &camera(),
                Some(&vec![1; len]),
                None,
                Some(&vec![0; 4 * len]),
                &[uuid(1)],
            );
            assert_eq!(reports[0].reasons, [WhyInvisibleReason::InvalidBuffer]);
            assert_eq!(reports[0].black_screen, Some(B::InvalidBuffer));
            assert_eq!(reports[0].visible_pixels, 0);
        }
        assert_eq!(
            classify_black_screen(&[0; 4], [0; 4], 0, false),
            B::NoDrawsSubmitted
        );
        assert_eq!(
            classify_black_screen(&[], [0; 4], 1, false),
            B::InvalidBuffer
        );
    }
    #[test]
    fn open_triangle_does_not_enclose_camera_or_cover_bounds_corner() {
        use nara_asset::model::MeshAsset;
        let mesh = MeshAsset::new(
            vec![
                Vec3::new(-1., -1., -2.),
                Vec3::new(1., -1., -2.),
                Vec3::new(0., 1., 1.),
            ],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap();
        let mut world = World::new();
        world.spawn((identity(1), Mesh3d::from_mesh(mesh), pos(Vec3::ZERO)));
        let mut cam = camera();
        cam.projection = DiagnosticProjection::Orthographic3d {
            half_height: 2.,
            near: -3.,
            far: 5.,
        };
        let mut ids = vec![0; 4096];
        ids[17 * 64 + 17] = 2;
        let black = [0, 0, 0, 255].repeat(4096);
        let report = |world: &World| {
            diagnose_why_invisible(
                &FrozenCaptureSnapshot::extract(world, 1),
                &cam,
                Some(&ids),
                None,
                Some(&black),
                &[uuid(1)],
            )
            .remove(0)
        };
        let open = report(&world);
        assert_eq!(
            open.black_screen,
            Some(BlackScreenClassification::UnlitOrZeroExposure)
        );
        assert_eq!(open.reasons, [WhyInvisibleReason::NotSubmitted]);
        world.spawn((identity(2), cube(), pos(Vec3::ZERO)));
        assert_eq!(
            report(&world).black_screen,
            Some(BlackScreenClassification::CameraInsideGeometry)
        );
    }

    fn tri_mesh(verts: [Vec3; 3]) -> Mesh3d {
        Mesh3d::from_mesh(
            nara_asset::model::MeshAsset::new(verts.to_vec(), vec![0, 1, 2], Default::default())
                .unwrap(),
        )
    }

    #[test]
    fn oblique_depth_planes_can_miss_a_triangle_inside_intersecting_bounds() {
        let mut cam = camera();
        cam.target = Vec3::new(1., 0., -1.).normalize().to_array();
        for (offset, double_sided) in [
            (Vec3::ZERO, false),
            (Vec3::ZERO, true),
            (Vec3::new(7., 0., -7.), true),
        ] {
            let mut world = World::new();
            world.spawn((
                identity(1),
                tri_mesh([
                    Vec3::new(-1., -1., -2.),
                    Vec3::new(2., -1., 1.),
                    Vec3::new(0.5, 1., -0.5),
                ]),
                pos(offset),
                StandardMaterial::from_asset(
                    Material3dAsset::new(Material3dDescriptor {
                        double_sided,
                        ..Default::default()
                    })
                    .unwrap(),
                ),
            ));
            let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
            let reports = diagnose_why_invisible(&snapshot, &cam, None, None, None, &[uuid(1)]);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].reasons, [WhyInvisibleReason::NearFarClipped]);
        }
    }

    #[test]
    fn clipped_fan_covers_pixel_center_on_internal_diagonal() {
        let mut world = World::new();
        let s = 1. / 16.;
        world.spawn((
            identity(1),
            tri_mesh([
                Vec3::new(0., -s, -2.),
                Vec3::new(0., -s, 0.),
                Vec3::new(s, -s, -2.),
            ]),
            pos(Vec3::ZERO),
        ));
        let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
        let mut ids = vec![0; 64 * 64];
        ids[33 * 64 + 32] = 99;
        let unverified =
            diagnose_why_invisible(&snapshot, &camera(), Some(&ids), None, None, &[uuid(1)]);
        assert_eq!(
            unverified[0].reasons,
            [WhyInvisibleReason::InsufficientEvidence]
        );
        let reports = diagnose_why_invisible(
            &snapshot,
            &camera(),
            Some(&ids),
            Some(&[0.; 4096]),
            None,
            &[uuid(1)],
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].reasons, [WhyInvisibleReason::OccludedByDepth]);
    }

    #[test]
    fn backface_culling_clips_behind_camera_vertices_before_perspective_divide() {
        use WhyInvisibleReason::*;
        use nara_asset::model::MeshAsset;

        let mut world = World::new();

        // 1. Front-facing floor triangle with vertex behind camera (z = +2 => clip.w = -2 < 0).
        world.spawn((
            identity(1),
            tri_mesh([
                Vec3::new(-2., -1., -4.),
                Vec3::new(0., -1., 2.),
                Vec3::new(2., -1., -4.),
            ]),
            pos(Vec3::ZERO),
        ));
        // 2. Back-facing floor triangle with vertex behind camera (w = -2 < 0).
        world.spawn((
            identity(2),
            tri_mesh([
                Vec3::new(-2., -1., -4.),
                Vec3::new(2., -1., -4.),
                Vec3::new(0., -1., 2.),
            ]),
            pos(Vec3::ZERO),
        ));
        // 3. Front-facing triangle with vertex right on camera plane (z = 0 => clip.w = 0).
        world.spawn((
            identity(3),
            tri_mesh([
                Vec3::new(-2., -1., -4.),
                Vec3::new(0., -1., 0.),
                Vec3::new(2., -1., -4.),
            ]),
            pos(Vec3::ZERO),
        ));
        // 4. Back-facing triangle with vertex right on camera plane (clip.w = 0).
        world.spawn((
            identity(4),
            tri_mesh([
                Vec3::new(-2., -1., -4.),
                Vec3::new(2., -1., -4.),
                Vec3::new(0., -1., 0.),
            ]),
            pos(Vec3::ZERO),
        ));
        // 5. Front-facing triangle completely behind near plane (z = +4 => w = -4 < 0)
        //    combined with a back-facing triangle in view (z = -4).
        let mixed = MeshAsset::new(
            vec![
                Vec3::new(-1., -1., 4.),
                Vec3::new(0., 1., 4.),
                Vec3::new(1., -1., 4.),
                Vec3::new(-1., -1., -4.),
                Vec3::new(0., 1., -4.),
                Vec3::new(1., -1., -4.),
            ],
            vec![0, 1, 2, 3, 4, 5],
            Default::default(),
        )
        .unwrap();
        world.spawn((identity(5), Mesh3d::from_mesh(mixed), pos(Vec3::ZERO)));

        let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
        let cam = camera();
        let targets: Vec<_> = (1..=5).map(uuid).collect();

        // Geometric eligibility check (no ID buffer).
        let reports = diagnose_why_invisible(&snapshot, &cam, None, None, None, &targets);
        assert_eq!(reports.len(), 5);
        for (report, expected) in reports.iter().zip([
            Visible,
            MaterialCulledOrTransparent,
            Visible,
            MaterialCulledOrTransparent,
            MaterialCulledOrTransparent,
        ]) {
            assert_eq!(report.reasons, [expected], "{report:?}");
        }

        // Depth-occlusion check: the clipped front-facing triangles (1 and 3) covered by
        // a foreign ID must report OccludedByDepth rather than falling through to NotSubmitted.
        let foreign_ids = vec![99; 4096];
        let occluded = diagnose_why_invisible(
            &snapshot,
            &cam,
            Some(&foreign_ids),
            Some(&[0.; 4096]),
            None,
            &[uuid(1), uuid(3)],
        );
        assert_eq!(occluded.len(), 2);
        for report in occluded {
            assert_eq!(report.reasons, [OccludedByDepth], "{report:?}");
        }
    }
}
#[cfg(feature = "2d")]
#[test]
fn transparent_atlas_region_ignores_opaque_neighbors() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::Vec2;
    use nara_render_2d::prelude::{Sprite, TextureRegion};
    use nara_scene::{EntityIdentity, spatial::GlobalTransform};
    let mut world = nara_ecs::World::new();
    let image = ImageAsset::new(
        ImageExtent::new(2, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![0, 0, 0, 0, 255, 255, 255, 255],
    )
    .unwrap();
    let mut sprite = Sprite::from_image(image, Vec2::ONE);
    sprite.texture_region = Some(TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.)));
    let uuid = "00000000-0000-4000-8000-000000000001";
    world.spawn((
        EntityIdentity(uuid.parse().unwrap()),
        sprite,
        GlobalTransform::default(),
    ));
    let camera = DiagnosticCameraSpec {
        name: "flat".into(),
        width: 16,
        height: 16,
        position: [0.; 3],
        target: [0.; 3],
        up: [0., 1., 0.],
        layer_mask: None,
        projection: DiagnosticProjection::Flat2d {
            center: [0.; 2],
            half_extents: [1.; 2],
        },
    };
    let reports = diagnose_why_invisible(
        &FrozenCaptureSnapshot::extract(&world, 1),
        &camera,
        None,
        None,
        None,
        &[uuid.into()],
    );
    assert_eq!(
        reports[0].reasons,
        [WhyInvisibleReason::AlphaCutoutDiscarded]
    );
}
