use super::*;

#[test]
fn motion_history_obeys_the_matrix_aligned_binding_limit() {
    const LIMIT: u64 = 128 << 20;
    let stride = size_of::<super::super::instances::DrawAppearance>() as u64;
    for slots in 1..=2 {
        assert_eq!(
            history_size(LIMIT - 64, stride * slots, LIMIT).unwrap(),
            LIMIT
        );
    }
    for (joints, slots) in [(LIMIT, 1), (LIMIT - 64, 3), (u64::MAX, 1)] {
        assert!(matches!(
            history_size(joints, stride * slots, LIMIT),
            Err(WgpuRenderError::Capacity("3D motion history"))
        ));
    }
}

#[test]
fn static_previous_poses_write_zero_bytes_and_one_move_writes_one_pose() {
    let resident =
        vec![DrawData::from_transform(nara_core::Affine3A::IDENTITY, Vec3::ZERO).unwrap(); 4700];
    let mut next = resident.clone();
    let upload = |data: &[DrawData]| {
        let dirty = pose_changes(&resident, data, None)
            .pop()
            .unwrap_or_default();
        (dirty.start, std::mem::size_of_val(&data[dirty]))
    };
    assert_eq!(upload(&next).1, 0);
    assert_eq!(upload(&next[..4000]).1, 0);
    next[1500] =
        DrawData::from_transform(nara_core::Affine3A::from_translation(Vec3::X), Vec3::ZERO)
            .unwrap();
    assert_eq!(upload(&next), (1500, size_of::<DrawData>()));
    assert_eq!(pose_changes(&next, &next, None).len(), 0);
    next[42].skin_offset = INVALID_POSE;
    assert_eq!(pose_changes(&resident, &next, None), [42..43, 1500..1501]);
    assert_eq!(
        pose_changes(&[], &next, None).as_slice(),
        std::slice::from_ref(&(0..4700))
    );
}

#[test]
fn motion_50000_slots_bound_write_count_and_preserve_reorders() {
    const STRIDE: usize = size_of::<DrawData>();
    let mut mirror = PoseMirror::default();
    let mut data = vec![DrawData::zeroed(); 50_000];
    let mut revisions: Vec<_> = (1..=50_000).collect();
    let mut gpu = vec![0xff; 50_000 * STRIDE];
    let mut upload = |data: &[DrawData], hints: &[u64], bytes, calls| {
        let mut writes = Vec::new();
        mirror
            .update(data, hints, |offset, chunk| {
                let start = offset as usize;
                writes.push((start, chunk.len()));
                gpu[start..start + chunk.len()].copy_from_slice(chunk);
            })
            .unwrap();
        assert_eq!(
            mirror.stats,
            PoseUploadStats {
                uploaded_bytes: bytes,
                write_calls: calls
            }
        );
        assert_eq!(writes.len(), calls);
        assert!(gpu[..std::mem::size_of_val(data)] == *bytemuck::cast_slice::<_, u8>(data));
        writes
    };
    upload(&data, &revisions, 50_000 * STRIDE, 1);
    upload(&data, &revisions, 0, 0);
    for i in [0, 49_999] {
        data[i].skin_offset = 1;
        revisions[i] += 50_000;
    }
    assert_eq!(
        upload(&data, &revisions, 2 * STRIDE, 2),
        [(0, STRIDE), (49_999 * STRIDE, STRIDE)]
    );
    for i in [0, 1] {
        data[i].skin_offset = 2;
        revisions[i] += 100_000;
    }
    assert_eq!(upload(&data, &revisions, 2 * STRIDE, 1), [(0, 2 * STRIDE)]);
    data.swap(0, 49_999);
    revisions.swap(0, 49_999);
    upload(&data, &revisions, 2 * STRIDE, 2);
    upload(&data[..40_000], &revisions[..40_000], 0, 0);
    upload(&data, &revisions, 10_000 * STRIDE, 1);
    for i in (0..170).step_by(10) {
        data[i].skin_offset = INVALID_POSE;
        revisions[i] = 0;
    }
    upload(&data, &revisions, 50_000 * STRIDE, 1);
}

#[cfg(not(target_family = "wasm"))]
mod gpu_native {
    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn motion_gpu_replay_matches_submitted_slots_after_removal_and_camera_cut() {
        use crate::{CameraCut3d, CameraProjection, Gpu3dPass, Mesh3d, MotionVectors3d, geometry};
        use nara_ecs::{Schedule, World};
        use nara_render_core::{
            Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
            RenderImagePacket, RenderTarget, ViewPipelineId, ViewportRect,
            build_image_render_frame_packet,
            gpu::{GpuContext, RenderInput, Renderer},
        };
        use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        Gpu3dPass::check_shared_scene_upload(&gpu);
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
            .unwrap();
        let mut world = World::new();
        let camera = world
            .spawn((crate::Camera::pbr_3d(), MotionVectors3d::default()))
            .id();
        let extent = Extent2d::new(64, 64).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let target = RenderTarget::Image(image.image());
        let projection = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.,
            near: 0.1,
            far: 16.,
        };
        let id = RenderViewId::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            id,
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            target,
            viewport,
            projection.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
            0,
            Some(nara_core::Color::BLACK),
        ));
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        #[cfg(feature = "shader-reflect")]
        {
            use crate::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, ShaderMaterial3d};
            let mut batch_world = World::new();
            let camera = batch_world
                .spawn((crate::Camera::pbr_3d(), MotionVectors3d::default()))
                .id();
            let mut batch_views = ExtractedViews::default();
            batch_views.push(ExtractedView {
                camera_entity: camera,
                ..views.as_slice()[0]
            });
            let wind = batch_world.spawn(nara_scene::WorldWind3d::default()).id();
            let record = MultiMesh3dInstance {
                transform: nara_core::Affine3A::from_translation(Vec3::NEG_Z * 3.),
                ..Default::default()
            };
            let multi = MultiMesh3d::from_mesh(
                geometry::quad(nara_core::Vec2::splat(0.03)).unwrap(),
                MultiMesh3dInstances::new(vec![record; 2_000]).unwrap(),
            )
            .with_displacement_margin(0.5);
            let shader = ShaderMaterial3d::from_wgsl(r"
            fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
                return VertexDisplacement(vec3f(input.wind_direction_speed.z * 0.01, 0., 0.), input.world_normal, input.world_tangent);
            }").unwrap();
            batch_world
                .insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::CpuDirect));
            let host = batch_world.spawn((multi, shader, Transform::IDENTITY)).id();
            register_spatial(&mut batch_world);
            let mut spatial = Schedule::default();
            spatial.add_systems(propagate_spatial);
            let mut batch_renderer = Renderer::new(gpu.clone());
            batch_renderer
                .passes_mut()
                .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
                .unwrap();
            for frame in 1..=12 {
                batch_world
                    .get_mut::<nara_scene::WorldWind3d>(wind)
                    .unwrap()
                    .speed = frame as f32;
                if frame == 7 {
                    let mut changed = record;
                    changed.transform.translation.y += 0.25;
                    batch_world
                        .get_mut::<MultiMesh3d>(host)
                        .unwrap()
                        .instances
                        .set_range(1999, &[changed])
                        .unwrap();
                }
                spatial.run(&mut batch_world);
                let packet =
                    build_image_render_frame_packet(generation, frame, &batch_views, image)
                        .unwrap()
                        .unwrap();
                let input = RenderInput::capture(&batch_world, packet);
                let (_image, report) = batch_renderer
                    .render_to_image(&batch_world, &input)
                    .unwrap();
                crate::gpu::readback::wait_for_submission(&gpu, report.submission);
                batch_renderer.poll_gpu().unwrap();
                let pass = batch_renderer
                    .passes_mut()
                    .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                    .unwrap();
                let snapshot = pass.motion.history.submitted(id).unwrap();
                assert_eq!(snapshot.poses.len(), 2_000);
                assert_eq!(snapshot.globals.wind[2], frame as f32);
                assert!(snapshot.displacement.is_some());
                if matches!(frame, 5 | 6 | 11 | 12) {
                    assert!(
                        pass.motion.displaced_run_reuses > 0,
                        "no displaced reuse at {frame}"
                    );
                    assert_eq!(pass.motion.pose_upload_bytes, 0);
                } else if frame == 7 {
                    assert_eq!(pass.motion.displaced_run_reuses, 0);
                } else if frame == 8 {
                    assert_eq!(pass.motion.pose_upload_bytes, size_of::<DrawData>());
                }
            }
            batch_renderer.check_errors().unwrap();
        }
        // Keep every slot in the motion set, with equal depth and a single opaque batch.
        world.insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::CpuDirect));
        let mesh = Mesh3d::from_mesh(geometry::quad(nara_core::Vec2::splat(0.03)).unwrap());
        world.spawn_batch(
            (0..50_000).map(|_| (mesh.clone(), Transform::from_translation(Vec3::NEG_Z * 3.))),
        );
        let mut slots = Vec::new();
        register_spatial(&mut world);
        let mut spatial = Schedule::default();
        spatial.add_systems(propagate_spatial);
        let mut expected = HashMap::new();
        for frame in 1..=9 {
            match frame {
                3 | 4 => {
                    for i in [0, if frame == 3 { 49_999 } else { 1 }] {
                        world.get_mut::<Transform>(slots[i]).unwrap().translation.y += 0.5;
                    }
                }
                6 => {
                    world.despawn(slots[0]);
                }
                7 => {
                    world.entity_mut(camera).insert(CameraCut3d::default());
                }
                _ => {}
            }
            spatial.run(&mut world);
            let packet = build_image_render_frame_packet(generation, frame, &views, image)
                .unwrap()
                .unwrap();
            let input = RenderInput::capture(&world, packet);
            let (_image, report) = renderer.render_to_image(&world, &input).unwrap();
            crate::gpu::readback::wait_for_submission(&gpu, report.submission);
            renderer.poll_gpu().unwrap();
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap();
            let snapshot = pass.motion.history.submitted(id).unwrap();
            assert_eq!(
                snapshot.poses.len(),
                if frame < 6 { 50_000 } else { 49_999 }
            );
            slots = snapshot.poses.iter().map(|p| p.key.0).collect();
            if frame != 1 && frame != 7 {
                let buffer = &pass.gpu.as_ref().unwrap().motion.poses[&(target, id)];
                let reference: Vec<DrawData> =
                    snapshot.poses.iter().map(|p| expected[&p.key]).collect();
                let bytes = bytemuck::cast_slice::<_, u8>(&reference);
                let size = bytes.len() as u64;
                let staging = gpu.device().create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut encoder = gpu.device().create_command_encoder(&Default::default());
                encoder.copy_buffer_to_buffer(
                    buffer.buffer.as_ref().unwrap().buffer().unwrap(),
                    0,
                    &staging,
                    0,
                    size,
                );
                let submission = gpu.queue().submit([encoder.finish()]);
                staging
                    .slice(..)
                    .map_async(wgpu::MapMode::Read, |r| r.unwrap());
                crate::gpu::readback::wait_for_submission(&gpu, submission);
                assert!(
                    &*staging.slice(..).get_mapped_range().unwrap() == bytes,
                    "replay mismatch at frame {frame}"
                );
                eprintln!(
                    "frame {frame}, {} slots, {:?}",
                    slots.len(),
                    buffer.mirror.stats
                );
                if matches!(frame, 3 | 9) {
                    assert_eq!(buffer.mirror.stats, PoseUploadStats::default());
                }
                if matches!(frame, 4 | 5) {
                    assert_eq!(buffer.mirror.stats.uploaded_bytes, 448);
                    assert_eq!(
                        buffer.mirror.stats.write_calls,
                        if frame == 4 { 2 } else { 1 }
                    );
                }
            } else {
                assert!(pass.motion.previous_poses.is_empty());
            }
            expected = snapshot
                .poses
                .iter()
                .map(|p| {
                    let mut data = p.data;
                    data.morph[3] = p.draw_index;
                    (p.key, data)
                })
                .collect();
        }
        renderer.check_errors().unwrap();
    }
}
