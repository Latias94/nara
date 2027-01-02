#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use nara_app::App;
use nara_asset::{
    AssetPlugin,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraCut3d, CameraProjection, DirectionalLight, EnvironmentMap, Mesh3d,
    MotionVectors3d, MsaaSamples, PointLight, Render3dCorePlugin, Render3dShared, ShadowConfig3d,
    ShadowFilterMode, SpotLight, StandardMaterial, TaaSettings, geometry,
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
        s.filter_mode = Sprite3dFilterMode::Linear;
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
        s.filter_mode = Sprite3dFilterMode::Linear;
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
        sprite.filter_mode = Sprite3dFilterMode::Linear;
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
        s.filter_mode = Sprite3dFilterMode::Linear;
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

#[test]
#[ignore = "requires a Vulkan adapter"]
fn nearest_filter_mode_is_bit_exact_with_zero_interpolation_and_zero_atlas_bleed() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    // 4x2 atlas: left 2x2 is pure red/blue checkerboard; right 2x2 neighbor is bright green.
    let mut pixels = Vec::with_capacity(4 * 2 * 4);
    for y in 0..2 {
        for x in 0..4 {
            let rgba = if x >= 2 {
                [0, 255, 0, 255]
            } else if (x + y) % 2 == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            };
            pixels.extend_from_slice(&rgba);
        }
    }
    let atlas = ImageAsset::new(
        ImageExtent::new(4, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    scene.change(|w| {
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.image = atlas.into();
        s.size = Vec2::splat(2.0);
        s.uv_rect = nara_sprite_anim::TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.0));
        s.filter_mode = Sprite3dFilterMode::Nearest;
        s.receive_shadows = false;
    });
    let nearest = scene.render("nearest-checker");

    // Inside the 2x2 world quad (screen x,y in 68..188):
    // Every single pixel must match one of the exact 2 texel colors (top-left red or top-right blue)
    // with zero inter-texel interpolation and zero green bleed from the right atlas sub-rect!
    let red_ref = pixel(&nearest, 96, 96);
    let blue_ref = pixel(&nearest, 160, 96);
    assert!(
        red_ref[0] > red_ref[2].saturating_add(80),
        "red_ref={red_ref:?}"
    );
    assert!(
        blue_ref[2] > blue_ref[0].saturating_add(80),
        "blue_ref={blue_ref:?}"
    );
    assert!(
        red_ref[1] < 40 && blue_ref[1] < 40,
        "green bleed in refs: {red_ref:?} {blue_ref:?}"
    );
    let same = |a: &[u8], b: &[u8]| a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 2);
    let mut red_count = 0usize;
    let mut blue_count = 0usize;
    let mut other_count = 0usize;
    for y in 68..188 {
        for x in 68..188 {
            let p = pixel(&nearest, x, y);
            if same(p, red_ref) {
                red_count += 1;
            } else if same(p, blue_ref) {
                blue_count += 1;
            } else {
                other_count += 1;
            }
        }
    }
    assert_eq!(
        other_count, 0,
        "nearest mode must produce bit-exact texel colors with zero interpolation or atlas bleed"
    );
    assert!(
        red_count > 6000 && blue_count > 6000,
        "red={red_count} blue={blue_count}"
    );

    // Contrast with Linear mode: must produce a wide interpolated transition band != red_ref/blue_ref.
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().filter_mode = Sprite3dFilterMode::Linear;
    });
    let linear = scene.render("linear-checker");
    let linear_blended = (68..188)
        .flat_map(|y| (68..188).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let p = pixel(&linear, x, y);
            !same(p, red_ref) && !same(p, blue_ref)
        })
        .count();
    assert!(
        linear_blended > 500,
        "expected linear transition band, got {linear_blended}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn directional_grid_animates_five_row_mirrored_sheet_on_gpu_without_rebuilds() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let id = scene.sprite;
    // 4 cols x 10 rows (2x1 texels per cell => 8x10 sheet):
    // Left texel of cell (r, c) encodes action/row color, right texel is pure white so
    // flip_x flips left vs right halves cleanly!
    let cols = 4u32;
    let rows = 10u32;
    let cell_w = 2u32;
    let width = cols * cell_w;
    let mut pixels = vec![0u8; (width * rows * 4) as usize];
    let cell_color = |r: u32, c: u32| -> [u8; 4] {
        match (r, c) {
            (0, 0) => [255, 0, 0, 255],   // action 0 front frame 0: red
            (0, 2) => [0, 255, 0, 255],   // action 0 front frame 2: green
            (2, 2) => [0, 0, 255, 255],   // action 0 right/mirrored-left frame 2: blue
            (5, 2) => [255, 255, 0, 255], // action 1 (row_offset=5) front frame 2: yellow
            _ => [120, 120, 120, 255],
        }
    };
    for r in 0..rows {
        for c in 0..cols {
            let color = cell_color(r, c);
            let left_idx = ((r * width + c * cell_w) * 4) as usize;
            let right_idx = ((r * width + c * cell_w + 1) * 4) as usize;
            pixels[left_idx..left_idx + 4].copy_from_slice(&color);
            pixels[right_idx..right_idx + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    let sheet = ImageAsset::new(
        ImageExtent::new(width, rows),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    scene.change(|w| {
        let mut s = w.get_mut::<Sprite3d>(id).unwrap();
        s.image = sheet.into();
        s.size = Vec2::splat(2.0);
        s.filter_mode = Sprite3dFilterMode::Nearest;
        s.receive_shadows = false;
        w.entity_mut(id).insert((
            Sprite3dDirectionalSet::eight_way_mirrored_five_rows(cols, rows)
                .with_logical_facing(Vec3::Z),
            nara_sprite_anim::SpriteFrameState {
                region: None,
                layout: None,
                frame_index: 0,
            },
        ));
    });

    // 1. Front, frame 0 => left half red, right half gray-white.
    let f0 = scene.render("dirgrid-front-f0");
    let left_px = pixel(&f0, 96, 128);
    assert!(
        left_px[0] > left_px[1].saturating_add(80) && left_px[0] > left_px[2].saturating_add(80),
        "{left_px:?}"
    );

    // 2. Advance frame_index = 2 => left half green (no rebuild).
    scene.change(|w| {
        w.get_mut::<nara_sprite_anim::SpriteFrameState>(id)
            .unwrap()
            .frame_index = 2;
    });
    let f2 = scene.render("dirgrid-front-f2");
    let left_px = pixel(&f2, 96, 128);
    assert!(
        left_px[1] > left_px[0].saturating_add(80) && left_px[1] > left_px[2].saturating_add(80),
        "{left_px:?}"
    );

    // 3. Rotate logical_facing to -X so camera (+Z) sees actor's RIGHT side (row 2, unflipped):
    //    left half blue, right half neutral white.
    scene.change(|w| {
        w.get_mut::<Sprite3dDirectionalSet>(id)
            .unwrap()
            .logical_facing = Vec3::NEG_X;
    });
    let right_view = scene.render("dirgrid-right-f2");
    let left_px = pixel(&right_view, 96, 128);
    let right_px = pixel(&right_view, 160, 128);
    assert!(
        left_px[2] > left_px[0].saturating_add(80) && left_px[2] > left_px[1].saturating_add(80),
        "right view left={left_px:?}"
    );
    assert!(
        right_px[0] > 100
            && right_px[0].abs_diff(right_px[1]) <= 4
            && right_px[0].abs_diff(right_px[2]) <= 4,
        "right view right={right_px:?}"
    );

    // 4. Rotate logical_facing to +X so camera (+Z) sees actor's LEFT side (row 2, flip_x = true!):
    //    left half neutral white, right half blue!
    scene.change(|w| {
        w.get_mut::<Sprite3dDirectionalSet>(id)
            .unwrap()
            .logical_facing = Vec3::X;
    });
    let left_view = scene.render("dirgrid-left-mirrored-f2");
    let left_px = pixel(&left_view, 96, 128);
    let right_px = pixel(&left_view, 160, 128);
    assert!(
        left_px[0] > 100
            && left_px[0].abs_diff(left_px[1]) <= 4
            && left_px[0].abs_diff(left_px[2]) <= 4,
        "mirrored left={left_px:?}"
    );
    assert!(
        right_px[2] > right_px[0].saturating_add(80)
            && right_px[2] > right_px[1].saturating_add(80),
        "mirrored right={right_px:?}"
    );

    // 5. Switch action via row_offset = 5, front view => left half yellow!
    scene.change(|w| {
        let mut dirs = w.get_mut::<Sprite3dDirectionalSet>(id).unwrap();
        dirs.logical_facing = Vec3::Z;
        dirs.grid.as_mut().unwrap().row_offset = 5;
    });
    let action1 = scene.render("dirgrid-action1-f2");
    let left_px = pixel(&action1, 96, 128);
    assert!(
        left_px[0] > left_px[2].saturating_add(80) && left_px[1] > left_px[2].saturating_add(80),
        "{left_px:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn depth_map_occludes_foreground_and_reveals_background_with_sharp_nearest_edge() {
    let build_depth_pixels = || {
        let mut depth_pixels = Vec::with_capacity(4 * 4 * 4);
        for _y in 0..4 {
            for x in 0..4 {
                let v = if x < 2 { 0 } else { 255 };
                depth_pixels.extend_from_slice(&[v, v, v, 255]);
            }
        }
        depth_pixels
    };
    for (axis, name) in [
        (Sprite3dDepthMapAxis::PlaneNormal, "depthmap-plane-normal"),
        (Sprite3dDepthMapAxis::ViewRay, "depthmap-view-ray"),
    ] {
        let mut scene = Scene::new(MsaaSamples::Off, false, false);
        let backdrop_id = scene.sprite;
        let depth_tex = support::image(4, build_depth_pixels());
        let blue_tex = support::image(4, [0, 0, 255, 255].repeat(16));
        let red_tex = support::image(4, [255, 0, 0, 255].repeat(16));

        scene.change(|w| {
            // Backdrop at z = 0: left half pops forward to z = +1.5, right half recedes to z = -1.5.
            w.entity_mut(backdrop_id).insert((
                Sprite3d::new(blue_tex)
                    .with_size(Vec2::splat(2.0))
                    .with_pivot(Vec2::ZERO)
                    .with_facing_mode(Sprite3dFacingMode::Fixed)
                    .with_filter_mode(Sprite3dFilterMode::Nearest)
                    .with_receive_shadows(false)
                    .with_depth_map(Sprite3dDepthMap::new(depth_tex, 1.5, -1.5).with_axis(axis)),
                Transform::from_xyz(0.0, 0.0, 0.0),
            ));
            // Foreground test sprite at z = +0.5 (behind left half +1.5, in front of right half -1.5).
            w.spawn((
                Sprite3d::new(red_tex)
                    .with_size(Vec2::splat(2.0))
                    .with_pivot(Vec2::ZERO)
                    .with_facing_mode(Sprite3dFacingMode::Fixed)
                    .with_filter_mode(Sprite3dFilterMode::Nearest)
                    .with_receive_shadows(false),
                Transform::from_xyz(0.0, 0.0, 0.5),
            ));
        });

        let frame = scene.render(name);
        let is_blue = |p: &[u8]| p[2] > p[0].saturating_add(80) && p[2] > p[1].saturating_add(80);
        let is_red = |p: &[u8]| p[0] > p[2].saturating_add(80) && p[0] > p[1].saturating_add(80);
        // Left side (x = 96): blue backdrop must occlude red sprite!
        let left_px = pixel(&frame, 96, 128);
        assert!(
            is_blue(left_px),
            "{name} left should be blue backdrop, got {left_px:?}"
        );
        // Right side (x = 160): red sprite at z=+0.5 must be in front of blue backdrop at z=-1.5!
        let right_px = pixel(&frame, 160, 128);
        assert!(
            is_red(right_px),
            "{name} right should be red sprite, got {right_px:?}"
        );
        // Seam check (x = 127 vs x = 128): razor-sharp nearest edge, zero bilinear depth bridge!
        let seam_left = pixel(&frame, 127, 128);
        let seam_right = pixel(&frame, 128, 128);
        assert!(
            is_blue(seam_left),
            "{name} seam_left should stay crisp blue, got {seam_left:?}"
        );
        assert!(
            is_red(seam_right),
            "{name} seam_right should stay crisp red, got {seam_right:?}"
        );
    }

    // Verify surface passes (depth prepass, normals, velocity, reactive mask) with depth_map.
    let mut probe_scene = Scene::new(MsaaSamples::Off, true, false);
    let id = probe_scene.sprite;
    let uniform_near = support::image(4, [0, 0, 0, 255].repeat(16));
    probe_scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().depth_map =
            Some(Sprite3dDepthMap::new(uniform_near, 1.5, -1.5));
    });
    let (_, velocity, mask, depth) = probe_scene.surface_sample();
    // Ortho camera at z = 6, near = 0.1, far = 24 => displaced z = +1.5 is distance 4.5 from eye!
    let expected_z = 4.5_f32;
    let measured_z = 24.0 - depth * (24.0 - 0.1);
    assert!(
        (measured_z - expected_z).abs() < 0.01,
        "expected displaced depth z={expected_z}, got {measured_z} (raw={depth})"
    );
    assert!(mask > 200, "mask={mask}");
    assert_eq!([velocity[0], velocity[1]], [0.0, 0.0]);
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn layered_paperdoll_composites_with_unified_outline_flash_lru_reuse_and_cpu_pick() {
    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let npc_a = scene.sprite;

    // 16x16 layers:
    // - body: x in 4..10, y in 6..14 (white silhouette, tinted red)
    // - hat:  x in 6..13, y in 2..8  (overlaps body on x=6..10, y=6..8, tinted green)
    // - hidden cape: full blue, visible = false (must never render)
    let make_rect = |x0: u32, x1: u32, y0: u32, y1: u32, rgba: [u8; 4]| {
        let mut pixels = vec![0u8; 16 * 16 * 4];
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * 16 + x) * 4) as usize;
                pixels[i..i + 4].copy_from_slice(&rgba);
            }
        }
        std::sync::Arc::new(support::image(16, pixels))
    };
    let body_img = make_rect(4, 10, 6, 14, [255, 255, 255, 255]);
    let hat_img = make_rect(6, 13, 2, 8, [255, 255, 255, 255]);
    let hidden_img = make_rect(0, 16, 0, 16, [0, 0, 255, 255]);

    let make_loadout = |hat_tint: Color| {
        Sprite3dLayers::new(vec![
            Sprite3dLayer::new(std::sync::Arc::clone(&body_img))
                .with_tint(Color::rgba(1.0, 0.1, 0.1, 1.0)),
            Sprite3dLayer::new(std::sync::Arc::clone(&hat_img)).with_tint(hat_tint),
            Sprite3dLayer::new(std::sync::Arc::clone(&hidden_img)).with_visible(false),
        ])
    };
    let make_sprite = || {
        Sprite3d::new(std::sync::Arc::clone(&body_img))
            .with_size(Vec2::splat(1.6))
            .with_pivot(Vec2::ZERO)
            .with_facing_mode(Sprite3dFacingMode::Fixed)
            .with_filter_mode(Sprite3dFilterMode::Nearest)
            .with_outline(Color::rgba(1.0, 1.0, 0.0, 1.0), 1.0)
            .with_receive_shadows(false)
    };

    let mut npc_b = Entity::PLACEHOLDER;
    scene.change(|w| {
        w.entity_mut(npc_a).insert((
            make_sprite(),
            make_loadout(Color::rgba(0.1, 1.0, 0.1, 1.0)),
            Transform::from_xyz(-0.9, 0.0, 0.0),
        ));
        npc_b = w
            .spawn((
                make_sprite(),
                make_loadout(Color::rgba(0.1, 1.0, 0.1, 1.0)),
                Transform::from_xyz(0.9, 0.0, 0.0),
            ))
            .id();
    });

    // Warm up cache (first frame composites once for both identical NPCs).
    let composited = scene.render("paperdoll-composited");
    // Steady-state zero GPU allocations proves LRU cache reuse across both NPCs and frames.
    for i in 0..4 {
        let work = scene.frame().report.work;
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "steady paperdoll frame {i}"
        );
    }

    // Helper: map NPC world center X + texel (tx, ty) in 0..16 to screen (sx, sy).
    // Ortho height = 4.0 across 256px => 64 px/m. Sprite size = 1.6m => 102.4px, 6.4px/texel.
    let screen_of = |center_x: f32, tx: f32, ty: f32| -> (u32, u32) {
        let wx = center_x + ((tx + 0.5) / 16.0 - 0.5) * 1.6;
        let wy = (0.5 - (ty + 0.5) / 16.0) * 1.6;
        let sx = (128.0 + wx * 64.0).round() as u32;
        let sy = (128.0 - wy * 64.0).round() as u32;
        (sx, sy)
    };
    for cx in [-0.9_f32, 0.9_f32] {
        // Body-only texel (5, 11) => red dominant, zero blue from hidden cape.
        let (bx, by) = screen_of(cx, 5.0, 11.0);
        let bp = pixel(&composited, bx, by);
        assert!(
            bp[0] > bp[1].saturating_add(70) && bp[0] > bp[2].saturating_add(70),
            "cx={cx} body={bp:?}"
        );

        // Hat-over-body overlap texel (7, 7) => green dominant (top layer wins, zero interior seam!).
        let (hx, hy) = screen_of(cx, 7.0, 7.0);
        let hp = pixel(&composited, hx, hy);
        assert!(
            hp[1] > hp[0].saturating_add(70) && hp[1] > hp[2].saturating_add(70),
            "cx={cx} hat={hp:?}"
        );

        // Outer yellow outline adjacent to hat at (13, 4) => yellow (r & g dominant over b)!
        let (ox, oy) = screen_of(cx, 13.0, 4.0);
        let op = pixel(&composited, ox, oy);
        assert!(
            op[0] > op[2].saturating_add(70) && op[1] > op[2].saturating_add(70),
            "cx={cx} hat outline={op:?}"
        );
    }

    // Unified flash_white flashes BOTH body and hat uniformly to white.
    scene.change(|w| w.get_mut::<Sprite3d>(npc_a).unwrap().flash_white = 1.0);
    let flashed = scene.render("paperdoll-flash");
    for (tx, ty) in [(5.0, 11.0), (7.0, 7.0)] {
        let (sx, sy) = screen_of(-0.9, tx, ty);
        let fp = pixel(&flashed, sx, sy);
        assert!(
            fp[0] > 200 && fp[1] > 200 && fp[2] > 200,
            "flash at ({tx},{ty})={fp:?}"
        );
    }

    // CPU ray picking parity: hits both body-only and hat-only regions on npc_b, misses empty space.
    scene.change(|w| {
        let quads = w
            .resource::<nara_render_data_3d::Sprite3dPickSnapshot>()
            .quads_for_view(None);
        let q_b = quads.iter().find(|q| q.entity == npc_b).unwrap();
        let ray_texel = |tx: f32, ty: f32| {
            let wx = 0.9 + ((tx + 0.5) / 16.0 - 0.5) * 1.6;
            let wy = (0.5 - (ty + 0.5) / 16.0) * 1.6;
            nara_core::Ray3d::new(Vec3::new(wx, wy, 6.0), Vec3::NEG_Z).unwrap()
        };
        assert!(
            q_b.intersect_ray(ray_texel(5.0, 11.0), 10.0).is_some(),
            "body pick"
        );
        assert!(
            q_b.intersect_ray(ray_texel(11.0, 4.0), 10.0).is_some(),
            "hat-only pick"
        );
        assert!(
            q_b.intersect_ray(ray_texel(13.0, 4.0), 10.0).is_some(),
            "hat outline pick"
        );
        assert!(
            q_b.intersect_ray(ray_texel(1.0, 1.0), 10.0).is_none(),
            "empty background miss"
        );
    });
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn sprite3d_bloom_contribution_exempts_bright_sprite_without_affecting_neighbor() {
    use nara_render_core::gpu::post_process::{BloomMode, BloomSettings, HdrSettings};

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let first = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert((
            HdrSettings::linear(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.0,
                soft_knee: 0.0,
                intensity: 1.5,
                radius: 12.0,
            },
        ));
        w.spawn((
            DirectionalLight {
                intensity: 6.0,
                shadows_enabled: false,
                ..Default::default()
            },
            Transform::IDENTITY.with_looking_to(Vec3::NEG_Z, Vec3::Y),
        ));
        // Left sprite: normal bloom_contribution = 1.0 (should emit a bright bloom halo).
        {
            let mut s = w.get_mut::<Sprite3d>(first).unwrap();
            *s = white()
                .with_size(Vec2::splat(0.7))
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed)
                .with_filter_mode(Sprite3dFilterMode::Nearest)
                .with_bloom_contribution(1.0);
        }
        *w.get_mut::<Transform>(first).unwrap() = Transform::from_xyz(-1.2, 0.0, 0.0);
        // Right sprite: identical geometry & lighting, but bloom_contribution = 0.0 (exempt).
        w.spawn((
            white()
                .with_size(Vec2::splat(0.7))
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed)
                .with_filter_mode(Sprite3dFilterMode::Nearest)
                .with_bloom_contribution(0.0),
            Transform::from_xyz(1.2, 0.0, 0.0),
        ));
    });
    let frame = scene.render("sprite-selective-bloom");
    let px = |x: usize, y: usize| {
        let i = (y * WIDTH as usize + x) * 4;
        [frame[i], frame[i + 1], frame[i + 2]]
    };
    let h = frame.len() / (WIDTH as usize * 4);
    let mid_y = h / 2;
    // Locate the left and right bright sprite interiors along the midline.
    let left_xs: Vec<usize> = (0..WIDTH as usize / 2)
        .filter(|&x| px(x, mid_y)[0] > 230)
        .collect();
    let right_xs: Vec<usize> = (WIDTH as usize / 2..WIDTH as usize)
        .filter(|&x| px(x, mid_y)[0] > 230)
        .collect();
    assert!(!left_xs.is_empty(), "left bright sprite missing");
    assert!(!right_xs.is_empty(), "right bright sprite missing");
    // Sample un-bloomed background corner and 6 pixels outside each sprite's outer edge:
    // left blooms strongly above the background, while right stays bit-identical to background.
    let bg = px(2, 2);
    let left_halo = px(left_xs[0].saturating_sub(6), mid_y);
    let right_halo = px(
        (right_xs[right_xs.len() - 1] + 6).min(WIDTH as usize - 1),
        mid_y,
    );
    assert!(
        left_halo[0] > bg[0].saturating_add(20),
        "expected visible bloom halo beside bloom_contribution=1.0 sprite (bg={bg:?}, left_halo={left_halo:?})"
    );
    assert!(
        right_halo
            .iter()
            .zip(bg)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
        "expected zero bloom halo beside bloom_contribution=0.0 sprite (bg={bg:?}, right_halo={right_halo:?})"
    );

    // Coplanar higher-sort_order bloom_contribution=1.0 sprite must win both color and bloom mask
    // over the equal-depth bloom_contribution=0.0 sprite on the right.
    scene.change(|w| {
        w.spawn((
            white()
                .with_size(Vec2::splat(0.7))
                .with_pivot(Vec2::ZERO)
                .with_facing_mode(Sprite3dFacingMode::Fixed)
                .with_filter_mode(Sprite3dFilterMode::Nearest)
                .with_sort_order(1.0)
                .with_bloom_contribution(1.0),
            Transform::from_xyz(1.2, 0.0, 0.0),
        ));
    });
    let coplanar_frame = scene.render("sprite-selective-bloom-coplanar-winner");
    let px_coplanar = |x: usize, y: usize| {
        let i = (y * WIDTH as usize + x) * 4;
        [
            coplanar_frame[i],
            coplanar_frame[i + 1],
            coplanar_frame[i + 2],
        ]
    };
    let bg_after = px_coplanar(2, 2);
    let right_halo_after = px_coplanar(
        (right_xs[right_xs.len() - 1] + 6).min(WIDTH as usize - 1),
        mid_y,
    );
    assert!(
        right_halo_after[0] > bg_after[0].saturating_add(20),
        "expected coplanar higher-sort_order bloom=1.0 sprite to overwrite bloom=0.0 mask (bg={bg_after:?}, right_halo={right_halo_after:?})"
    );
}

fn set_ambient_intensity(world: &mut World, intensity: f32) {
    let mut query = world.query::<&mut AmbientLight>();
    for mut ambient in query.iter_mut(world) {
        ambient.intensity = intensity;
    }
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn clustered_point_and_spot_lights_illuminate_sprite3d_with_attenuation_and_shadows() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        *w.get_mut::<Sprite3d>(id).unwrap() = white()
            .with_size(Vec2::splat(2.4))
            .with_shadow_policy(Sprite3dShadowPolicy::None);
    });

    // Pure darkness baseline: zero ambient, zero lights.
    let dark = scene.render("local-light-dark");
    let dark_px = pixel(&dark, 128, 128);
    assert!(
        dark_px.iter().all(|&c| c <= 2),
        "expected dark sprite without lights, got {dark_px:?}"
    );

    // Warm orange PointLight near left side of sprite: lights sprite with warm hue + attenuation.
    let mut light_entity = Entity::PLACEHOLDER;
    scene.change(|w| {
        light_entity = w
            .spawn((
                PointLight {
                    color: Color::rgba(1.0, 0.45, 0.1, 1.0),
                    intensity: 1.8,
                    range: 8.0,
                    shadows_enabled: true,
                },
                Transform::from_xyz(-0.7, 0.0, 1.5),
            ))
            .id();
    });
    let point_lit = scene.render("local-point-lit");
    let near_px = pixel(&point_lit, 88, 128);
    let far_px = pixel(&point_lit, 176, 128);
    assert!(
        near_px[0] > 100
            && near_px[0] > near_px[1].saturating_add(30)
            && near_px[1] > near_px[2].saturating_add(30),
        "expected warm orange point light on sprite, got near={near_px:?}"
    );
    assert!(
        near_px[0] > far_px[0].saturating_add(20),
        "expected distance/angle attenuation across sprite: near={near_px:?}, far={far_px:?}"
    );

    // Place a shadow-casting blocker between the PointLight (-0.7, 0, 1.5) and the right half
    // of the sprite (+0.4, 0, 0) without occluding the camera (z = 6) view of pixel (154, 128).
    // Ray from (-0.7, 0, 1.5) to (+0.4, 0, 0) passes through (-0.15, 0, 0.75) at t = 0.5.
    let mut blocker = Entity::PLACEHOLDER;
    scene.change(|w| {
        blocker = w
            .spawn((
                white()
                    .with_size(Vec2::new(0.55, 1.4))
                    .with_shadow_policy(Sprite3dShadowPolicy::FollowTransform)
                    .with_cast_local_shadows(true),
                Transform::from_xyz(-0.15, 0.0, 0.75),
            ))
            .id();
    });
    let shadowed = scene.render("local-point-shadowed");
    let recv_shadowed = pixel(&shadowed, 154, 128);
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().receive_shadows = false;
    });
    let unshadowed = scene.render("local-point-receive-off");
    let recv_unshadowed = pixel(&unshadowed, 154, 128);
    assert!(
        recv_unshadowed[0] > recv_shadowed[0].saturating_add(30),
        "expected local point shadow on sprite receiver (shadowed={recv_shadowed:?}, unshadowed={recv_unshadowed:?})"
    );

    // Replace with cool cyan SpotLight aimed directly at sprite, then aimed away.
    scene.change(|w| {
        w.despawn(light_entity);
        w.despawn(blocker);
        w.get_mut::<Sprite3d>(id).unwrap().receive_shadows = true;
        light_entity = w
            .spawn((
                SpotLight {
                    color: Color::rgba(0.15, 0.75, 1.0, 1.0),
                    intensity: 6.0,
                    range: 10.0,
                    inner_angle: 0.25,
                    outer_angle: 0.55,
                    shadows_enabled: false,
                },
                Transform::from_xyz(0.0, 0.0, 2.0).with_looking_to(Vec3::NEG_Z, Vec3::Y),
            ))
            .id();
    });
    let spot_lit = scene.render("local-spot-lit");
    let spot_px = pixel(&spot_lit, 128, 128);
    assert!(
        spot_px[2] > 120
            && spot_px[2] > spot_px[0].saturating_add(50)
            && spot_px[1] > spot_px[0].saturating_add(40),
        "expected cool cyan spotlight on sprite, got {spot_px:?}"
    );

    scene.change(|w| {
        *w.get_mut::<Transform>(light_entity).unwrap() =
            Transform::from_xyz(0.0, 0.0, 2.0).with_looking_to(Vec3::Z, Vec3::Y);
    });
    let spot_away = scene.render("local-spot-away");
    let away_px = pixel(&spot_away, 128, 128);
    assert!(
        away_px.iter().all(|&c| c <= 2),
        "expected dark sprite when spotlight aims away, got {away_px:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn environment_map_ibl_illuminates_sprite3d_with_zero_ambient() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        *w.get_mut::<Sprite3d>(id).unwrap() = white().with_size(Vec2::splat(2.0));
    });

    let dark = scene.render("ibl-baseline-dark");
    let dark_px = pixel(&dark, 128, 128);
    assert!(
        dark_px.iter().all(|&c| c <= 2),
        "expected dark sprite before IBL, got {dark_px:?}"
    );

    let env_map =
        EnvironmentMap::try_cubemap(2, std::array::from_fn(|_| vec![[0.25, 0.5, 0.85]; 4]))
            .unwrap();
    scene.change(|w| {
        w.entity_mut(cam).insert(env_map);
    });
    // Step one extra frame if needed so IBL SH irradiance bake is resident.
    let _ = scene.frame();
    let ibl_lit = scene.render("ibl-lit");
    let ibl_px = pixel(&ibl_lit, 128, 128);
    assert!(
        ibl_px[2] > 110
            && ibl_px[2] > ibl_px[1].saturating_add(15)
            && ibl_px[1] > ibl_px[0].saturating_add(15),
        "expected cool-blue IBL diffuse irradiance on sprite with AmbientLight=0, got {ibl_px:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn min_diffuse_luminance_lifts_dark_sprite_and_preserves_colored_hue() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        *w.get_mut::<Sprite3d>(id).unwrap() = white().with_size(Vec2::splat(2.0));
    });

    // Zero light + min_diffuse_luminance lifts cleanly to neutral luminance floor.
    let pitch_black = scene.render("min-lum-zero");
    assert!(pixel(&pitch_black, 128, 128).iter().all(|&c| c <= 2));

    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().min_diffuse_luminance = 0.25;
    });
    let lifted_neutral = scene.render("min-lum-neutral");
    let neutral_px = pixel(&lifted_neutral, 128, 128);
    assert!(
        neutral_px[0] > 100
            && neutral_px[0].abs_diff(neutral_px[1]) <= 3
            && neutral_px[1].abs_diff(neutral_px[2]) <= 3,
        "expected neutral luminance lift in zero light, got {neutral_px:?}"
    );

    // Dim warm colored light: hue must be preserved (NOT washed out to flat gray).
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().min_diffuse_luminance = 0.0;
        w.spawn((
            PointLight {
                color: Color::rgba(1.0, 0.35, 0.05, 1.0),
                intensity: 0.25,
                range: 10.0,
                shadows_enabled: false,
            },
            Transform::from_xyz(0.0, 0.0, 2.0),
        ));
    });
    let dim_warm = scene.render("min-lum-dim-warm");
    let dim_px = pixel(&dim_warm, 128, 128);
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().min_diffuse_luminance = 0.35;
    });
    let lifted_warm = scene.render("min-lum-lifted-warm");
    let warm_px = pixel(&lifted_warm, 128, 128);
    assert!(
        warm_px[0] > dim_px[0].saturating_add(50),
        "expected strong lift over dim light: dim={dim_px:?}, lifted={warm_px:?}"
    );
    assert!(
        warm_px[0] > warm_px[1].saturating_add(40) && warm_px[1] > warm_px[2].saturating_add(30),
        "expected hue-preserving warm lift (not gray), got {warm_px:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn max_diffuse_multiplier_caps_intense_brazier_without_hue_clip() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    let mut brazier = Entity::PLACEHOLDER;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        *w.get_mut::<Sprite3d>(id).unwrap() = white().with_size(Vec2::splat(2.0));
        brazier = w
            .spawn((
                PointLight {
                    color: Color::rgba(1.0, 0.4, 0.08, 1.0),
                    intensity: 80.0,
                    range: 12.0,
                    shadows_enabled: false,
                },
                Transform::from_xyz(0.0, 0.0, 1.0),
            ))
            .id();
    });

    // Unlimited: intense brazier blows out all RGB channels toward clipped white.
    let uncapped = scene.render("max-cap-uncapped");
    let uncapped_px = pixel(&uncapped, 128, 128);
    assert!(
        uncapped_px[0] >= 250 && uncapped_px[1] >= 250 && uncapped_px[2] >= 230,
        "expected intense brazier to blow out uncapped sprite, got {uncapped_px:?}"
    );

    // Soft-knee cap: stays strictly below ceiling while preserving warm orange hue.
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().max_diffuse_multiplier = 0.55;
    });
    let capped = scene.render("max-cap-clamped");
    let capped_px = pixel(&capped, 128, 128);
    assert!(
        capped_px[2] < 140
            && capped_px[0] > capped_px[1].saturating_add(40)
            && capped_px[1] > capped_px[2].saturating_add(35),
        "expected hue-preserving soft-knee cap without white burnout, got {capped_px:?}"
    );

    // Midtone identity check: below knee (0.5 * 0.55 = 0.275), cap must not darken midtones.
    scene.change(|w| {
        w.get_mut::<PointLight>(brazier).unwrap().intensity = 0.35;
    });
    let mid_capped = scene.render("max-cap-midtone-capped");
    scene.change(|w| {
        w.get_mut::<Sprite3d>(id).unwrap().max_diffuse_multiplier = 0.0;
    });
    let mid_uncapped = scene.render("max-cap-midtone-uncapped");
    let a = pixel(&mid_capped, 128, 128);
    let b = pixel(&mid_uncapped, 128, 128);
    assert!(
        a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1),
        "expected exact linear identity below soft knee: capped={a:?}, uncapped={b:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn directional_shadow_strength_continuously_scales_shadow_depth() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.05);
        sun(w, Vec3::new(1.0, 0.0, -1.0));
        *w.get_mut::<Sprite3d>(id).unwrap() = white()
            .with_size(Vec2::splat(2.0))
            .with_shadow_policy(Sprite3dShadowPolicy::None);
        // Blocker off to the upper-left along the sun ray casts shadow across the receiver center
        // without blocking the orthographic camera view of the receiver.
        w.spawn((
            white()
                .with_size(Vec2::splat(1.8))
                .with_shadow_policy(Sprite3dShadowPolicy::FollowTransform),
            Transform::from_xyz(-2.2, 0.0, 2.2),
        ));
    });

    let mut sample_at = |strength: f32, name: &str| {
        scene.change(|w| {
            w.get_mut::<Sprite3d>(id)
                .unwrap()
                .directional_shadow_strength = strength;
        });
        let img = scene.render(name);
        pixel(&img, 128, 128)[0]
    };

    let unshadowed = sample_at(0.0, "dir-shadow-0");
    let half = sample_at(0.5, "dir-shadow-05");
    let full = sample_at(1.0, "dir-shadow-1");
    assert!(
        unshadowed > half.saturating_add(25) && half > full.saturating_add(25),
        "expected monotonic directional shadow strength: 0.0={unshadowed}, 0.5={half}, 1.0={full}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn min_and_max_diffuse_guard_honor_floor_without_soft_knee_pullback() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        *w.get_mut::<Sprite3d>(id).unwrap() = white()
            .with_size(Vec2::splat(2.0))
            .with_min_diffuse_luminance(0.8)
            .with_max_diffuse_multiplier(1.0);
    });

    // Pure darkness with min=0.8, max=1.0 must stay at exact ~0.8 (not pulled down to 0.6875).
    let both = scene.render("guard-min08-max10");
    let px = pixel(&both, 128, 128);
    // Linear 0.8 -> sRGB ~= 0.906 -> ~231 (0.6875 would be ~216).
    assert!(
        px[0] >= 226 && px[0] <= 236 && px[0].abs_diff(px[1]) <= 2 && px[1].abs_diff(px[2]) <= 2,
        "expected min=0.8 floor preserved when max=1.0, got {px:?}"
    );

    // min > max clamps effective floor to max so ceiling invariant holds.
    scene.change(|w| {
        let mut sprite = w.get_mut::<Sprite3d>(id).unwrap();
        sprite.min_diffuse_luminance = 1.4;
        sprite.max_diffuse_multiplier = 0.5;
    });
    let clamped = scene.render("guard-min14-max05");
    let clamped_px = pixel(&clamped, 128, 128);
    // Linear 0.5 -> sRGB ~= 0.735 -> ~187.
    assert!(
        clamped_px[0] >= 182 && clamped_px[0] <= 194,
        "expected min > max clamped cleanly to max=0.5, got {clamped_px:?}"
    );
}

#[test]
#[ignore = "requires a Vulkan adapter"]
fn face_light_sprite_receives_local_shadow_without_false_plane_shift() {
    use nara_render_core::gpu::post_process::HdrSettings;

    let mut scene = Scene::new(MsaaSamples::Off, false, false);
    let cam = scene.camera;
    let id = scene.sprite;
    let mut occluder = Entity::PLACEHOLDER;
    scene.change(|w| {
        w.entity_mut(cam).insert(HdrSettings::linear());
        set_ambient_intensity(w, 0.0);
        // Wide FaceLight sprite centered at origin; edge pixel at x=+1.0 lies ON the z=0 shadow card plane.
        *w.get_mut::<Sprite3d>(id).unwrap() = white()
            .with_size(Vec2::new(2.8, 2.0))
            .with_shadow_policy(Sprite3dShadowPolicy::FaceLight)
            .with_cast_local_shadows(true);
        // Close point light at (0, 0, 2.0) in front of the sprite.
        w.spawn((
            PointLight {
                color: Color::WHITE,
                intensity: 14.0,
                range: 12.0,
                shadows_enabled: true,
            },
            Transform::from_xyz(0.0, 0.0, 2.0),
        ));
        // Close occluder between light (0, 0, 2.0) and right edge (1.2, 0, 0.0) at t=0.8 -> (0.96, 0.0, 0.4).
        // Width 0.28 spans x in [0.82, 1.10], leaving the orthographic camera ray at x=+1.2 unobstructed.
        // Distance from (1.2, 0, 0) to occluder along light ray is 0.466m (< old buggy 0.617m shift).
        occluder = w
            .spawn((
                white()
                    .with_size(Vec2::new(0.28, 2.0))
                    .with_shadow_policy(Sprite3dShadowPolicy::FollowTransform)
                    .with_cast_local_shadows(true),
                Transform::from_xyz(0.96, 0.0, 0.4),
            ))
            .id();
    });

    // Edge pixel at x=+1.2 maps to sx = 128 + 1.2 * 64 = 205.
    // With the fixed plane intersection, x=+1.2 has signed_plane == 0 so zero false shift occurs
    // and the close occluder cleanly shadows it.
    let shadowed = scene.render("face-light-local-shadowed");
    let shadowed_edge = pixel(&shadowed, 205, 128)[0];

    scene.change(|w| {
        w.despawn(occluder);
    });
    let lit = scene.render("face-light-local-lit");
    let lit_edge = pixel(&lit, 205, 128)[0];
    assert!(
        lit_edge > shadowed_edge.saturating_add(45),
        "expected close occluder to shadow FaceLight edge without false shift leak: lit={lit_edge}, shadowed={shadowed_edge}"
    );
}
