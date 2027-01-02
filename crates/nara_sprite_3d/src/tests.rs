use crate::*;
use nara_app::App;
use nara_asset::{
    AssetPlugin,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Vec2, Vec3};
use nara_render_data_3d::Sprite3dPickSnapshot;
use nara_scene::spatial::{GlobalTransform, SpatialPlugin, Transform};
use nara_sprite_anim::{FrameLayout, SpriteFrameState, TextureRegion};
use std::sync::Arc;
pub(crate) fn sprite() -> Sprite3d {
    Sprite3d::new(Arc::new(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 4],
        )
        .unwrap(),
    ))
}

#[test]
fn standing_anchor_and_facing_modes() {
    let global = GlobalTransform::IDENTITY;
    let toward = Vec3::new(1., 1., 0.);
    for (mode, normal) in [
        (Sprite3dFacingMode::Fixed, Vec3::Z),
        (Sprite3dFacingMode::CylindricalY, Vec3::X),
        (Sprite3dFacingMode::Spherical, toward.normalize()),
        (
            Sprite3dFacingMode::TiltedCylindrical {
                pitch_compensation: 0.5,
            },
            Vec3::new(0.9238795, 0.38268343, 0.),
        ),
    ] {
        let p = sprite()
            .with_facing_mode(mode)
            .resolve(&global, Vec2::ONE, toward, None, None)
            .pose;
        assert_eq!(p.relative_center(Vec3::ZERO), p.up);
        assert!(p.right.cross(p.up).normalize().abs_diff_eq(normal, 1e-5));
    }
}
#[test]
fn directional_slices_and_mirrored_sockets_are_view_local() {
    let transform = GlobalTransform::IDENTITY;
    let sprite = sprite().with_facing_mode(Sprite3dFacingMode::Fixed);
    for (mode, count) in [
        (Sprite3dDirectionMode::FourWay, 4),
        (Sprite3dDirectionMode::EightWay, 8),
    ] {
        let directions = Sprite3dDirectionalSet {
            mode,
            logical_facing: Vec3::Z,
            slices: (0..count)
                .map(|i| Sprite3dSlice {
                    uv_rect: TextureRegion::new(
                        Vec2::new(i as f32 / count as f32, 0.),
                        Vec2::new(1. / count as f32, 1.),
                    ),
                    flip_x: i >= count / 2,
                    sockets: vec![Sprite3dSocket {
                        name: "hand".into(),
                        offset: Vec2::new(0.25, 0.),
                    }],
                })
                .collect(),
            grid: None,
        };
        for i in 0..count {
            let angle = std::f32::consts::TAU * (i as f32 / count as f32);
            let toward = Vec3::new(angle.sin(), 0., angle.cos());
            let card = sprite.resolve(&transform, Vec2::ONE, toward, Some(&directions), None);
            assert_eq!(card.region, directions.slices[i].uv_rect);
            let hand = sprite
                .resolve_socket_world_position("hand", &transform, toward, Some(&directions), None)
                .unwrap();
            assert_eq!(
                hand,
                Vec3::new(if i < count / 2 { 0.25 } else { -0.25 }, 0.5, 0.)
            );
        }
    }
}
#[test]
fn trimmed_animation_uses_canvas_pivot_and_socket_before_mirroring() {
    let region = TextureRegion::new(Vec2::splat(0.25), Vec2::splat(0.5));
    let frame = SpriteFrameState {
        region: Some(region),
        layout: Some(Arc::new(FrameLayout {
            source_size: [16, 16],
            trimmed_size: [8, 4],
            sprite_source_offset: [0, 4],
            pivot: Some([8., 16.]),
            sockets: [("hand".into(), [4., 6.])].into(),
        })),
        frame_index: 1,
    };
    let transform = GlobalTransform::IDENTITY;
    let sprite = sprite().with_flip_x(true);
    let card = sprite.resolve(
        &transform,
        geometry::card_scale(&transform, None),
        Vec3::Z,
        None,
        Some(&frame),
    );
    assert_eq!(card.region, region);
    assert_eq!(
        card.pose.relative_center(Vec3::ZERO),
        Vec3::new(0.25, 0.625, 0.)
    );
    assert_eq!(card.pose.right, Vec3::X * 0.25);
    assert_eq!(card.pose.up, Vec3::Y * 0.125);
    assert_eq!(
        sprite.resolve_socket_world_position("hand", &transform, Vec3::Z, None, Some(&frame)),
        Some(card.pose.relative_center(Vec3::ZERO))
    );
}
#[test]
fn headless_simulation_publishes_and_removes_fallback_quads() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Sprite3dSimulationPlugin))
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((sprite().with_flip_x(true), Transform::from_xyz(1., 2., 3.)))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let q = &app
        .world()
        .resource::<Sprite3dPickSnapshot>()
        .quads_for_view(None)[0];
    assert_eq!(q.entity, entity);
    assert_eq!(q.center, Vec3::new(1., 2.5, 3.));
    assert!(q.image.is_some() && q.flip_x);
    app.world_mut().unwrap().despawn(entity);
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(app.world().resource::<Sprite3dPickSnapshot>().is_empty());
}

#[test]
fn mirrored_single_sided_cards_keep_winding_and_compose_uv_flips() {
    for mode in [
        Sprite3dFacingMode::Fixed,
        Sprite3dFacingMode::Spherical,
        Sprite3dFacingMode::CylindricalY,
    ] {
        for (scale, flips) in [
            (Vec3::new(-2., 3., 1.), (false, false)),
            (Vec3::new(2., -3., 1.), (true, true)),
        ] {
            let transform = GlobalTransform::from(Transform::from_scale(scale));
            let mut sprite = sprite().with_flip_x(true).with_facing_mode(mode);
            sprite.double_sided = false;
            let card = sprite.resolve(
                &transform,
                geometry::card_scale(&transform, None),
                Vec3::Z,
                None,
                None,
            );
            assert_eq!((card.flip_x, card.flip_y), flips);
            assert_eq!(card.pose.right, Vec3::X);
            assert_eq!(card.pose.up, Vec3::Y * 1.5);
            assert!(card.pose.right.cross(card.pose.up).z > 0.);
        }
    }
}

#[test]
fn authored_card_mirrors_survive_parent_rotation_and_ignore_normal_scale() {
    for parent in [
        Transform::default(),
        Transform::from_rotation_y(2.4),
        Transform::from_rotation_z(2.1),
    ] {
        for (scale, flips) in [
            (Vec3::new(1., 1., -1.), (false, false)),
            (Vec3::new(-1., -1., 1.), (true, true)),
            (Vec3::new(-1., 1., -1.), (true, false)),
            (Vec3::new(1., -1., 1.), (false, true)),
        ] {
            let local = Transform::from_scale(scale);
            let global = GlobalTransform::from_affine(parent.affine() * local.affine());
            let signed = geometry::card_scale(&global, Some(&local));
            if parent == Transform::default() {
                assert_eq!(geometry::card_scale(&global, None), signed);
            }
            for mode in [
                Sprite3dFacingMode::Fixed,
                Sprite3dFacingMode::Spherical,
                Sprite3dFacingMode::CylindricalY,
            ] {
                let card =
                    sprite()
                        .with_facing_mode(mode)
                        .resolve(&global, signed, Vec3::Z, None, None);
                assert_eq!((card.flip_x, card.flip_y), flips);
                let rotation = if mode == Sprite3dFacingMode::Fixed {
                    parent.rotation
                } else {
                    nara_core::Quat::IDENTITY
                };
                assert!(card.pose.right.abs_diff_eq(rotation * Vec3::X * 0.5, 1e-5));
                assert!(card.pose.up.abs_diff_eq(rotation * Vec3::Y * 0.5, 1e-5));
                assert!(card.pose.right.cross(card.pose.up).dot(rotation * Vec3::Z) > 0.);
            }
        }
    }
}

#[test]
fn local_mirror_survives_rotated_parent_and_small_offsets_survive_large_anchor() {
    let s = sprite().with_size(Vec2::new(1., 0.08));
    let local = Transform::from_scale(Vec3::new(-1., 1., -1.));
    let global = GlobalTransform::from_transform(Transform {
        translation: Vec3::Y * 1048576.,
        rotation: nara_core::Quat::from_rotation_y(0.7),
        ..local
    });
    let dirs = Sprite3dDirectionalSet {
        slices: vec![
            Sprite3dSlice {
                sockets: vec![Sprite3dSocket {
                    name: "hand".into(),
                    offset: Vec2::X * 0.25
                }],
                ..Sprite3dSlice::new(TextureRegion::FULL)
            };
            4
        ],
        ..Default::default()
    };
    let card = s.resolve_card(&global, Some(&local), Vec3::Z, Some(&dirs), None);
    assert_eq!(card.pose.relative_center(global.translation()).y, 0.04);
    let mut batch = nara_render_data_3d::Sprite3dPickBatch::default();
    let q = card
        .pick_quad(nara_ecs::Entity::PLACEHOLDER, &s, s.render_layers, None)
        .unwrap();
    batch.push(q, card.pose.anchor, card.pose.local_center_offset);
    let ray = nara_core::Ray3d::new(global.translation() + Vec3::Z, Vec3::NEG_Z).unwrap();
    assert_eq!(batch.intersect(0, ray, 2.).unwrap().uv.y, 1.);
    for x in [0., 0.25] {
        let ray = nara_core::Ray3d::new(ray.origin() + Vec3::X * x, Vec3::NEG_Z).unwrap();
        assert_eq!(
            card.intersect_ray(nara_ecs::Entity::PLACEHOLDER, &s, None, ray, 2.)
                .unwrap()
                .uv,
            batch.intersect(0, ray, 2.).unwrap().uv
        );
    }
    assert!(
        card.pick_quad(nara_ecs::Entity::PLACEHOLDER, &s, s.render_layers, None)
            .unwrap()
            .flip_x
    );
    assert!(
        s.resolve_socket_with_local("hand", &global, Some(&local), Vec3::Z, Some(&dirs), None)
            .unwrap()
            .x
            < 0.
    );
}

#[test]
fn simulation_shares_resident_atlas_across_entities_and_frames() {
    use nara_asset::{AssetSlot, Assets, allocate_anonymous_handle};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Sprite3dSimulationPlugin))
        .unwrap();
    let mut card = sprite();
    let image = card.image.inline_asset().unwrap().as_ref().clone();
    let handle = allocate_anonymous_handle().unwrap();
    let mut images = Assets::<ImageAsset>::default();
    images.insert(handle, image);
    let world = app.world_mut().unwrap();
    world.insert_resource(images);
    card.image = AssetSlot::handle(handle);
    for _ in 0..32 {
        world.spawn((card.clone(), Transform::IDENTITY));
    }
    let mut old = None;
    for _ in 0..2 {
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let quads = app
            .world()
            .resource::<Sprite3dPickSnapshot>()
            .quads_for_view(None);
        assert_eq!(quads.len(), 32);
        for quad in quads {
            let image = quad.image.as_ref().unwrap();
            assert!(Arc::ptr_eq(image, old.get_or_insert_with(|| image.clone())));
        }
    }
}

#[test]
fn sheared_parent_preserves_directional_facing_and_explicit_override() {
    let parent = Transform::from_scale(Vec3::new(4., 1., 0.5));
    let child = Transform::from_rotation_y(0.8);
    let global = GlobalTransform::from_affine(parent.affine() * child.affine());
    assert!(global.to_transform().is_none());
    let mut directions = Sprite3dDirectionalSet::default();
    assert_eq!(directions.resolve_for_view(&global, Vec3::X).index, 0);
    directions.logical_facing = Vec3::Z;
    assert_eq!(directions.resolve_for_view(&global, Vec3::X).index, 1);
}

#[test]
fn local_pick_api_retains_subpixel_offset_and_mirrored_uv() {
    let sprite = sprite().with_size(Vec2::new(1., 0.08));
    let local = Transform::from_scale(Vec3::new(-1., 1., 1.));
    let parent = Transform::from_rotation_y(0.6);
    let mut affine = parent.affine() * local.affine();
    affine.translation.y = 1048576.;
    let global = GlobalTransform::from_affine(affine);
    let pick = sprite
        .pick_quad_with_local(
            nara_ecs::Entity::PLACEHOLDER,
            &global,
            Some(&local),
            sprite.render_layers,
            None,
        )
        .unwrap();
    assert!(pick.quad.flip_x);
    assert_eq!(pick.pose.local_center_offset.y, 0.04);
    let ray = nara_core::Ray3d::new(global.translation() + global.back(), -global.back()).unwrap();
    let hit = pick.intersect_ray(ray, 2.).unwrap();
    assert!(hit.uv.abs_diff_eq(Vec2::new(0.5, 1.), 1e-5));
}

#[test]
fn simulation_without_asset_plugin_hydrates_and_releases_only_owned_sprites() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Sprite3dSimulationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let [owned, replaced] = std::array::from_fn(|_| {
        world
            .spawn((Sprite3dSource::default(), Transform::IDENTITY))
            .id()
    });
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(!world.contains_resource::<nara_asset::AssetServer>());
    assert!(world.get::<Sprite3d>(owned).is_some());
    world
        .entity_mut(replaced)
        .insert(sprite().with_sort_order(42.));
    for id in [owned, replaced] {
        world.entity_mut(id).remove::<Sprite3dSource>();
    }
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    assert!(app.world().get::<Sprite3d>(owned).is_none());
    assert_eq!(
        app.world().get::<Sprite3d>(replaced).unwrap().sort_order,
        42.
    );
}

#[test]
fn fixed_edge_pivot_mirrors_the_canvas_and_trim_around_the_anchor() {
    let card = sprite()
        .with_facing_mode(Sprite3dFacingMode::Fixed)
        .with_size(Vec2::new(2., 4.))
        .with_pivot(Vec2::splat(-0.5))
        .with_trim_offset(Vec2::new(0.125, 0.25));
    for scale in [Vec3::new(-1., 1., 1.), Vec3::new(1., -1., 1.)] {
        let local = Transform::from_scale(scale);
        let global = GlobalTransform::from(local);
        let resolved = card.resolve_card(&global, Some(&local), Vec3::Z, None, None);
        assert_eq!(
            resolved.pose.local_center_offset,
            Vec3::new(1.25, 3., 0.) * scale
        );
        assert_eq!(resolved.foot_y, if scale.y < 0. { -4. } else { 0. });
        assert!(resolved.pose.right.cross(resolved.pose.up).z > 0.);
    }
}

#[test]
fn reflected_parents_preserve_fixed_front_and_transformed_pivot() {
    let sprite = sprite()
        .with_facing_mode(Sprite3dFacingMode::Fixed)
        .with_pivot(Vec2::splat(-0.5));
    let child = Transform::from_rotation_z(0.31);
    for scale in [Vec3::new(-2., 1., 1.), Vec3::new(1., -3., 1.)] {
        let parent = Transform::from_rotation_y(0.7).with_scale(scale);
        let affine = parent.affine() * child.affine();
        let global = GlobalTransform::from_affine(affine);
        let card = sprite.resolve_card(&global, Some(&child), Vec3::Z, None, None);
        assert!(card.flip_x ^ card.flip_y);
        assert!(card.pose.right.cross(card.pose.up).dot(global.back()) > 0.);
        assert!(
            card.pose
                .local_center_offset
                .abs_diff_eq(affine.transform_vector3(Vec3::new(0.5, 0.5, 0.)), 1e-5)
        );
    }
}

#[test]
fn billboards_keep_camera_roll_through_both_poles_and_handle_invalid_directions() {
    for mode in [
        Sprite3dFacingMode::CylindricalY,
        Sprite3dFacingMode::Spherical,
        Sprite3dFacingMode::TiltedCylindrical {
            pitch_compensation: 0.6,
        },
    ] {
        let sprite = sprite().with_facing_mode(mode);
        for pole in [Vec3::Y, Vec3::NEG_Y] {
            for right in [Vec3::X, Vec3::Z, Vec3::NEG_X] {
                let resolve = |dir| {
                    sprite
                        .resolve_with_basis(
                            &GlobalTransform::IDENTITY,
                            Vec2::ONE,
                            dir,
                            Some(right),
                            None,
                            None,
                        )
                        .pose
                };
                let center = resolve(pole);
                assert!(center.right.abs_diff_eq(right * 0.5, 1e-5));
                for delta in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
                    let next = resolve(pole + delta * 1e-5);
                    assert!(next.right.abs_diff_eq(center.right, 1e-4));
                    assert!(next.up.abs_diff_eq(center.up, 1e-4));
                    assert!(next.right.dot(next.up).abs() < 1e-6);
                }
            }
        }
        for dir in [Vec3::NAN, Vec3::INFINITY, Vec3::new(0., f32::NAN, 1.)] {
            let card = sprite.resolve_card(&GlobalTransform::IDENTITY, None, dir, None, None);
            assert!(card.pose.checked_center(Vec3::ZERO).is_some() && card.foot_y.is_finite());
        }
    }
}

#[test]
fn frame_layout_pivot_drives_foot_y_flip_trim_invariance_and_sort_parity() {
    let custom_pivot_frame =
        |offset: [u32; 2], trimmed: [u32; 2], pivot: Option<[f32; 2]>| SpriteFrameState {
            region: Some(TextureRegion::FULL),
            layout: Some(Arc::new(FrameLayout {
                source_size: [16, 16],
                sprite_source_offset: offset,
                trimmed_size: trimmed,
                pivot,
                sockets: Default::default(),
            })),
            frame_index: 0,
        };

    // Custom layout pivot at bottom-center [8, 16] must override Sprite3d::pivot = center [0, 0].
    let anchored_feet = sprite()
        .with_facing_mode(Sprite3dFacingMode::Fixed)
        .with_size(Vec2::new(2., 4.))
        .with_pivot(Vec2::ZERO)
        .with_sort_mode(Sprite3dSortMode::FootY { bias: 0. });
    let static_feet = sprite()
        .with_facing_mode(Sprite3dFacingMode::Fixed)
        .with_size(Vec2::new(2., 4.))
        .with_pivot(Vec2::new(0., -0.5))
        .with_sort_mode(Sprite3dSortMode::FootY { bias: 0. });

    let frame_a = custom_pivot_frame([2, 2], [8, 10], Some([8., 16.]));
    let frame_b = custom_pivot_frame([5, 6], [4, 6], Some([8., 16.]));
    let global = GlobalTransform::from(Transform::from_xyz(0., 3., 0.));

    // 1. Custom pivot matches static bottom-anchored sprite and is invariant to per-frame trim.
    let card_a = anchored_feet.resolve_card(&global, None, Vec3::Z, None, Some(&frame_a));
    let card_b = anchored_feet.resolve_card(&global, None, Vec3::Z, None, Some(&frame_b));
    let card_static = static_feet.resolve_card(&global, None, Vec3::Z, None, None);
    assert_eq!(card_a.foot_y, 3.);
    assert_eq!(card_b.foot_y, card_a.foot_y);
    assert_eq!(card_a.foot_y, card_static.foot_y);

    // 2. flip_y = true (explicit) matches flipped untrimmed canvas bottom edge.
    let card_flip_y = anchored_feet.clone().with_flip_y(true).resolve_card(
        &global,
        None,
        Vec3::Z,
        None,
        Some(&frame_a),
    );
    assert_eq!(card_flip_y.foot_y, -1.);

    // 3. Fixed + scale.y = -1.0 matches static bottom-anchored sprite under the same scale.
    let mirrored_local = Transform::from_xyz(0., 3., 0.).with_scale(Vec3::new(1., -1., 1.));
    let mirrored_global = GlobalTransform::from(mirrored_local);
    let card_mirrored = anchored_feet.resolve_card(
        &mirrored_global,
        Some(&mirrored_local),
        Vec3::Z,
        None,
        Some(&frame_a),
    );
    let static_mirrored =
        static_feet.resolve_card(&mirrored_global, Some(&mirrored_local), Vec3::Z, None, None);
    assert_eq!(card_mirrored.foot_y, -1.);
    assert_eq!(card_mirrored.foot_y, static_mirrored.foot_y);

    // 4. Layout with custom offset pivot [8, 12] (0.25 from bottom -> foot_y = anchor.y - 1.0)
    // and layout with pivot = None (falls back to Sprite3d::pivot) match static equivalents.
    let offset_frame = custom_pivot_frame([0, 4], [10, 8], Some([8., 12.]));
    let card_offset = anchored_feet.resolve_card(&global, None, Vec3::Z, None, Some(&offset_frame));
    let static_offset = static_feet
        .clone()
        .with_pivot(Vec2::new(0., -0.25))
        .resolve_card(&global, None, Vec3::Z, None, None);
    assert_eq!(card_offset.foot_y, 2.);
    assert_eq!(card_offset.foot_y, static_offset.foot_y);

    let no_pivot_frame = custom_pivot_frame([2, 2], [8, 10], None);
    let card_fallback =
        anchored_feet.resolve_card(&global, None, Vec3::Z, None, Some(&no_pivot_frame));
    let static_center = anchored_feet.resolve_card(&global, None, Vec3::Z, None, None);
    assert_eq!(card_fallback.foot_y, 1.);
    assert_eq!(card_fallback.foot_y, static_center.foot_y);

    // 5. Sprite3dSortMode::FootY draw/pick sort_key parity against a static Sprite3d.
    let pick_anim = card_a
        .pick_quad(
            nara_ecs::Entity::PLACEHOLDER,
            &anchored_feet,
            anchored_feet.render_layers,
            None,
        )
        .unwrap();
    let pick_static = card_static
        .pick_quad(
            nara_ecs::Entity::PLACEHOLDER,
            &static_feet,
            static_feet.render_layers,
            None,
        )
        .unwrap();
    assert_eq!(pick_anim.sort_key, pick_static.sort_key);

    // Character with higher feet sorts behind (smaller sort_key) than one with lower feet.
    let lower_global = GlobalTransform::from(Transform::from_xyz(0., 2.5, 0.));
    let pick_lower = anchored_feet
        .resolve_card(&lower_global, None, Vec3::Z, None, Some(&frame_b))
        .pick_quad(
            nara_ecs::Entity::PLACEHOLDER,
            &anchored_feet,
            anchored_feet.render_layers,
            None,
        )
        .unwrap();
    assert!(pick_lower.sort_key > pick_anim.sort_key);
}

#[test]
fn directional_grid_resolves_four_way_eight_way_and_mirrored_five_rows_across_frames_and_offsets() {
    let transform = GlobalTransform::IDENTITY;
    let base = sprite().with_facing_mode(Sprite3dFacingMode::Fixed);

    // 4-way grid with 4 columns and 8 rows (two 4-row actions).
    let mut dirs4 = Sprite3dDirectionalSet::four_way_grid(4, 8).with_logical_facing(Vec3::Z);
    for (dir_idx, toward) in [Vec3::Z, Vec3::X, Vec3::NEG_Z, Vec3::NEG_X]
        .into_iter()
        .enumerate()
    {
        for frame_index in 0..6u32 {
            let frame = SpriteFrameState {
                region: Some(TextureRegion::new(Vec2::new(0.5, 0.5), Vec2::splat(0.5))),
                layout: None,
                frame_index,
            };
            let card = base.resolve(&transform, Vec2::ONE, toward, Some(&dirs4), Some(&frame));
            let expected_col = (frame_index % 4) as f32 * 0.25;
            let expected_row = dir_idx as f32 * 0.125;
            assert!(
                card.region
                    .min
                    .abs_diff_eq(Vec2::new(expected_col, expected_row), 1e-6)
            );
            assert!(card.region.size.abs_diff_eq(Vec2::new(0.25, 0.125), 1e-6));
            assert!(!card.flip_x);
        }
    }
    // Switching action via row_offset and col_range works in O(1) without rebuilding.
    if let Some(grid) = dirs4.grid.as_mut() {
        grid.row_offset = 4;
        grid.col_start = 1;
        grid.col_count = 2;
        grid.frame_col = 1;
    }
    let no_frame = base.resolve(&transform, Vec2::ONE, Vec3::X, Some(&dirs4), None);
    assert!(
        no_frame
            .region
            .min
            .abs_diff_eq(Vec2::new(0.5, 5.0 / 8.0), 1e-6)
    );

    // 5-row mirrored 8-way grid with sockets.
    let mut dirs8 =
        Sprite3dDirectionalSet::eight_way_mirrored_five_rows(4, 10).with_logical_facing(Vec3::Z);
    if let Some(grid) = dirs8.grid.as_mut() {
        for row in &mut grid.direction_rows {
            row.sockets.push(Sprite3dSocket {
                name: "hand".into(),
                offset: Vec2::new(0.25, 0.0),
            });
        }
    }
    let expected = [
        (0u32, false),
        (1, false),
        (2, false),
        (3, false),
        (4, false),
        (3, true),
        (2, true),
        (1, true),
    ];
    let frame = SpriteFrameState {
        region: None,
        layout: None,
        frame_index: 3,
    };
    for (i, (exp_row, exp_flip)) in expected.into_iter().enumerate() {
        let angle = std::f32::consts::TAU * (i as f32 / 8.0);
        let toward = Vec3::new(angle.sin(), 0.0, angle.cos());
        let card = base.resolve(&transform, Vec2::ONE, toward, Some(&dirs8), Some(&frame));
        assert!(
            card.region
                .min
                .abs_diff_eq(Vec2::new(0.75, exp_row as f32 / 10.0), 1e-6)
        );
        assert_eq!(card.flip_x, exp_flip, "dir {i}");
        let hand = base
            .resolve_socket_world_position("hand", &transform, toward, Some(&dirs8), Some(&frame))
            .unwrap();
        assert_eq!(hand.x, if exp_flip { -0.25 } else { 0.25 });
        let pick = base
            .pick_quad(
                nara_ecs::Entity::PLACEHOLDER,
                &transform,
                toward,
                Some(&dirs8),
                Some(&frame),
                base.render_layers,
                None,
            )
            .unwrap();
        assert!(pick.uv_min.abs_diff_eq(card.region.min, 1e-6));
        assert_eq!(pick.flip_x, exp_flip);
    }
}

#[test]
fn headless_simulation_composites_layered_pick_alpha_union_and_fallback() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Sprite3dSimulationPlugin))
        .unwrap();
    let left_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 0, 0, 255, 0, 0, 0, 0],
        )
        .unwrap(),
    );
    let right_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0, 0, 0, 0, 0, 255, 0, 255],
        )
        .unwrap(),
    );
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Sprite3d::new(Arc::clone(&left_img))
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed)
                .with_filter_mode(Sprite3dFilterMode::Nearest),
            Sprite3dLayers::new(vec![
                Sprite3dLayer::new(Arc::clone(&left_img)),
                Sprite3dLayer::new(Arc::clone(&right_img)),
            ]),
            Transform::IDENTITY,
        ))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let q = app
        .world()
        .resource::<Sprite3dPickSnapshot>()
        .quads_for_view(None)[0]
        .clone();
    assert_eq!(q.entity, entity);
    assert_eq!(q.layer_images.len(), 2);
    let left_ray = nara_core::Ray3d::new(Vec3::new(-0.25, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    let right_ray = nara_core::Ray3d::new(Vec3::new(0.25, 0.0, 2.0), Vec3::NEG_Z).unwrap();
    assert!(q.intersect_ray(left_ray, 5.0).is_some());
    assert!(q.intersect_ray(right_ray, 5.0).is_some());

    // Hiding the right layer removes right-side hits.
    app.world_mut()
        .unwrap()
        .get_mut::<Sprite3dLayers>(entity)
        .unwrap()
        .layers[1]
        .visible = false;
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let q2 = app
        .world()
        .resource::<Sprite3dPickSnapshot>()
        .quads_for_view(None)[0]
        .clone();
    assert!(q2.intersect_ray(left_ray, 5.0).is_some());
    assert!(q2.intersect_ray(right_ray, 5.0).is_none());

    // Hiding all layers falls back cleanly to Sprite3d::image (left_img).
    app.world_mut()
        .unwrap()
        .get_mut::<Sprite3dLayers>(entity)
        .unwrap()
        .layers[0]
        .visible = false;
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let q3 = app
        .world()
        .resource::<Sprite3dPickSnapshot>()
        .quads_for_view(None)[0]
        .clone();
    assert!(q3.layer_images.is_empty());
    assert!(q3.intersect_ray(left_ray, 5.0).is_some());
    assert!(q3.intersect_ray(right_ray, 5.0).is_none());
}

#[test]
fn depth_map_and_bloom_contribution_sanitize_non_finite_values() {
    let base = sprite();
    let depth_img = base.image.clone();
    let s = base
        .with_bloom_contribution(f32::NAN)
        .with_depth_map(
            Sprite3dDepthMap::new(depth_img, f32::INFINITY, f32::NEG_INFINITY)
                .with_axis(Sprite3dDepthMapAxis::ViewRay),
        )
        .sanitized();
    assert_eq!(s.bloom_contribution, 1.0);
    let dm = s.depth_map.as_ref().unwrap();
    assert_eq!(dm.near_offset, 0.0);
    assert_eq!(dm.far_offset, 0.0);
    assert_eq!(dm.axis, Sprite3dDepthMapAxis::ViewRay);

    assert_eq!(
        sprite()
            .with_bloom_contribution(-0.5)
            .sanitized()
            .bloom_contribution,
        0.0
    );
    assert_eq!(
        sprite()
            .with_bloom_contribution(2.5)
            .sanitized()
            .bloom_contribution,
        1.0
    );
}

#[test]
fn directional_grid_uv_stays_valid_for_every_cols_and_rows_up_to_sixteen() {
    let base_regions = [
        TextureRegion::FULL,
        TextureRegion::new(Vec2::new(0.1, 0.2), Vec2::new(0.7, 0.6)),
        TextureRegion::new(
            Vec2::new(1.0 / 7.0, 1.0 / 11.0),
            Vec2::new(6.0 / 7.0, 10.0 / 11.0),
        ),
    ];
    for cols in 1..=16u32 {
        for rows in 1..=16u32 {
            let grid = Sprite3dDirectionalGrid::uniform(
                cols,
                rows,
                (0..rows).map(Sprite3dDirectionalRow::new).collect(),
            );
            for base_uv in base_regions {
                let parent_max = if base_uv == TextureRegion::FULL {
                    Vec2::ONE
                } else {
                    base_uv.max()
                };
                for row in 0..rows {
                    for col in 0..cols {
                        let frame = SpriteFrameState {
                            region: None,
                            layout: None,
                            frame_index: col,
                        };
                        let region = grid.resolve_region(row, Some(&frame), base_uv);
                        assert!(
                            region.is_valid_uv(),
                            "invalid uv for cols={cols} rows={rows} col={col} row={row} base={base_uv:?}: {region:?}"
                        );
                        assert!(
                            region.max().x <= parent_max.x && region.max().y <= parent_max.y,
                            "region exceeded parent bounds for cols={cols} rows={rows} col={col} row={row}: {region:?} > {parent_max:?}"
                        );
                    }
                }
            }
        }
    }

    // Explicit regression: 7-column 4-way grid on last frame (frame 6) must pass UV validation and picking.
    let dirs = Sprite3dDirectionalSet::four_way_grid(7, 4).with_logical_facing(Vec3::Z);
    let last_frame = SpriteFrameState {
        region: None,
        layout: None,
        frame_index: 6,
    };
    let s = sprite().with_facing_mode(Sprite3dFacingMode::Fixed);
    let card = s.resolve(
        &GlobalTransform::IDENTITY,
        Vec2::ONE,
        Vec3::Z,
        Some(&dirs),
        Some(&last_frame),
    );
    assert!(
        card.region.is_valid_uv(),
        "frame 6 region={:?}",
        card.region
    );
    assert!(card.region.max().x <= 1.0);
    assert!(
        s.pick_quad(
            nara_ecs::Entity::PLACEHOLDER,
            &GlobalTransform::IDENTITY,
            Vec3::Z,
            Some(&dirs),
            Some(&last_frame),
            s.render_layers,
            None,
        )
        .is_some()
    );
}

#[test]
fn headless_simulation_publishes_depth_map_onto_pick_quads() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Sprite3dSimulationPlugin))
        .unwrap();
    let depth_img = Arc::new(
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0, 0, 0, 255],
        )
        .unwrap(),
    );
    let rear = app
        .world_mut()
        .unwrap()
        .spawn((
            sprite()
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed)
                .with_depth_map(Sprite3dDepthMap::new(Arc::clone(&depth_img), 1.5, -1.5)),
            Transform::from_xyz(0.0, 0.0, 0.0),
        ))
        .id();
    let front = app
        .world_mut()
        .unwrap()
        .spawn((
            sprite()
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed),
            Transform::from_xyz(0.0, 0.0, 0.5),
        ))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let quads = app
        .world()
        .resource::<Sprite3dPickSnapshot>()
        .quads_for_view(None);
    let q_rear = quads.iter().find(|q| q.entity == rear).unwrap();
    let q_front = quads.iter().find(|q| q.entity == front).unwrap();
    assert!(q_rear.depth_map.is_some());
    assert!(q_front.depth_map.is_none());
    let ray = nara_core::Ray3d::new(Vec3::new(0.0, 0.0, 6.0), Vec3::NEG_Z).unwrap();
    let hit_rear = q_rear.intersect_ray(ray, 10.0).unwrap();
    let hit_front = q_front.intersect_ray(ray, 10.0).unwrap();
    assert!((hit_rear.distance - 4.5).abs() < 1e-5);
    assert!((hit_front.distance - 5.5).abs() < 1e-5);
    assert!(hit_rear.distance < hit_front.distance);
}

#[test]
fn face_guard_lighting_parameters_sanitize_and_hydrate_cleanly() {
    let bad = sprite()
        .with_directional_shadow_strength(f32::NAN)
        .with_min_diffuse_luminance(f32::NEG_INFINITY)
        .with_max_diffuse_multiplier(f32::INFINITY)
        .sanitized();
    assert_eq!(bad.directional_shadow_strength, 1.0);
    assert_eq!(bad.min_diffuse_luminance, 0.0);
    assert_eq!(bad.max_diffuse_multiplier, 0.0);

    let clamped = sprite()
        .with_directional_shadow_strength(1.8)
        .with_min_diffuse_luminance(-0.2)
        .with_max_diffuse_multiplier(-1.0)
        .sanitized();
    assert_eq!(clamped.directional_shadow_strength, 1.0);
    assert_eq!(clamped.min_diffuse_luminance, 0.0);
    assert_eq!(clamped.max_diffuse_multiplier, 0.0);

    let source = Sprite3dSource {
        directional_shadow_strength: 0.45,
        min_diffuse_luminance: 0.18,
        max_diffuse_multiplier: 1.75,
        ..Default::default()
    };
    let hydrated = Sprite3d::from(&source);
    assert_eq!(hydrated.directional_shadow_strength, 0.45);
    assert_eq!(hydrated.min_diffuse_luminance, 0.18);
    assert_eq!(hydrated.max_diffuse_multiplier, 1.75);
}
