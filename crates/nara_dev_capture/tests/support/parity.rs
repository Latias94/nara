use super::*;
use nara_asset::{
    AlphaMode, BlendMode,
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, VertexSkin},
};
use nara_core::Mat4;
use nara_render_data_3d::{Mesh3d, SkinnedMesh, StandardMaterial};

fn capture(world: &World, renderer: &mut Renderer) -> CapturedView {
    let snapshot = FrozenCaptureSnapshot::extract(world, 1);
    capture_diagnostic_views(
        world,
        renderer,
        &snapshot,
        &CapturePlan::all(vec![camera("front")]),
        &AtomicBool::new(false),
    )
    .unwrap()
    .views
    .remove(0)
}
fn material(color: Color, alpha_mode: AlphaMode) -> StandardMaterial {
    StandardMaterial::from_asset(
        Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            alpha_mode,
            ..Default::default()
        })
        .unwrap(),
    )
}
#[test]
#[ignore = "requires native Vulkan"]
fn translucent_order_color_depth_and_id_are_independent_of_uuid() {
    let mut renderer = Renderer::new(gpu());
    for mode in [
        BlendMode::Straight,
        BlendMode::Premultiplied,
        BlendMode::Additive,
    ] {
        let mut world = World::new();
        let front = world
            .spawn((
                identity(1),
                game::quad(-1., 1., 1., None),
                material(Color::rgba(1., 0., 0., 0.5), AlphaMode::Blend(mode)),
                pos(0., 0., 2.),
            ))
            .id();
        world.spawn((
            identity(2),
            game::quad(-1., 1., 1., None),
            material(
                Color::rgba(0., 1., 0., 0.5),
                AlphaMode::Blend(BlendMode::Straight),
            ),
            pos(0., 0., 1.),
        ));
        let back = world
            .spawn((
                identity(3),
                game::quad(-2., 2., 2., None),
                material(Color::BLUE, AlphaMode::Opaque),
                pos(0., 0., 0.),
            ))
            .id();
        let first = capture(&world, &mut renderer);
        let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
        let reports = diagnose_why_invisible(
            &snapshot,
            &first.camera,
            Some(&first.entity_ids),
            Some(&first.depth),
            None,
            &[uuid(2)],
        );
        assert_eq!(reports[0].reasons, [WhyInvisibleReason::TransparentOverlay]);
        world.entity_mut(back).insert(identity(1));
        world.entity_mut(front).insert(identity(3));
        let second = capture(&world, &mut renderer);
        let center = at(0., 0.);
        assert_eq!(first.entity_ids[center], hit(&first, 1));
        assert_eq!(second.entity_ids[center], hit(&second, 3));
        assert_eq!(first.depth[center], first.depth[at(1.5, 0.)]);
        assert!(first.depth[center] < 1.);
        let color = &first.rgba[&CaptureAovKind::Color];
        assert!(color == &second.rgba[&CaptureAovKind::Color]);
        let pixel = &color[4 * center..4 * center + 4];
        let other = if mode == BlendMode::Additive {
            188
        } else {
            137
        };
        for (channel, expected) in pixel.iter().zip([188, other, other, 255]) {
            assert!(channel.abs_diff(expected) <= 2, "{mode:?} {pixel:?}");
        }
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn reflected_skin_normal_aov_and_oversized_texture_recovery() {
    let mut renderer = Renderer::new(gpu());
    let mut world = World::new();
    let width = renderer
        .context()
        .device()
        .limits()
        .max_texture_dimension_2d
        + 1;
    let oversized = ImageAsset::new(
        ImageExtent::new(width, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; width as usize * 4],
    )
    .unwrap();
    world.spawn((
        Sprite::from_image(oversized, Vec2::ONE),
        GlobalTransform::default(),
    ));
    let snapshot = FrozenCaptureSnapshot::extract(&world, 1);
    let failed = capture_diagnostic_views(
        &world,
        &mut renderer,
        &snapshot,
        &CapturePlan::all(vec![camera("limit")]),
        &AtomicBool::new(false),
    );
    assert!(matches!(failed, Err(CaptureError::Invalid(_))));
    renderer.check_errors().unwrap();
    let mut world = World::new();
    let mesh = MeshAsset::new(
        vec![Vec3::new(-1., -1., 0.), Vec3::new(1., -1., 0.), Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            normals: Some(vec![Vec3::new(1., 0., 1.).normalize(); 3]),
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1., 0., 0., 0.]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let skin = SkinnedMesh::new(vec![Mat4::from_scale(Vec3::new(-2., 1., 1.))]).unwrap();
    world.spawn((identity(1), Mesh3d::from_mesh(mesh), skin, pos(0., 0., 0.)));
    let view = capture(&world, &mut renderer);
    let center = at(0., 0.);
    assert_eq!(view.entity_ids[center], hit(&view, 1));
    let normal = &view.rgba[&CaptureAovKind::Normal][4 * center..4 * center + 4];
    for (channel, expected) in normal.iter().zip([70, 128, 242, 255]) {
        assert!(channel.abs_diff(expected) <= 1, "{normal:?}");
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn imported_siblings_attribute_only_winning_draws_and_report_skips() {
    use nara_render_data_3d::model_scene::ModelPrimitiveKey;
    use nara_scene::spatial::ChildOf;
    let mut world = World::new();
    let root = world.spawn(identity(1)).id();
    for (slot, x, mode) in [
        (0, -2., AlphaMode::Opaque),
        (1, 0., AlphaMode::Mask { cutoff: 0.5 }),
        (2, 2., AlphaMode::Opaque),
    ] {
        world.spawn((
            ChildOf(root),
            ModelPrimitiveKey {
                node: identity(2).0,
                slot,
            },
            game::quad(-0.6, 0.6, 0.6, None),
            material(Color::WHITE, mode),
            pos(x, 0., 0.),
            if slot == 0 {
                Visibility::Hidden
            } else {
                Visibility::Visible
            },
        ));
    }
    world.spawn((
        identity(3),
        game::quad(-1., 1., 1., None),
        GlobalTransform::from_affine(Affine3A::from_scale(Vec3::ZERO)),
    ));
    let view = capture(&world, &mut Renderer::new(gpu()));
    assert_eq!(view.hits.len(), 2);
    assert_eq!(view.entity_ids[at(-2., 0.)], 0);
    assert_eq!(view.entity_ids[at(0., 0.)], hit(&view, 1));
    assert_eq!(view.entity_ids[at(2., 0.)], hit(&view, 1));
    for hit in &view.hits {
        assert_eq!(hit.key.address.entity_uuid, uuid(1));
        assert_eq!(
            hit.kind,
            if hit.screen_rect[0] > SIDE / 2 {
                SomDrawKind::Mesh3dOpaque
            } else {
                SomDrawKind::Mesh3dCutout
            }
        );
    }
    assert_eq!(
        (view.coverage.skipped_draws, view.coverage.skipped_instances),
        (1, 1)
    );
    assert!(!view.coverage.complete);
}
