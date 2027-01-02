#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use nara_app::App;
use nara_asset::{
    AssetPlugin,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraCut3d, CameraProjection, DirectionalLight, Mesh3d, MotionVectors3d,
    MsaaSamples, PointLight, Render3dCorePlugin, Render3dShared, ShadowConfig3d, ShadowFilterMode,
    StandardMaterial, TaaSettings, geometry,
};
use nara_render_core::{Extent2d, RenderPlugin, RenderTarget, gpu::RenderFrameOutput};
use nara_scene::spatial::{SpatialPlugin, Transform};
use nara_sprite_3d::prelude::*;
mod support;
use support::{Scene, WIDTH, white};

fn sun(world: &mut World, direction: Vec3) {
    world.spawn((
        DirectionalLight {
            intensity: 2.,
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::IDENTITY.with_looking_to(direction, Vec3::Y),
    ));
}
fn changes(a: &[u8], b: &[u8], channel: usize) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(x, y)| y[channel].saturating_sub(x[channel]) > 4)
        .count()
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn uc1_sprite_only_scene_renders_without_terrain_and_with_shadows_and_lighting() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    let id = scene.sprite;
    let ambient = scene.render("no-cascades");
    assert!(
        ambient
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[1] > p[0].saturating_add(20))
    );
    scene.change(|w| sun(w, Vec3::new(0.7, -1., 0.45)));
    let lit = scene.render("scout");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().shadow_policy = Sprite3dShadowPolicy::None);
    let unshadowed = scene.render("no-caster");
    // The light-facing card must not cast a hard line across the face.
    for x in 112..144 {
        let start = (112 * WIDTH as usize + x) * 4;
        assert!(
            lit[start..start + 3]
                .iter()
                .zip(&unshadowed[start..start + 3])
                .all(|(a, b)| a.abs_diff(*b) <= 3)
        );
    }
    assert!(changes(&lit, &unshadowed, 0) > 40, "missing ground shadow");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().flash_white = 1.);
    assert!(changes(&unshadowed, &scene.render("hit-flash"), 2) > 300);
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn pcss_penumbra_differs_from_hard_pcf_on_sprite_receiver() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    scene.change(|w| {
        sun(w, Vec3::new(1., 0., -1.));
        w.get_mut::<Sprite3d>(id).unwrap().shadow_policy = Sprite3dShadowPolicy::None;
        w.spawn((
            white()
                .with_size(Vec2::splat(0.6))
                .with_shadow_policy(Sprite3dShadowPolicy::FollowTransform),
            Transform::from_xyz(-1.4, 0., 1.4),
        ));
    });
    let hard = scene.render("pcf");
    scene.change(|w| {
        w.insert_resource(ShadowFilterMode::Pcss {
            light_angular_radius: 0.08,
            pcss_penumbra_scale: 2.,
        })
    });
    let soft = scene.render("pcss");
    let delta = hard
        .as_chunks::<4>()
        .0
        .iter()
        .zip(soft.as_chunks::<4>().0)
        .enumerate()
        .filter(|(i, (a, b))| {
            let i = *i as u32;
            (70..186).contains(&(i % WIDTH))
                && (70..186).contains(&(i / WIDTH))
                && a[0].abs_diff(b[0]) > 3
        })
        .count();
    assert!(delta > 40, "only {delta} receiver pixels changed");
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn surface_outputs_1x_and_4x_msaa_normals_velocity_reactive_mask() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut scene = Scene::new(samples, true, false);
        let id = scene.sprite;
        let camera = scene.camera;
        scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().normal_bend = 0.5);
        let (normal, velocity, mask) = scene.surfaces();
        assert_eq!(velocity, Vec2::ZERO);
        if samples == MsaaSamples::Off {
            let report = scene.runner.renderer().admission_reports().first().unwrap();
            assert!(matches!(
                report.resolved.reconstruction,
                nara_render_core::gpu::ReconstructionMode::BuiltinTier0
                    | nara_render_core::gpu::ReconstructionMode::BuiltinTier1
            ));
        }
        for (value, expected) in normal.into_iter().zip([
            0.,
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
            1.,
        ]) {
            assert!((value - expected).abs() < 0.002, "{normal:?}");
        }
        assert!(mask.abs_diff(217) <= 1, "mask {mask}");
        scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation.x = 0.25);
        let (_, velocity, _) = scene.surfaces();
        assert!(
            velocity.abs_diff_eq(Vec2::X * 0.0625, 0.0002),
            "{samples:?} {velocity}"
        );
        scene.change(|w| {
            w.entity_mut(camera).insert(CameraCut3d::default());
            w.get_mut::<Transform>(id).unwrap().translation.x = 0.5;
        });
        assert_eq!(scene.surfaces().1, Vec2::ZERO);
    }
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn steady_frames_zero_gpu_allocations() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    scene.change(|w| sun(w, Vec3::new(0.5, -1., -0.3)));
    for _ in 0..2 {
        scene.frame();
    }
    for i in 0..8 {
        let work = scene.frame().report.work;
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "steady {i}"
        );
    }
}
#[test]
#[ignore = "requires a Vulkan adapter"]
fn local_shadow_multi_tile_isolation() {
    let mut scene = Scene::new(MsaaSamples::Off, false, true);
    let id = scene.sprite;
    scene.change(|w| {
        for (x, color) in [
            (-1.5, Color::rgba(1., 0., 0., 1.)),
            (1.5, Color::rgba(0., 0., 1., 1.)),
        ] {
            w.spawn((
                PointLight {
                    color,
                    intensity: 20.,
                    range: 8.,
                    shadows_enabled: true,
                },
                Transform::from_xyz(x, 3., -0.8),
            ));
        }
    });
    let both = scene.render("local-shadows");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().cast_local_shadows = false);
    let off = scene.render("local-off");
    for channel in [0, 2] {
        assert!(
            changes(&both, &off, channel) > 30,
            "no shadow from light channel {channel}"
        );
    }
}

fn pixel(image: &[u8], x: u32, y: u32) -> &[u8] {
    let i = ((y * WIDTH + x) * 4) as usize;
    &image[i..i + 3]
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn reflected_scale_keeps_single_sided_sprites_visible() {
    let mut scene = Scene::new(MsaaSamples::X4, false, true);
    let id = scene.sprite;
    scene.change(|world| world.get_mut::<Sprite3d>(id).unwrap().double_sided = false);
    let coverage = |pixels: &[u8]| {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[1] > p[0].saturating_add(20))
            .count()
    };
    let base = coverage(&scene.render("standing"));
    assert!(base > 200);
    for (name, scale) in [
        ("mirror-x", Vec3::new(-1., 1., 1.)),
        ("mirror-y", Vec3::new(1., -1., 1.)),
    ] {
        scene.change(|world| world.get_mut::<Transform>(id).unwrap().scale = scale);
        let mirrored = coverage(&scene.render(name));
        assert!(mirrored > base / 2, "{name}: {mirrored} of {base}");
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn mirrored_camera_keeps_single_sided_coverage_and_double_sided_normals() {
    let mut scene = Scene::new(MsaaSamples::Off, true, false);
    let (camera, id) = (scene.camera, scene.sprite);
    scene.change(|w| {
        w.get_mut::<Transform>(camera).unwrap().scale.x = -1.;
        let mut sprite = w.get_mut::<Sprite3d>(id).unwrap();
        sprite.double_sided = false;
        sprite.normal_bend = 0.5;
    });
    let (normal, _, mask) = scene.surfaces();
    assert!(mask > 200 && normal[2] > 0.7, "{normal:?} {mask}");
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().double_sided = true);
    let (normal, _, _) = scene.surfaces();
    // Bending toward +Y exposes the sign even after hemisphere normalization.
    assert!(normal[1] > 0.7 && normal[2] > 0.7, "{normal:?}");
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn orthographic_velocity_uses_the_previous_near_plane() {
    let mut scene = Scene::new(MsaaSamples::Off, true, false);
    let id = scene.sprite;
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation = Vec3::new(-0.5, 0., 7.));
    scene.frame();
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation = Vec3::ZERO);
    let (_, velocity, mask) = scene.surfaces();
    assert!(mask > 200);
    assert_eq!(velocity, Vec2::ZERO);
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation.x = 0.25);
    assert!(scene.surfaces().1.x > 0.06);

    // The same z=7 point is visible one unit behind the camera when near is negative.
    let projection = nara_core::camera::rh::proj::directx::orthographic(-2., 2., -2., 2., 24., -2.);
    let mut scene = Scene::with_projection(MsaaSamples::Off, true, false, Some(projection));
    let id = scene.sprite;
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation = Vec3::new(0., 0., 7.));
    scene.frame();
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation.x = 0.25);
    let (_, velocity, mask) = scene.surfaces();
    assert!(mask > 200);
    assert!(velocity.abs_diff_eq(Vec2::X * 0.0625, 0.0002), "{velocity}");
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn atlas_neighbor_never_bleeds_from_the_opaque_right_frame() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    let mut pixels = Vec::new();
    for _ in 0..4 {
        for x in 0..8 {
            pixels.extend(if x == 0 || x >= 4 { [255; 4] } else { [0; 4] });
        }
    }
    let atlas = ImageAsset::new(
        ImageExtent::new(8, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    scene.change(|w| {
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.image = atlas.into();
        s.uv_rect = nara_sprite_anim::TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.));
        s.sharp_bilinear = false;
        s.alpha_cutoff = 0.1;
    });
    let plain = scene.render("atlas-plain");
    scene.change(|w| {
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.outline_width_texels = 0.75;
        s.outline_color = Color::WHITE;
    });
    let outlined = scene.render("atlas-outline");
    assert!(changes(&plain, &outlined, 0) > 100);
    for y in 64..192 {
        for x in 144..192 {
            assert_eq!(
                pixel(&plain, x, y),
                pixel(&outlined, x, y),
                "ghost at {x},{y}"
            );
        }
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn silhouette_follows_a_tightly_cropped_atlas_frame() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    scene.change(|w| {
        // A fully opaque left frame requires space for a rim beyond the original quad.
        // The transparent right frame must remain empty despite its opaque neighbor.
        let pixels = (0..8)
            .flat_map(|_| [vec![255; 32], vec![0; 32]].concat())
            .collect();
        let atlas = ImageAsset::new(
            ImageExtent::new(16, 8),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.image = atlas.into();
        s.size = Vec2::ONE;
        s.uv_rect = nara_sprite_anim::TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.));
        s.sharp_bilinear = false;
        s.alpha_cutoff = 0.1;
        w.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3., 3., 0.2)).unwrap()),
            StandardMaterial::from_color(Color::BLACK),
            Transform::from_xyz(0., 0., 1.),
        ));
    });
    let plain = scene.render("tight-control");
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().occluded_silhouette =
            Some(Sprite3dOccludedSilhouette::warm_default())
    });
    let outline = scene.render("tight-outline");
    assert!(pixel(&outline, 93, 128)[0] > pixel(&plain, 93, 128)[0].saturating_add(30));
    assert_eq!(pixel(&outline, 128, 128), pixel(&plain, 128, 128));
    scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().uv_rect.min.x = 0.5);
    assert_eq!(changes(&plain, &scene.render("tight-empty"), 0), 0);
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn equal_depth_foot_y_winner_survives_texture_swap() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    let sprite = |red| {
        let pixels = if red {
            vec![255, 0, 0, 255]
        } else {
            vec![0, 255, 0, 255]
        };
        Sprite3d::new(support::image(1, pixels))
            .with_size(Vec2::splat(2.))
            .with_facing_mode(Sprite3dFacingMode::Fixed)
            .with_sort_mode(Sprite3dSortMode::FootY { bias: 0. })
    };
    let mut other = Entity::PLACEHOLDER;
    scene.change(|w| {
        w.entity_mut(id)
            .insert((sprite(true), Transform::from_xyz(0., -1.25, 0.)));
        other = w
            .spawn((sprite(false), Transform::from_xyz(0., -0.75, 0.)))
            .id();
    });
    for (red, name) in [(true, "sort-red"), (false, "sort-green")] {
        scene.change(|w| {
            w.entity_mut(id).insert(sprite(red));
            w.entity_mut(other).insert(sprite(!red));
        });
        let frame = scene.render(name);
        let center = pixel(&frame, 128, 128);
        let channel = usize::from(!red);
        assert!(
            center[channel] > center[1 - channel].saturating_add(40),
            "{center:?}"
        );
        scene.change(|w| {
            let ray = nara_core::Ray3d::new(Vec3::Z * 6., Vec3::NEG_Z).unwrap();
            let hits = w
                .resource::<nara_render_data_3d::Sprite3dPickSnapshot>()
                .quads_for_view(None)
                .iter()
                .filter_map(|q| q.intersect_ray(ray, 10.));
            assert_eq!(
                hits.max_by(|a, b| a.sort_key.total_cmp(&b.sort_key))
                    .unwrap()
                    .entity,
                id
            );
        });
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn occluded_silhouette_draws_warm_outline_behind_solid_bridge() {
    for (samples, perspective, name) in [
        (MsaaSamples::Off, false, "occluded_silhouette"),
        (MsaaSamples::X4, true, "occluded_silhouette_perspective"),
    ] {
        let mut scene = Scene::new(samples, false, false);
        let (camera, id) = (scene.camera, scene.sprite);
        let mut wall = Entity::PLACEHOLDER;
        scene.change(|w| {
            if perspective {
                w.get_mut::<Camera>(camera).unwrap().projection = CameraProjection::Perspective {
                    fov_y: 0.65,
                    near: 0.1,
                    far: Some(24.),
                };
                w.get_mut::<Transform>(camera).unwrap().scale.x = -1.;
            }
            w.entity_mut(id).insert((
                support::knight().with_double_sided(false),
                Transform::IDENTITY,
            ));
            wall = w
                .spawn((
                    Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3.5, 2.8, 0.2)).unwrap()),
                    StandardMaterial::matte(Color::rgba(0.24, 0.27, 0.32, 1.), 0.95),
                    Transform::from_xyz(0., 0., 0.6),
                ))
                .id();
        });
        let plain = scene.render(&format!("{name}_plain"));
        scene.change(|w| {
            w.get_mut::<Sprite3d>(id).unwrap().occluded_silhouette =
                Some(Sprite3dOccludedSilhouette::warm_default())
        });
        let outlined = scene.render(name);
        let warm = outlined
            .as_chunks::<4>()
            .0
            .iter()
            .zip(plain.as_chunks::<4>().0)
            .filter(|(p, q)| {
                p[0] > q[0].saturating_add(30) && p[0] > p[1] && p[1] > p[2].saturating_add(10)
            })
            .count();
        assert!(warm > 300, "{samples:?} only {warm} warm pixels");
        for y in 119..137 {
            for x in 119..137 {
                assert_eq!(
                    pixel(&plain, x, y),
                    pixel(&outlined, x, y),
                    "interior {x},{y}"
                );
            }
        }
        for _ in 0..3 {
            let work = scene.frame().report.work;
            assert_eq!(
                (work.created_buffer_calls, work.created_texture_calls),
                (0, 0)
            );
        }
        // The front face is only 0.12 m in front of the card, below the 0.16 m gap.
        scene.change(|w| w.get_mut::<Transform>(wall).unwrap().translation.z = 0.02);
        let close = scene.render(&format!("{name}_close"));
        scene.change(|w| w.get_mut::<Sprite3d>(id).unwrap().occluded_silhouette = None);
        let control = scene.render(&format!("{name}_close_control"));
        assert_eq!(changes(&control, &close, 0), 0);
        scene.change(|w| {
            w.despawn(wall);
        });
        let visible = scene.render(&format!("{name}_visible"));
        scene.change(|w| {
            w.get_mut::<Sprite3d>(id).unwrap().occluded_silhouette =
                Some(Sprite3dOccludedSilhouette {
                    min_depth_gap: 0.,
                    ..Default::default()
                })
        });
        assert_eq!(
            changes(&visible, &scene.render(&format!("{name}_unoccluded")), 0),
            0
        );
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn e12_moving_cutout_partial_samples_own_all_surfaces() {
    let mut scene = Scene::new(MsaaSamples::X4, true, false);
    scene.probe_raster_depth();
    let id = scene.sprite;
    // A moving opaque plane fills every hole and has a different normal and velocity.
    let mut behind = None;
    scene.change(|world| {
        let mut sprite = world.get_mut::<Sprite3d>(id).unwrap();
        let pixels = (0..64)
            .flat_map(|i| [255, 255, 255, if i % 8 >= 4 { 255 } else { 0 }])
            .collect();
        sprite.image = support::image(8, pixels).into();
        sprite.sharp_bilinear = false;
        sprite.alpha_cutoff = 0.5;
        behind = Some(
            world
                .spawn((
                    Mesh3d::from_mesh(geometry::quad(Vec2::splat(3.)).unwrap()),
                    StandardMaterial::default(),
                    Transform::from_xyz(0., 0., -1.),
                ))
                .id(),
        );
    });
    let behind = behind.unwrap();
    let angle = -1.25_f32;
    let old_angle = 0.8_f32;
    let pitch = 4. / WIDTH as f32;
    for (coverage, edge) in [(1, 0.75), (2, 0.5), (0, 1.)] {
        let center = edge * pitch;
        scene.change(|world| {
            *world.get_mut::<Transform>(id).unwrap() = Transform::from_xyz(center - 0.25, 0., 0.)
                .with_rotation(nara_core::Quat::from_rotation_y(old_angle));
            world.get_mut::<Transform>(behind).unwrap().translation.x = 0.25;
        });
        scene.surface_sample();
        scene.change(|world| {
            *world.get_mut::<Transform>(id).unwrap() = Transform::from_xyz(center, 0., 0.)
                .with_rotation(nara_core::Quat::from_rotation_y(angle));
            world.get_mut::<Transform>(behind).unwrap().translation.x = 0.;
        });
        let (normal, velocity, _, depth) = scene.surface_sample();
        let samples = scene.samples;
        let z = |d: f32| 24. - d * (24. - 0.1);
        assert_eq!(
            samples.iter().filter(|d| z(**d) < 6.5).count(),
            coverage,
            "{samples:?}"
        );
        let winner = (0..4)
            .reduce(|i, j| if samples[i] >= samples[j] { i } else { j })
            .unwrap();
        assert_eq!(depth, samples[winner]);
        assert_eq!(velocity[3], 1.);
        assert_eq!(normal[3], 1.);
        if coverage == 0 {
            assert!((z(depth) - 7.).abs() < 0.001);
            assert!((velocity[0] + 0.0625).abs() < 0.0002 && normal[2] > 0.99);
            assert!((velocity[2] - 7_f32.log2()).abs() < 0.002);
        } else {
            // Standard X4 locations. The rightmost covered sample is nearest.
            let x = [0.375, 0.875, 0.125, 0.625][winner];
            assert_eq!(winner, 1);
            let local = (x - edge) * pitch / angle.cos();
            let previous_depth = 6. + local * old_angle.sin();
            let expected = (0.25 + local * (angle.cos() - old_angle.cos())) / 4.;
            assert!(
                (z(depth) - (6. + local * angle.sin())).abs() < 0.0001,
                "{samples:?}"
            );
            assert!((normal[0] - angle.sin()).abs() < 0.002, "{normal:?}");
            assert!(
                (velocity[0] - expected).abs() < 0.0001 && velocity[1].abs() < 0.0001,
                "{velocity:?} vs {expected}"
            );
            assert!(
                (velocity[2] - previous_depth.log2()).abs() < 0.002,
                "{velocity:?} vs {previous_depth}"
            );
        }
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn e14_occluded_silhouette_reacts_only_behind_a_nearer_surface() {
    let mut scene = Scene::new(MsaaSamples::X4, true, false);
    let id = scene.sprite;
    scene.change(|w| {
        // A fully opaque left frame requires space for a rim beyond the original quad.
        // The transparent right frame must remain empty despite its opaque neighbor.
        let pixels = (0..8)
            .flat_map(|_| [vec![255; 32], vec![0; 32]].concat())
            .collect();
        let atlas = ImageAsset::new(
            ImageExtent::new(16, 8),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.image = atlas.into();
        s.size = Vec2::ONE;
        s.uv_rect = nara_sprite_anim::TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.));
        s.sharp_bilinear = false;
        s.alpha_cutoff = 0.1;
        // Position the rim over the single-pixel mask probe.
        w.get_mut::<Transform>(id).unwrap().translation.x = 35.0 / 64.0;
        w.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3., 3., 0.2)).unwrap()),
            StandardMaterial::from_color(Color::BLACK),
            Transform::from_xyz(0., 0., 1.),
        ));
    });
    assert_eq!(scene.surface_sample().2, 0);
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().occluded_silhouette =
            Some(Sprite3dOccludedSilhouette::warm_default())
    });
    assert!(scene.surface_sample().2 > 0);
    scene.change(|w| w.get_mut::<Transform>(id).unwrap().translation.z = 2.);
    assert_eq!(scene.surface_sample().2, 0);
}
