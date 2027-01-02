use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nara_asset::model::{Material3dAsset, Material3dDescriptor};
use nara_core::{Aabb3d, Affine3A, Color, Mat4, Quat, Vec3, camera::rh::view::look_at_mat4};
use nara_ecs::{Schedule, World};
use nara_render_3d::{
    Camera, CameraOcclusionFade3d, CameraProjection, CascadeRedraw, DirectionalLight, Gpu3dPass,
    GpuDrivenConfig, GpuDrivenMode, Mesh3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
    NotShadowCaster, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView,
    ShadowConfig3d, ShadowMobility3d, ShadowStability, StandardMaterial, ViewOcclusionFades3d,
    geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use super::common::read_image;

use crate::request_gpu;

fn look_at_world(eye: Vec3, target: Vec3) -> Mat4 {
    look_at_mat4(eye, target, Vec3::Y).inverse()
}

fn make_frame(
    image: RenderImagePacket,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    proj: CameraProjection,
    cam_world: Mat4,
) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        mapping: proj.view_mapping(cam_world, view.viewport).unwrap().into(),
        ..view
    });
    build_image_render_frame_packet(generation, frame, &views, image)
        .unwrap()
        .unwrap()
}

struct SplitStabilityFeature {
    stable_revision: Arc<AtomicU64>,
    dynamic_active: Arc<AtomicBool>,
    calls: Arc<Mutex<[usize; 3]>>,
}

impl RenderFeature3d for SplitStabilityFeature {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::CAST_SHADOWS,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn shadow_stability(&self, layer: &RenderFeature3dShadowCasterView<'_>) -> ShadowStability {
        match layer.cascade_index {
            0 => {
                if self.dynamic_active.load(Ordering::Relaxed) {
                    ShadowStability::Dynamic
                } else {
                    ShadowStability::Inactive
                }
            }
            1 | 2 => ShadowStability::Stable {
                revision: self.stable_revision.load(Ordering::Relaxed),
                bounds: Aabb3d::new(Vec3::new(-10.0, -1.0, -20.0), Vec3::new(10.0, 4.0, 2.0))
                    .unwrap(),
            },
            _ => ShadowStability::Inactive,
        }
    }

    fn prepare_shadow_cascade(
        &mut self,
        layer: &RenderFeature3dShadowCasterView<'_>,
        _: &mut RenderFeature3dPrepare<'_, '_>,
        _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.calls.lock().unwrap()[layer.cascade_index] += 1;
        Ok(())
    }

    fn draw(
        &mut self,
        _: &mut wgpu::RenderPass<'_>,
        _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_csm_all_six_state_machine_transitions_and_stale_shadow_clearing() {
    let gpu = request_gpu();
    let backend = gpu.adapter().get_info().backend;
    eprintln!(
        "static_csm 6-row state machine adapter: {:?}",
        gpu.adapter().get_info()
    );

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 48.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.15,
        static_cascade_snap_texels: 4,
        ..Default::default()
    });
    let sun = world
        .spawn((
            DirectionalLight {
                shadows_enabled: true,
                intensity: 3.5,
                ..Default::default()
            },
            Transform {
                rotation: Quat::from_rotation_y(0.42) * Quat::from_rotation_x(-0.78),
                ..Default::default()
            },
        ))
        .id();

    let floor_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.85, 0.85, 0.85),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    );
    let pillar_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.35, 0.55, 0.78),
            roughness: 0.6,
            ..Default::default()
        })
        .unwrap(),
    );
    let dyn_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.92, 0.32, 0.18),
            roughness: 0.5,
            ..Default::default()
        })
        .unwrap(),
    );

    // Static ground plane + static pillar (no ShadowMobility3d => automatic Static eligibility).
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(36.0, 0.2, 36.0)).unwrap()),
        StandardMaterial::from_asset(floor_mat),
        Transform::from_translation(Vec3::new(0.0, -0.1, -10.0)),
    ));
    let static_pillar = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.2, 3.0, 1.2)).unwrap()),
            StandardMaterial::from_asset(pillar_mat),
            Transform::from_translation(Vec3::new(-3.0, 1.5, -10.0)),
        ))
        .id();

    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(80.0),
    };
    let cam_world = look_at_world(Vec3::new(0.0, 9.5, 4.0), Vec3::new(0.0, 0.0, -10.0));
    let extent = Extent2d::new(256, 256).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam_entity = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(cam_world, viewport).unwrap(),
        0,
        Some(Color::rgb(0.1, 0.15, 0.22)),
    );

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let stable_rev = Arc::new(AtomicU64::new(1));
    let dyn_feat = Arc::new(AtomicBool::new(false));
    let feat_calls = Arc::new(Mutex::new([0usize; 3]));

    let mut pass = Gpu3dPass::default();
    pass.register_feature(SplitStabilityFeature {
        stable_revision: stable_rev.clone(),
        dynamic_active: dyn_feat.clone(),
        calls: feat_calls.clone(),
    });
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0u64;

    let mut render = |world: &mut World| {
        spatial.run(world);
        frame += 1;
        let packet = make_frame(image, view, generation, frame, proj, cam_world);
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        if world.contains_resource::<nara_render_core::gpu::GpuProfilerConfig>()
            && gpu
                .device()
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            renderer
                .wait_for_pending_timings(std::time::Duration::from_secs(10))
                .unwrap();
            let (_, Some(timings)) = renderer
                .gpu_timings_for_submission(report.ticket.ticket())
                .unwrap()
            else {
                panic!("missing CSM subpass timings");
            };
            let scopes = timings.scopes();
            for i in 0..3 {
                let prefix = format!("3d.csm.c{i}.");
                let find = |suffix: &str| {
                    scopes
                        .flat()
                        .iter()
                        .find(|s| s.label == format!("{prefix}{suffix}"))
                        .unwrap()
                };
                let base = find("static");
                find("copy");
                // C0 only has a dynamic feature. Its static pass must stay intact.
                let active = if i == 0 {
                    assert!(scopes.children(base.index).next().is_none());
                    find("dynamic")
                } else {
                    base
                };
                for child in ["feature_prepare", "raster", "feature"] {
                    assert_eq!(find(child).parent, Some(active.index));
                }
            }
            eprintln!("Verified nested CSM scopes on {backend:?}");
        }
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        let calls = std::mem::take(&mut *feat_calls.lock().unwrap());
        eprintln!(
            "[{backend:?}] 6-row frame {frame}: static_reused={:?} static_redrawn={:?} dyn_overlay={:?} reused={:?} reasons={:?} feat_calls={calls:?} allocs=({},{})",
            stats.static_reused_cascades,
            stats.static_redrawn_cascades,
            stats.dynamic_overlay_cascades,
            stats.reused_cascades,
            stats.static_reasons,
            report.work.created_buffer_calls,
            report.work.created_texture_calls
        );
        (pixels, stats, calls, report.work)
    };

    // Row 1: Invalid, !dyn -> Clear + Static draw + Copy.
    let (baseline_static, s1, c1, _) = render(&mut world);
    assert_eq!(
        s1.actions,
        [nara_render_3d::CascadeAction::RedrawStaticThenCopy; 3]
    );
    assert_eq!(s1.copy_bytes, [256 * 256 * 4; 3]);
    assert_eq!(s1.static_candidates, [2; 3]);
    assert_eq!(s1.dynamic_candidates, [0; 3]);
    assert_eq!(s1.static_redrawn_cascades, [1, 1, 1]);
    assert_eq!(s1.static_reasons, [Some(CascadeRedraw::Cold); 3]);
    assert_eq!(s1.dynamic_overlay_cascades, [0, 0, 0]);
    assert_eq!(
        c1,
        [0, 1, 1],
        "Stable feature on C1/C2 prepares on Cold static draw"
    );

    // Row 3: Valid, prev !dyn, curr !dyn -> ReuseFinal (0 draws, 0 copies, 0 allocs).
    let (px2, s2, c2, w2) = render(&mut world);
    assert_eq!(s2.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s2.static_invalidations.iter().sum::<u8>(), 0);
    assert_eq!(s2.actions, [nara_render_3d::CascadeAction::ReuseFinal; 3]);
    assert_eq!(s2.copy_bytes, [0; 3]);
    assert_eq!(s2.reused_cascades, [1, 1, 1]);
    assert_eq!(s2.dynamic_overlay_cascades, [0, 0, 0]);
    assert_eq!(c2, [0, 0, 0]);
    assert_eq!((w2.created_buffer_calls, w2.created_texture_calls), (0, 0));
    assert_eq!(px2, baseline_static);

    // Row 4: Valid, prev !dyn, curr dyn -> Copy + Dynamic Load (static pages MUST stay reused!).
    let dyn_cube = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.5, 2.2, 1.5)).unwrap()),
            StandardMaterial::from_asset(dyn_mat),
            ShadowMobility3d::Dynamic,
            Transform::from_translation(Vec3::new(1.5, 1.1, -9.5)),
        ))
        .id();
    let (px3, s3, c3, _) = render(&mut world);
    assert_eq!(s3.static_reused_cascades, [1, 1, 1]);
    assert!(s3.dynamic_overlay_cascades.contains(&1));
    assert_eq!(
        c3,
        [0, 0, 0],
        "Stable feature on C1/C2 MUST NOT re-prepare during dynamic overlay"
    );
    let darkened_by_dyn = baseline_static
        .iter()
        .zip(&px3)
        .filter(|(a, b)| a[0].saturating_sub(b[0]) > 20)
        .count();
    assert!(
        darkened_by_dyn > 80,
        "dynamic caster must visibly cast shadow over static depth (darkened={darkened_by_dyn})"
    );

    // Row 5: Valid, prev dyn, curr dyn -> Copy + Dynamic Load (move dynamic cube; zero ghost trail!).
    world.get_mut::<Transform>(dyn_cube).unwrap().translation.x = 4.2;
    let (px4, s4, _, _) = render(&mut world);
    assert_eq!(s4.static_reused_cascades, [1, 1, 1]);
    assert!(s4.dynamic_overlay_cascades.contains(&1));
    assert_ne!(px4, px3);

    // Row 6 (CRITICAL!): Valid, prev dyn, curr !dyn -> CopyStaticOnly clears stale dynamic shadow!
    world.despawn(dyn_cube);
    let (px5, s5, _, _) = render(&mut world);
    assert_eq!(s5.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s5.dynamic_overlay_cascades, [0, 0, 0]);
    assert!(
        s5.redrawn_cascades.contains(&1),
        "Row 6 must copy static_depth -> depth to clear stale dynamic shadow"
    );
    assert_eq!(
        px5, baseline_static,
        "Row 6 MUST completely clear stale dynamic shadow and match baseline_static pixel-for-pixel!"
    );

    // Row 3 again immediately after Row 6 cleanup: full reuse!
    let (px6, s6, _, w6) = render(&mut world);
    assert_eq!(s6.reused_cascades, [1, 1, 1]);
    assert_eq!((w6.created_buffer_calls, w6.created_texture_calls), (0, 0));
    assert_eq!(px6, baseline_static);

    // Feature Dynamic -> Inactive transition also triggers Row 6 without invalidating static pages.
    dyn_feat.store(true, Ordering::Relaxed);
    let (_, s7, c7, _) = render(&mut world);
    assert_eq!(s7.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s7.dynamic_overlay_cascades[0], 1);
    assert_eq!(c7, [1, 0, 0]);
    dyn_feat.store(false, Ordering::Relaxed);
    let (_, s8, c8, _) = render(&mut world);
    assert_eq!(s8.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s8.dynamic_overlay_cascades[0], 0);
    assert_eq!(s8.redrawn_cascades[0], 1);
    assert_eq!(c8, [0, 0, 0]);

    // Row 2: Static invalid + curr dyn -> Clear + Static draw + Copy + Dynamic Load.
    dyn_feat.store(true, Ordering::Relaxed);
    world
        .get_mut::<Transform>(static_pillar)
        .unwrap()
        .translation
        .x = -1.8;
    let mut profiling = nara_render_core::gpu::GpuProfilerConfig::default();
    profiling.pass_profiling = true;
    profiling.scope_profiling = true;
    world.insert_resource(profiling);
    let (px9, s9, c9, _) = render(&mut world);
    world.remove_resource::<nara_render_core::gpu::GpuProfilerConfig>();
    assert_eq!(s9.static_redrawn_cascades, [1, 1, 1]);
    assert_eq!(s9.static_reasons, [Some(CascadeRedraw::Casters); 3]);
    assert_eq!(s9.static_invalidations[CascadeRedraw::Casters as usize], 3);
    assert_eq!(s9.dynamic_overlay_cascades[0], 1);
    assert_eq!(c9, [1, 1, 1]);
    assert_ne!(px9, baseline_static);

    // Rotating the sun invalidates static pages with Light.
    world.get_mut::<Transform>(sun).unwrap().rotation =
        Quat::from_rotation_y(-0.35) * Quat::from_rotation_x(-0.65);
    let (_, s10, _, _) = render(&mut world);
    assert_eq!(s10.static_reasons, [Some(CascadeRedraw::Light); 3]);

    // Stable feature revision bump invalidates ONLY C1 & C2 (where it is Stable), keeping C0 reused!
    stable_rev.store(2, Ordering::Relaxed);
    let (_, s11, _, _) = render(&mut world);
    assert_eq!(s11.static_reasons[0], None);
    assert_eq!(s11.static_reasons[1], Some(CascadeRedraw::Casters));
    assert_eq!(s11.static_reasons[2], Some(CascadeRedraw::Casters));

    // A moving animated mask must stay on the dynamic overlay even with explicit static mobility.
    use nara_asset::model::{AlphaMode, MToonDescriptor, ShadingModel3d};
    let mask = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
            Transform::default(),
            ShadowMobility3d::Static,
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    shading_model: ShadingModel3d::MToon,
                    alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
                    mtoon: Some(Box::new(MToonDescriptor {
                        uv_animation_scroll_x_speed: 0.25,
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id();
    render(&mut world);
    world.get_mut::<Transform>(mask).unwrap().translation.x += 0.5;
    let (_, animated, _, _) = render(&mut world);
    assert_eq!(animated.static_reused_cascades, [1; 3]);

    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_csm_guard_band_camera_walk_reuses_all_three_cascades_and_matches_full_redraw_parity() {
    let gpu = request_gpu();
    let backend = gpu.adapter().get_info().backend;
    eprintln!(
        "static_csm guard-band + parity adapter: {:?}",
        gpu.adapter().get_info()
    );

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 512,
        shadow_distance: 72.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.20,
        static_cascade_snap_texels: 4,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.5,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.50) * Quat::from_rotation_x(-0.72),
            ..Default::default()
        },
    ));

    let ground_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.76, 0.78, 0.72),
            roughness: 0.88,
            ..Default::default()
        })
        .unwrap(),
    );
    let stone_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.42, 0.50, 0.62),
            roughness: 0.7,
            ..Default::default()
        })
        .unwrap(),
    );
    let hero_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.95, 0.36, 0.16),
            roughness: 0.45,
            ..Default::default()
        })
        .unwrap(),
    );

    // Wide valley floor.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(140.0, 0.4, 140.0)).unwrap()),
        StandardMaterial::from_asset(ground_mat),
        Transform::from_translation(Vec3::new(0.0, -0.2, -32.0)),
    ));

    // Static MultiMesh3d colonnade spanning C0 (near), C1 (mid), and C2 (far)!
    let mut pillars = Vec::new();
    for row in 0..10 {
        for side in [-1.0f32, 1.0] {
            let x = side * (4.2 + (row % 3) as f32 * 1.4);
            let z = -(row as f32) * 6.0 - 4.0;
            pillars.push(MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(x, 2.0, z)),
                ..Default::default()
            });
        }
    }
    world.spawn((
        MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::new(1.4, 4.0, 1.4)).unwrap(),
            MultiMesh3dInstances::new(pillars).unwrap(),
        ),
        StandardMaterial::from_asset(stone_mat.clone()),
        Transform::IDENTITY,
    ));

    // Dynamic moving hero caster in foreground.
    let dyn_hero = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.3, 2.4, 1.3)).unwrap()),
            StandardMaterial::from_asset(hero_mat),
            ShadowMobility3d::Dynamic,
            Transform::from_translation(Vec3::new(0.0, 1.2, -9.0)),
        ))
        .id();

    // Off-frustum static trigger cube used ONLY to force full static redraw under the EXACT SAME
    // frozen projection for pixel-exact parity verification!
    let off_screen_trigger = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.1)).unwrap()),
            StandardMaterial::from_asset(stone_mat),
            NotShadowCaster,
            Transform::from_translation(Vec3::new(250.0, 0.0, 250.0)),
        ))
        .id();

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(120.0),
    };
    let extent = Extent2d::new(320, 240).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam_entity = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let base_eye = Vec3::new(0.0, 10.0, 8.0);
    let base_target = Vec3::new(0.0, 1.0, -18.0);
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(look_at_world(base_eye, base_target), viewport)
            .unwrap(),
        0,
        Some(Color::rgb(0.42, 0.62, 0.86)),
    );

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0u64;

    let mut render_at = |world: &mut World, eye: Vec3, target: Vec3| {
        spatial.run(world);
        frame += 1;
        let cam_world = look_at_world(eye, target);
        let packet = make_frame(image, view, generation, frame, proj, cam_world);
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        eprintln!(
            "[{backend:?}] walk frame {frame}: static_reused={:?} static_reasons={:?} dyn_overlay={:?} allocs=({},{})",
            stats.static_reused_cascades,
            stats.static_reasons,
            stats.dynamic_overlay_cascades,
            report.work.created_buffer_calls,
            report.work.created_texture_calls
        );
        (pixels, stats, report.work)
    };

    // Frame 1: Cold start freezes C0, C1, C2 with 20% guard band.
    let (_, s1, _) = render_at(&mut world, base_eye, base_target);
    assert_eq!(s1.static_redrawn_cascades, [1, 1, 1]);

    // The first dirty transaction after cold start needs a second final page.
    // Warm both banks before measuring the four steady-state steps, as in E04.
    let (_, warm, work) = render_at(&mut world, base_eye, base_target);
    assert_eq!(warm.static_reused_cascades, [1; 3]);
    assert!(warm.dynamic_overlay_cascades.contains(&1));
    assert_eq!(work.created_buffer_calls, 0);
    assert!(work.created_texture_calls <= 1);

    // Small camera walks inside guard band + moving dynamic hero ->
    // ALL THREE cascades (C0, C1, C2) reuse cached static pages with ZERO allocations!
    let mut cached_walk_pixels = Vec::new();
    let mut walk_eye = base_eye;
    let mut walk_target = base_target;
    for step in 1..=4 {
        let delta = Vec3::new(step as f32 * 0.12, 0.0, -(step as f32) * 0.10);
        walk_eye = base_eye + delta;
        walk_target = base_target + delta;
        world.get_mut::<Transform>(dyn_hero).unwrap().translation.x = (step as f32 - 2.0) * 1.1;
        let (px, stats, work) = render_at(&mut world, walk_eye, walk_target);
        assert_eq!(
            stats.static_reused_cascades,
            [1, 1, 1],
            "small camera walk step {step} inside guard band must reuse static pages across ALL 3 cascades"
        );
        assert!(stats.dynamic_overlay_cascades.contains(&1));
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "cached walk step {step} must perform 0 steady-state GPU allocations"
        );
        if step == 4 {
            cached_walk_pixels = px;
        }
    }

    // Force full static+dynamic redraw under the EXACT SAME frozen projection by toggling
    // an off-frustum static caster (static_caster_revision bumps, frozen projection unchanged!).
    world
        .entity_mut(off_screen_trigger)
        .remove::<NotShadowCaster>();
    let (full_redraw_pixels, s6, _) = render_at(&mut world, walk_eye, walk_target);
    assert_eq!(
        s6.static_reasons,
        [Some(CascadeRedraw::Casters); 3],
        "off-screen static caster toggle forces full static redraw under identical frozen projection"
    );

    // Assert PIXEL-EXACT parity between cached-static + dynamic-overlay vs full redraw!
    let mut max_channel_diff = 0u8;
    let mut diff_pixels = 0usize;
    for (a, b) in cached_walk_pixels.iter().zip(&full_redraw_pixels) {
        let d = a[0]
            .abs_diff(b[0])
            .max(a[1].abs_diff(b[1]))
            .max(a[2].abs_diff(b[2]));
        if d > 0 {
            diff_pixels += 1;
            max_channel_diff = max_channel_diff.max(d);
        }
    }
    eprintln!(
        "[{backend:?}] static-cache vs full-redraw parity: diff_pixels={diff_pixels} max_channel_diff={max_channel_diff}"
    );
    assert_eq!(
        max_channel_diff, 0,
        "cached static CSM + dynamic overlay must match full redraw pixel-for-pixel under the same frozen projection"
    );

    // Tall dynamic caster upstream along the light ray (inside the cascade XY span,
    // exceeding cached conservative Z span) triggers clean Projection invalidation!
    let sun_rot = Quat::from_rotation_y(0.50) * Quat::from_rotation_x(-0.72);
    let toward_light = -(sun_rot * Vec3::NEG_Z);
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(2.0, 2.0, 2.0)).unwrap()),
        ShadowMobility3d::Dynamic,
        Transform::from_translation(Vec3::new(0.0, 1.0, -18.0) + toward_light * 220.0),
    ));
    let (_, s7, _) = render_at(&mut world, walk_eye, walk_target);
    assert!(
        s7.static_reasons.contains(&Some(CascadeRedraw::Projection)),
        "dynamic caster exceeding cached Z span must invalidate with Projection cleanly: {:?}",
        s7.static_reasons
    );

    // Smooth camera walk stepping past C0's guard band (avoiding 1-frame teleport
    // auto-cut) triggers clean `CascadeRedraw::Projection` invalidation while farther cascades
    // remain reused until their own guard bands are crossed!
    let mut saw_c0_projection = false;
    let mut cur_eye = walk_eye;
    let mut cur_target = walk_target;
    for _ in 0..8 {
        let step_delta = Vec3::new(0.85, 0.0, -0.65);
        cur_eye += step_delta;
        cur_target += step_delta;
        let (_, stats, _) = render_at(&mut world, cur_eye, cur_target);
        if stats.static_reasons[0] == Some(CascadeRedraw::Projection) {
            saw_c0_projection = true;
            break;
        }
    }
    assert!(
        saw_c0_projection,
        "smooth camera walk stepping outside C0 guard band must trigger Projection redraw"
    );

    // Optional visual side-by-side comparison PNG: [Cached | Full Redraw | 16x Diff].
    if let Some(path) = std::env::var_os("NARA_W106_D_STATIC_CSM_PNG") {
        let w = extent.width as usize;
        let h = extent.height as usize;
        let out_w = w * 3;
        let mut strip = vec![[0u8; 4]; out_w * h];
        for y in 0..h {
            for x in 0..w {
                let a = cached_walk_pixels[y * w + x];
                let b = full_redraw_pixels[y * w + x];
                let diff = [
                    a[0].abs_diff(b[0]).saturating_mul(16),
                    a[1].abs_diff(b[1]).saturating_mul(16),
                    a[2].abs_diff(b[2]).saturating_mul(16),
                    255,
                ];
                strip[y * out_w + x] = a;
                strip[y * out_w + w + x] = b;
                strip[y * out_w + 2 * w + x] = diff;
            }
        }
        let path = std::path::PathBuf::from(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        write_rgba8_png(&path, out_w as u32, h as u32, bytemuck::cast_slice(&strip)).unwrap();
    }

    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_csm_parallel_static_mesh_threshold_invalidates_frozen_page() {
    let gpu = request_gpu();
    let backend = gpu.adapter().get_info().backend;

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 48.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.20,
        static_cascade_snap_texels: 4,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.5,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.45) * Quat::from_rotation_x(-0.75),
            ..Default::default()
        },
    ));

    let floor_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.85, 0.85, 0.85),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    );
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(40.0, 0.2, 40.0)).unwrap()),
        StandardMaterial::from_asset(floor_mat),
        Transform::from_translation(Vec3::new(0.0, -0.1, -10.0)),
    ));

    // Spawn 280 (>= 256 RIGID_EXTRACT_PAR_THRESHOLD) identical-archetype static rigid meshes so
    // `static_meshes.rs` executes its parallel precompute + commit path.
    let cube_mesh = geometry::cuboid(Vec3::new(0.6, 2.2, 0.6)).unwrap();
    let mut rigid_casters = Vec::with_capacity(280);
    for i in 0..280usize {
        let pos = if i == 0 {
            Vec3::new(-2.0, 1.1, -10.0)
        } else {
            // Place remaining casters off to the side/back so hero caster 0 shadow is clearly visible.
            Vec3::new(
                20.0 + (i % 16) as f32 * 1.5,
                0.5,
                -25.0 - (i / 16) as f32 * 1.5,
            )
        };
        rigid_casters.push(
            world
                .spawn((
                    Mesh3d::from_mesh(Arc::clone(&cube_mesh)),
                    Transform::from_translation(pos),
                ))
                .id(),
        );
    }

    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(80.0),
    };
    let cam_world = look_at_world(Vec3::new(0.0, 9.0, 3.0), Vec3::new(0.0, 0.0, -10.0));
    let extent = Extent2d::new(192, 192).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam_entity = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(cam_world, viewport).unwrap(),
        0,
        Some(Color::rgb(0.1, 0.15, 0.22)),
    );

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0u64;
    let mut render = |world: &mut World| {
        spatial.run(world);
        frame += 1;
        let packet = make_frame(image, view, generation, frame, proj, cam_world);
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        (pixels, stats)
    };

    // Frame 1: Cold build; Frame 2: Warm static reuse.
    let (px1, s1) = render(&mut world);
    assert_eq!(s1.static_reasons, [Some(CascadeRedraw::Cold); 3]);
    let (px2, s2) = render(&mut world);
    assert_eq!(s2.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s2.static_invalidations.iter().sum::<u8>(), 0);
    assert_eq!(px1, px2);

    // Frame 3: Move caster 0 (part of the >=256 parallel rigid table) inside the frozen projection!
    world
        .get_mut::<Transform>(rigid_casters[0])
        .unwrap()
        .translation
        .x = 2.5;
    let (px3, s3) = render(&mut world);
    eprintln!(
        "[{backend:?}] parallel static threshold move: static_reasons={:?}",
        s3.static_reasons
    );
    assert_eq!(
        s3.static_reasons,
        [Some(CascadeRedraw::Casters); 3],
        "moving a static caster in >=256 rigid table MUST invalidate static CSM pages"
    );
    assert_ne!(px3, px2, "moved caster shadow must visibly move on floor");

    // Frame 4: Steady reuse resumes cleanly.
    let (px4, s4) = render(&mut world);
    assert_eq!(s4.static_reused_cascades, [1, 1, 1]);
    assert_eq!(px4, px3);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_csm_camera_occlusion_fade_invalidates_enter_sustained_and_exit() {
    let gpu = request_gpu();
    let backend = gpu.adapter().get_info().backend;

    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 48.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.20,
        static_cascade_snap_texels: 4,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.5,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.42) * Quat::from_rotation_x(-0.78),
            ..Default::default()
        },
    ));

    let floor_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.85, 0.85, 0.85),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    );
    let pillar_mat = Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.35, 0.55, 0.78),
            roughness: 0.6,
            ..Default::default()
        })
        .unwrap(),
    );
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(36.0, 0.2, 36.0)).unwrap()),
        StandardMaterial::from_asset(floor_mat),
        Transform::from_translation(Vec3::new(0.0, -0.1, -10.0)),
    ));
    let pillar = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(2.0, 3.2, 2.0)).unwrap()),
            StandardMaterial::from_asset(pillar_mat),
            Transform::from_translation(Vec3::new(-1.5, 1.6, -10.0)),
        ))
        .id();

    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(80.0),
    };
    let cam_world = look_at_world(Vec3::new(0.0, 9.5, 4.0), Vec3::new(0.0, 0.0, -10.0));
    let extent = Extent2d::new(192, 192).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let cam_entity = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            CameraOcclusionFade3d::default().with_affect_shadows(true),
        ))
        .id();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        cam_entity,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        proj.view_mapping(cam_world, viewport).unwrap(),
        0,
        Some(Color::rgb(0.1, 0.15, 0.22)),
    );

    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0u64;
    let mut render = |world: &mut World| {
        spatial.run(world);
        frame += 1;
        let packet = make_frame(image, view, generation, frame, proj, cam_world);
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        eprintln!(
            "[{backend:?}] occlusion-fade frame {frame}: static_reasons={:?} static_reused={:?} dyn_overlay={:?}",
            stats.static_reasons, stats.static_reused_cascades, stats.dynamic_overlay_cascades
        );
        (pixels, stats)
    };

    // Frame 1 (Cold) + Frame 2 (Warm reuse): solid baseline shadow on static page.
    let (baseline_solid, s1) = render(&mut world);
    assert_eq!(s1.static_reasons, [Some(CascadeRedraw::Cold); 3]);
    let (px2, s2) = render(&mut world);
    assert_eq!(s2.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s2.static_invalidations.iter().sum::<u8>(), 0);
    assert_eq!(px2, baseline_solid);

    // Frame 3 (Enter fade): pillar fades to near-invisible opacity=0.05 with affect_shadows=true.
    // Static pages MUST invalidate (Casters) so the old solid shadow is removed from static_depth!
    let mut fades = ViewOcclusionFades3d::default();
    fades.set_camera_fade(cam_entity, pillar, 0.05);
    world.insert_resource(fades);
    let (px_enter, s3) = render(&mut world);
    assert_eq!(s3.static_reasons, [Some(CascadeRedraw::Casters); 3]);
    assert_eq!(s3.dynamic_overlay_cascades, [1, 1, 1]);
    // Floor shadow area must visibly brighten once the solid shadow leaves static_depth.
    let brightened_enter = px_enter
        .iter()
        .zip(&baseline_solid)
        .filter(|(faded, solid)| faded[0].saturating_sub(solid[0]) > 20)
        .count();
    assert!(
        brightened_enter > 50,
        "faded static caster shadow must not remain baked into static_depth (brightened={brightened_enter})"
    );

    // Frame 4 (Sustained fade): stays invalidated while shadow-affecting fade is active.
    world
        .resource_mut::<ViewOcclusionFades3d>()
        .set_camera_fade(cam_entity, pillar, 0.25);
    let (_, s4) = render(&mut world);
    assert_eq!(s4.static_reasons, [Some(CascadeRedraw::Casters); 3]);
    assert_eq!(s4.dynamic_overlay_cascades, [1, 1, 1]);

    // Frame 5 (Exit fade): clearing fades MUST invalidate static pages (Casters) to restore
    // the pillar into static_depth and match `baseline_solid` pixel-for-pixel!
    world.resource_mut::<ViewOcclusionFades3d>().clear();
    let (px_exit, s5) = render(&mut world);
    assert_eq!(s5.static_reasons, [Some(CascadeRedraw::Casters); 3]);
    assert_eq!(s5.dynamic_overlay_cascades, [0, 0, 0]);
    assert_eq!(
        px_exit, baseline_solid,
        "exiting occlusion fade must rebuild static_depth and match baseline_solid pixel-for-pixel"
    );

    // Frame 6 (Steady reuse after exit): all 3 cascades reuse static & final pages untouched!
    let (px_reuse, s6) = render(&mut world);
    assert_eq!(s6.static_reused_cascades, [1, 1, 1]);
    assert_eq!(s6.reused_cascades, [1, 1, 1]);
    assert_eq!(px_reuse, baseline_solid);
    renderer.check_errors().unwrap();
}

// Inspect production R-domain outputs without depending on a reconstruction kernel.
struct InspectSources;
impl nara_render_core::gpu::ReconstructionPass for InspectSources {
    fn requirements(
        &self,
        _: &nara_render_core::gpu::ResolvedViewPlan,
    ) -> Result<nara_render_core::gpu::ReconstructionRequirements, WgpuRenderError> {
        Ok(nara_render_core::gpu::ReconstructionRequirements {
            output: wgpu::TextureFormat::Rgba16Float,
            history: None,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        })
    }
    fn record(
        &mut self,
        context: nara_render_core::gpu::ReconstructionContext<'_>,
        binding: nara_render_core::gpu::ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        let inputs = binding.temporal.unwrap().inputs;
        assert_eq!(
            inputs.motion.target.format,
            nara_render_core::gpu::TEMPORAL_VELOCITY_FORMAT
        );
        assert_eq!(inputs.reactive.target.format, wgpu::TextureFormat::R8Unorm);
        for surface in [inputs.depth, inputs.motion, inputs.reactive] {
            assert_eq!(surface.region, binding.color.region);
        }
        assert_eq!(inputs.exposure.scene_pre_exposure, 1.0);
        let display = inputs.exposure.display_exposure.unwrap();
        assert_eq!(display.target.format, wgpu::TextureFormat::Rgba32Float);
        assert_eq!(display.target.extent, Extent2d::new(1, 1).unwrap());
        drop(nara_render_core::gpu::begin_color_pass(
            context.encoder,
            binding.output.target.view,
            "E04 display",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ));
        Ok(())
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn e04_static_csm_survives_admitted_drs_then_a_real_caster_moves() {
    use nara_render_core::{
        ImageRegion, ViewResolution,
        gpu::{
            HistoryHook, HistoryTransactions, HistoryVersionPoolConfig, ReconstructionMode,
            ResolvedViewPlan, SubmissionTicket, TemporalViewId,
        },
        temporal_mip_lod_bias, temporal_phase_count,
    };
    let gpu = request_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_reconstruction(InspectSources)
        .unwrap();
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 48.,
        static_cascade_cache: true,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.0,
            ..Default::default()
        },
        Transform::IDENTITY.with_looking_to(Vec3::new(0.3, -1., 0.3), Vec3::Y),
    ));
    let caster = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(2.)).unwrap()),
            Transform::from_xyz(0., 0., -8.),
        ))
        .id();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            nara_render_3d::AutoExposure3d::default(),
        ))
        .id();
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let extent = Extent2d::new(256, 256).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let display = ImageRegion::full(extent).unwrap();
    let proj = CameraProjection::default();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        display.active,
        proj.view_mapping(Mat4::IDENTITY, display.active).unwrap(),
        0,
        Some(Color::BLACK),
    );
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut transactions = HistoryTransactions::new(gpu.epoch());
    let mut previous = None;
    // Warm both page banks, then force 120 consecutive dirty frames with no allocations.
    for (i, width) in [256, 256, 129, 193, 128, 256, 256]
        .into_iter()
        .chain(std::iter::repeat_n(256, 120))
        .enumerate()
    {
        if i >= 6 {
            world.get_mut::<Transform>(caster).unwrap().translation.x =
                if i % 2 == 0 { 0.5 } else { 0. };
        }
        spatial.run(&mut world);
        let packet = make_frame(image, view, generation, i as u64 + 1, proj, Mat4::IDENTITY);
        let mut plan = ResolvedViewPlan::native(
            ViewResolution::new(
                display,
                ImageRegion::new(ViewportRect::new(0, 0, width, width).unwrap(), extent).unwrap(),
            )
            .unwrap(),
        );
        plan.reconstruction = ReconstructionMode::External(1);
        let tx = transactions
            .reserve(
                TemporalViewId {
                    epoch: gpu.epoch(),
                    source: generation,
                    target: packet.temporal_target(),
                    registration_generation: packet
                        .image_registration()
                        .map_or(0, |r| r.generation()),
                    view_id: view.id,
                },
                HistoryVersionPoolConfig { max_in_flight: 2 },
                vec![],
            )
            .unwrap();
        plan.transaction = transactions.handle(tx);
        plan.sampling.previous = previous;
        let point = &mut plan.sampling.current;
        point.mip_lod_bias = temporal_mip_lod_bias(width, extent.width);
        point.phase_count = temporal_phase_count(width, extent.width);
        point.phase_index = i as u32 % point.phase_count;
        point.jitter_pixels =
            nara_core::Vec2::new(0.125, -0.25) * if i % 2 == 0 { 1.0 } else { -1.0 };
        previous = Some(*point);
        let input = RenderInput::capture(&world, packet)
            .with_view_plan(view.id, plan)
            .unwrap();
        let (image, report) = renderer.render_to_image(&world, &input).unwrap();
        assert!(transactions.record(tx));
        assert!(transactions.submit(
            tx,
            SubmissionTicket {
                epoch: gpu.epoch(),
                serial: i as u64 + 1
            }
        ));
        read_image(&gpu, &image);
        renderer.check_errors().unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap();
        let hook: &mut dyn HistoryHook = pass;
        assert!(transactions.commit(tx, hook));
        assert!(transactions.retire(tx, hook));
        let stats = pass.cascade_stats(view.id).unwrap();
        match i {
            0 => assert_eq!(stats.static_redrawn_cascades, [1; 3]),
            6.. => {
                assert_eq!(
                    stats.static_invalidations[CascadeRedraw::Casters as usize],
                    3
                );
                if i > 6 {
                    assert_eq!(report.work.created_texture_calls, 0, "animated frame {i}");
                }
            }
            _ => {
                assert_eq!(
                    stats.static_reused_cascades, [1; 3],
                    "width={width} {stats:?}"
                );
                assert_eq!(stats.static_invalidations.iter().sum::<u8>(), 0);
                if i >= 2 {
                    assert_eq!(report.work.created_texture_calls, 0, "width={width}");
                }
            }
        }
    }
}
