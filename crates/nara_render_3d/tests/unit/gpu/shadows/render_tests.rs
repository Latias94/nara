use nara_core::{Affine3A, Color, Mat4, Quat, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{Transform, propagate_spatial, register_spatial},
};
use std::sync::{Arc, Mutex};

use crate::{
    CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, ShadowConfig3d, SpotLight, StandardMaterial, geometry,
    gpu::{
        lod::LodViews,
        readback::{capture_pixels, read_image},
        scene::{SceneWorld, ViewGeometry, ViewVisibility},
    },
};

use super::{CASCADE_COUNT, Cascades};
use nara_render_data_3d::view_geometry::rebase_projection;

include!("../../../common/cascade_scene.rs");

fn fit_scene(scene: &mut SceneWorld, world: &World, packet: &RenderFramePacket) -> Cascades {
    let mut target = Default::default();
    scene.capture(&mut target, world, packet, false, &LodViews::default());
    let scene = &scene.view(&target);
    let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
    Cascades::new(
        scene,
        camera,
        &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        CASCADE_RESOLUTION,
        &[],
    )
    .unwrap()
}

#[test]
fn dynamic_crowd_projects_only_occupied_cells_and_their_proxies() {
    let (mut world, image, view) = oblique_cascade_scene();
    let records = (0..10_000)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(
                (i % 100) as f32,
                0.,
                -(i / 100) as f32,
            )),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let crowd = MultiMesh3d::from_mesh(
        geometry::cuboid(Vec3::ONE).unwrap(),
        MultiMesh3dInstances::new(records).unwrap(),
    )
    .with_shadow_proxy(geometry::cuboid(Vec3::splat(2.)).unwrap());
    let owner = world.spawn((crowd, crate::ShadowMobility3d::Dynamic)).id();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut scene = SceneWorld::default();
    for cache in [false, true] {
        world.resource_mut::<ShadowConfig3d>().static_cascade_cache = cache;
        let packet = cascade_frame(image, view, generation, 1 + u64::from(cache), Vec3::ZERO);
        let result = fit_scene(&mut scene, &world, &packet);
        assert_eq!(scene.instances.dynamic_caster_hosts.len(), 1);
        assert_eq!(
            scene.instances.multi_caster_buckets(owner).unwrap().len(),
            64
        );
        assert_eq!(result.projection_visits, 2 * 64);
    }
}

#[test]
fn mixed_proxy_overflow_selects_and_fits_the_ordinary_mesh() {
    let (mut world, image, view) = oblique_cascade_scene();
    let packet = cascade_frame(
        image,
        view,
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Vec3::ZERO,
    );
    let mut scene = SceneWorld::default();
    let light = fit_scene(&mut scene, &world, &packet).toward_light();
    let normal = MultiMesh3dInstance {
        transform: Affine3A::from_translation(light * 48.0 - Vec3::Z * 13.0),
        ..Default::default()
    };
    let owner = world
        .spawn(MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::splat(0.18)).unwrap(),
            MultiMesh3dInstances::new(vec![normal, proxy_outlier()]).unwrap(),
        ))
        .id();
    let ordinary = fit_scene(&mut scene, &world, &packet);
    world.get_mut::<MultiMesh3d>(owner).unwrap().shadow_proxy =
        Some(geometry::cuboid(Vec3::ONE).unwrap().into());
    let fallback = fit_scene(&mut scene, &world, &packet);
    assert_eq!(scene.instances.proxy_padding(owner), f32::INFINITY);
    assert!(scene.instances.shadow_proxy(owner).is_none());
    assert_eq!(fallback.matrices[2].relative, ordinary.matrices[2].relative);
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(1, &[normal])
        .unwrap();
    let recovered = fit_scene(&mut scene, &world, &packet);
    assert!(scene.instances.shadow_proxy(owner).is_some());
    assert!(recovered.inverse_depth_spans[2] < ordinary.inverse_depth_spans[2]);
}

#[test]
fn bucket_overflow_preserves_cold_cascade_depth_for_normal_and_proxy_bounds() {
    use nara_core::Aabb3d;
    // A positive camera Y overflows the unpadded box during rebasing. With a
    // zero origin the box survives rebasing, but proxy expansion still overflows.
    for eye in [Vec3::Y * 8.0, Vec3::ZERO] {
        let (mut world, image, view) = oblique_cascade_scene();
        let packet = cascade_frame(
            image,
            view,
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            eye,
        );
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        let fit = |scene: &mut SceneWorld, world: &World| fit_scene(scene, world, &packet);
        let mut scene = SceneWorld::default();
        let empty = fit(&mut scene, &world);
        let normal = eye - Vec3::Z * 13.0 + empty.toward_light() * 48.0;
        let at = |position| MultiMesh3dInstance {
            transform: Affine3A::from_translation(position),
            ..Default::default()
        };
        let mut records = vec![at(normal); 65];
        let anchor = |x| at(Vec3::new(normal.x - x, 0.0, normal.z));
        records[0] = anchor(100.0);
        records[1] = MultiMesh3dInstance {
            bounds: Aabb3d::new(Vec3::new(-0.5, -f32::MAX, -0.5), Vec3::splat(0.5)),
            ..anchor(11.0)
        };
        let mut host = MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::ONE).unwrap(),
            MultiMesh3dInstances::new(records).unwrap(),
        );
        if eye == Vec3::ZERO {
            host = host.with_shadow_proxy(geometry::cuboid(Vec3::splat(5.0)).unwrap());
        }
        let owner = world.spawn(host).id();
        fit(&mut scene, &world);
        // Shrinking the host pins the old grid. A cold grid separates the pair.
        world
            .get_mut::<MultiMesh3d>(owner)
            .unwrap()
            .instances
            .set_range(0, &[anchor(80.0)])
            .unwrap();
        let warm = fit(&mut scene, &world);
        let mut fresh = SceneWorld::default();
        let cold = fit(&mut fresh, &world);
        assert_eq!(
            scene.instances.multi_caster_buckets(owner).unwrap().len(),
            2
        );
        assert_eq!(
            fresh.instances.multi_caster_buckets(owner).unwrap().len(),
            3
        );
        let merged = scene.instances.multi_caster_buckets(owner).unwrap()[1];
        assert!(merged.contains(normal));
        if eye == Vec3::ZERO {
            let padding = scene.instances.shadow_proxy(owner).unwrap().padding;
            assert!(padding > 0.0 && super::pad_vertex_bounds(merged, padding).is_none());
        } else {
            assert!(
                merged
                    .transformed(Affine3A::from_translation(-camera.relative_origin(None)))
                    .is_none()
            );
        }
        assert!(cold.inverse_depth_spans[2] < empty.inverse_depth_spans[2]);
        assert_eq!(warm.inverse_depth_spans[2], cold.inverse_depth_spans[2]);
        assert_eq!(warm.matrices[2].relative, cold.matrices[2].relative);
        if eye != Vec3::ZERO {
            assert_eq!(warm.inverse_depth_spans, cold.inverse_depth_spans);
        }
    }
}

#[test]
fn cascade_texel_phase_survives_an_oblique_non_texel_rebase() {
    let (mut world, image, view) = oblique_cascade_scene();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let delta = Vec3::new(50_000.375, -202.5, 427.25);
    let mut origin = WorldOriginOffset3d {
        accumulated_offset: [8e9, -4e9, 6e9],
        ..Default::default()
    };
    let mut scene = SceneWorld::default();
    let mut sample = |frame, eye, origin| {
        world.insert_resource(origin);
        let packet = cascade_frame(image, view, generation, frame, eye);
        let mut target = Default::default();
        scene.capture(&mut target, &world, &packet, false, &LodViews::default());
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        Cascades::new(
            &scene.view(&target),
            camera,
            &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
            &ViewVisibility::default(),
            CASCADE_RESOLUTION,
            &[],
        )
        .unwrap()
    };
    let before = sample(1, delta, origin);
    origin.accumulated_offset = origin.local_to_world_f64(delta);
    let after = sample(2, Vec3::ZERO, origin);
    let light_from_world = look_to_mat4(Vec3::ZERO, before.light_direction, Vec3::Y);
    let light_delta = light_from_world.transform_vector3(delta).truncate();
    assert!(before.light_direction.abs().min_element() > 0.1);
    assert_eq!(before.texel_sizes, after.texel_sizes);
    assert!(before.texel_sizes.iter().any(|texel| {
        let shift = light_delta / *texel;
        (shift - shift.round()).abs().max_element() > 0.2
    }));
    for (before, after) in before.matrices.into_iter().zip(after.matrices) {
        assert!(before.relative.abs_diff_eq(after.relative, 1e-6));
    }
}

#[path = "gpu_native.rs"]
mod gpu_native;

#[test]
fn directional_filter_round_trips_through_view_padding() {
    use crate::ShadowFilterMode;
    use bytemuck::Zeroable;
    let (mut world, image, view) = oblique_cascade_scene();
    let packet = cascade_frame(
        image,
        view,
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Vec3::ZERO,
    );
    let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
    let mut scene = SceneWorld::default();
    let mut data = super::ViewData::zeroed();
    assert_eq!(ShadowFilterMode::default(), ShadowFilterMode::Pcf);
    for (mode, expected) in [
        (None, [0.0; 2]),
        (
            Some(ShadowFilterMode::Pcss {
                light_angular_radius: 0.00465,
                pcss_penumbra_scale: 1.5,
            }),
            [0.00465, 1.5],
        ),
        (
            Some(ShadowFilterMode::Pcss {
                light_angular_radius: f32::NAN,
                pcss_penumbra_scale: 1.0,
            }),
            [0.0; 2],
        ),
        (Some(ShadowFilterMode::Pcf), [0.0; 2]),
    ] {
        if let Some(mode) = mode {
            world.insert_resource(mode);
        }
        let cascades = fit_scene(&mut scene, &world, &packet);
        cascades.write_view(&mut data, camera);
        let decoded: &super::ViewData = bytemuck::from_bytes(bytemuck::bytes_of(&data));
        assert_eq!(decoded.shadow_texel_sizes[..3], cascades.texel_sizes);
        assert_eq!(
            decoded.shadow_inverse_depth_spans[..3],
            cascades.inverse_depth_spans
        );
        assert_eq!(
            [
                decoded.shadow_texel_sizes[3],
                decoded.shadow_inverse_depth_spans[3]
            ],
            expected
        );
    }
}

#[test]
fn frozen_static_cascade_shadow_depth_axis_tracks_current_camera_and_matches_feature() {
    use bytemuck::Zeroable;

    let (mut world, image, view) = oblique_cascade_scene();
    let config = ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 24.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.25,
        static_cascade_snap_texels: 4,
        ..Default::default()
    };
    world.insert_resource(config);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(48.0),
    };
    let make_pkt = |frame, eye: Vec3| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            mapping: proj
                .view_mapping(Mat4::from_translation(eye), view.viewport)
                .unwrap()
                .into(),
            ..view
        });
        build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap()
    };

    let mut scene = SceneWorld::default();
    let eye0 = Vec3::new(0.0, 2.0, 0.0);
    let pkt0 = make_pkt(1, eye0);
    let mut target = Default::default();
    scene.capture(&mut target, &world, &pkt0, false, &LodViews::default());
    let cam0 = ViewGeometry::new(pkt0.views()[0].mapping_3d().unwrap()).unwrap();
    let c0 = Cascades::new_with_cache(
        &scene.view(&target),
        (cam0, target.world_origin),
        &super::CascadeProjection::new(cam0, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        config.cascade_resolution,
        &[],
        None,
    )
    .unwrap();
    assert!(c0.frozen[0].is_some());
    assert_eq!(c0.matrices[0].origin, eye0);

    let hint = super::StaticPlanHint {
        resolution: config.cascade_resolution,
        config,
        light_entity: target.lighting(RenderLayers::DEFAULT).sun_entity(),
        light_direction: c0.light_direction,
        filter: c0.filter,
        pcss: c0.pcss,
        visibility: ViewVisibility::default(),
        static_bounds: c0.static_bounds.clone(),
        frozen: c0.frozen,
    };

    // Walk camera forward along its view direction (-Z) strictly inside C0's guard band.
    let eye1 = eye0 + Vec3::new(0.0, 0.0, -0.35);
    let pkt1 = make_pkt(2, eye1);
    let mut target = Default::default();
    scene.capture(&mut target, &world, &pkt1, false, &LodViews::default());
    let cam1 = ViewGeometry::new(pkt1.views()[0].mapping_3d().unwrap()).unwrap();
    let c1 = Cascades::new_with_cache(
        &scene.view(&target),
        (cam1, target.world_origin),
        &super::CascadeProjection::new(cam1, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        config.cascade_resolution,
        &[],
        Some(&hint),
    )
    .unwrap();

    // Verify C0 projection stayed frozen at eye0 (!= eye1).
    assert_eq!(
        c1.matrices[0].origin, eye0,
        "C0 projection must remain frozen at eye0 inside guard band"
    );
    assert_ne!(eye0, eye1);

    // Write ViewData for current camera origin AND an offset origin, and verify receiver depth
    // computed from `shadow_depth_axis` matches current camera & RenderFeature3d identically!
    let feat_axis = cam1
        .depth_axis
        .extend(-cam1.near_center.dot(cam1.depth_axis));
    for data_origin in [eye1, eye1 + Vec3::new(3.0, -1.5, 2.25)] {
        let mut data = super::ViewData::zeroed();
        data.camera_world_origin = data_origin.extend(0.0).to_array();
        c1.write_view(&mut data, cam1);
        let axis = nara_core::Vec4::from_array(data.shadow_depth_axis);

        for sample_world in [
            eye1 + Vec3::new(0.0, 0.0, -1.0),
            eye1 + Vec3::new(0.5, -0.25, -5.0),
            eye1 + Vec3::new(-1.0, 0.75, -14.0),
            eye1 + Vec3::new(0.0, 0.0, -23.5),
        ] {
            let rel = sample_world - data_origin;
            let main_depth = rel.extend(1.0).dot(axis);
            let feat_depth = sample_world.extend(1.0).dot(feat_axis);
            let cam_depth = cam1.distance(sample_world);
            assert!(
                (main_depth - cam_depth).abs() < 1e-4,
                "main shadow_depth_axis drifted from current camera depth: main={main_depth} cam={cam_depth}"
            );
            assert!(
                (main_depth - feat_depth).abs() < 1e-4,
                "main shadow_depth_axis disagreed with RenderFeature3d depth_axis: main={main_depth} feat={feat_depth}"
            );
        }
    }
}

#[test]
fn exempt_camera_cascades_ignore_world_offset_for_snapping_and_cache() {
    let (mut world, image, view) = oblique_cascade_scene();
    world
        .entity_mut(view.camera_entity)
        .insert(nara_scene::spatial::OriginExempt);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut scene = SceneWorld::default();
    let mut sample = |frame, offset| {
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: offset,
            ..Default::default()
        });
        let packet = cascade_frame(image, view, source, frame, Vec3::ZERO);
        let mut target = Default::default();
        scene.capture(&mut target, &world, &packet, false, &LodViews::default());
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        let basis = target.camera_origin(view.id);
        assert_eq!(basis.accumulated_offset, [0.; 3]);
        Cascades::new_with_cache(
            &scene.view(&target),
            (camera, basis),
            &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
            &ViewVisibility::default(),
            CASCADE_RESOLUTION,
            &[],
            None,
        )
        .unwrap()
    };
    let before = sample(1, [0.; 3]);
    let after = sample(2, [8192.375, -251.5, 114.]);
    for (a, b) in before.matrices.into_iter().zip(after.matrices) {
        assert_eq!(a.relative, b.relative);
    }
}
