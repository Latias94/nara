use super::InstanceBuffer;

impl InstanceBuffer {
    pub(in crate::gpu) fn resident_size(&self) -> u64 {
        self.resident.as_ref().map_or(0, |(_, buffer)| {
            buffer.draws.size() + buffer.appearances.size()
        })
    }
}

use crate::gpu::{
    lod::LodViews,
    scene::{CapturedScene, SceneWorld},
};
use crate::{Camera, CameraProjection, Gpu3dPass, Mesh3d, MotionVectors3d, geometry};
use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewPipelineId, ViewportRect,
    gpu::{
        GpuContext, GraphPass, PostProcessPass, PostProcessStage, RenderPassContext,
        RenderViewPass, Renderer, WgpuRenderError, begin_color_pass,
    },
    graph::PassId,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

fn targets(world: &mut World) -> (ExtractedViews, [RenderImagePacket; 2]) {
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    let images = [true, false].map(|enabled| {
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let camera = world
            .spawn((Camera::pbr_3d(), MotionVectors3d { enabled }))
            .id();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            CameraProjection::default()
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            Some(Color::BLACK),
        ));
        image
    });
    (views, images)
}

#[test]
fn direct_world_extraction_refreshes_lights_visibility_and_bindless_at_the_same_tick() {
    use nara_render_data_3d::{SoftwareOccluder3d, SoftwareOccluderConfig};
    let mut world = World::new();
    world.insert_resource(SoftwareOccluderConfig::default());
    let (views, images) = targets(&mut world);
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for image in images {
        builder.add_image(image);
    }
    let frame = builder.build().unwrap();
    let packets = frame.packets().iter().collect::<Vec<_>>();
    let mut lods = LodViews::default();
    lods.capture(&world, &packets, true);
    let mut scene = SceneWorld::default();
    let mut target = CapturedScene::default();
    let tick = world.read_change_tick();
    for active in [true, false, true, false] {
        let entity = active.then(|| {
            world
                .spawn((
                    crate::PointLight::default(),
                    SoftwareOccluder3d::quad_occluder(Vec2::ONE),
                    Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
                    crate::StandardMaterial::default(),
                    GlobalTransform::IDENTITY,
                    InheritedVisibility::VISIBLE,
                ))
                .id()
        });
        scene.begin_extraction();
        for &packet in &packets {
            assert_eq!(world.read_change_tick(), tick);
            scene.capture(&mut target, &world, packet, false, &lods);
            assert_eq!(scene.cpu_visibility.is_empty(), !active);
            assert_eq!(
                target.lighting(Default::default()).data().len(),
                usize::from(active)
            );
            scene.plan_bindless(&mut target, Some((64, 8)));
            assert_eq!(target.bindless.stats().admitted, usize::from(active));
        }
        scene.plan_bindless(&mut target, None);
        assert_eq!(
            target.bindless.stats().fallback_unsupported_device,
            usize::from(active)
        );
        scene.plan_bindless(&mut target, Some((64, 8)));
        assert_eq!(target.bindless.stats().admitted, usize::from(active));
        if let Some(entity) = entity {
            world.despawn(entity);
        }
    }
}

struct RejectFirstTarget(RenderTarget);

impl PostProcessPass for RejectFirstTarget {
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        _: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if context.frame.target().logical_id() == self.0 {
            return Err(WgpuRenderError::TargetsBusy);
        }
        drop(begin_color_pass(
            context.encoder,
            context.target.view,
            "shared scene retry",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ));
        Ok(())
    }
}

impl Gpu3dPass {
    // Reuse the native motion replay test's device and its bounded nextest GPU slot.
    pub(in crate::gpu) fn check_shared_scene_upload(gpu: &GpuContext) {
        use crate::{ReflectionCapture3d, ReflectionCaptureMode, ReflectionProbe3d};
        use nara_asset::model::{MeshMorphTarget, MorphDelta3d};
        use nara_scene::spatial::{MorphWeights3d, Transform, propagate_spatial, register_spatial};
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
            .unwrap();
        let mut world = World::new();
        let (views, images) = targets(&mut world);
        let mesh = (*geometry::quad(Vec2::ONE).unwrap())
            .clone()
            .with_morph_targets(
                vec![MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 4])),
                    ..Default::default()
                }],
                vec![0.0],
            )
            .unwrap();
        let mesh = Mesh3d::from_mesh(std::sync::Arc::new(mesh));
        let second_wall = world
            .spawn((
                mesh.clone(),
                crate::StandardMaterial::default(),
                Transform::from_translation(Vec3::new(-0.7, 0., -3.)),
                MorphWeights3d {
                    weights: vec![0.125],
                },
            ))
            .id();
        let wall = world
            .spawn((
                mesh,
                crate::StandardMaterial::default(),
                Transform::from_translation(Vec3::NEG_Z * 3.),
                MorphWeights3d { weights: vec![0.2] },
            ))
            .id();
        let mut settings = ReflectionCapture3d::new(ReflectionCaptureMode::RealtimeAmortized {
            faces_per_frame: 1,
        });
        settings.resolution = 32;
        let (probe, settings) = ReflectionProbe3d::dynamic(Vec3::splat(6.), settings);
        world.spawn((probe, settings, Transform::IDENTITY));
        register_spatial(&mut world);
        let mut spatial = nara_ecs::Schedule::default();
        spatial.add_systems(propagate_spatial);
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut probe_first = false;
        let mut warmed = std::collections::HashSet::new();
        for index in 1..=10 {
            world.get_mut::<MorphWeights3d>(wall).unwrap().weights[0] = index as f32 * 0.04;
            spatial.run(&mut world);
            let mut builder = RenderFrameBuilder::new(generation, index, &views);
            for image in images {
                builder.add_image(image);
            }
            let frame = builder.build().unwrap();
            let output = renderer.render_frame(&world, &frame, &[]).unwrap();
            crate::gpu::readback::wait_for_submission(gpu, output.report.submission.clone());
            let pass = renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap();
            let data = images.map(|image| {
                pass.begin_target(nara_render_core::RenderFrameTarget::Image(image));
                let data = pass.target_captures.active().uploaded.as_ref().unwrap();
                (data.surface_upload_bytes, data.shared_source)
            });
            let [(a, (first, tail, probe)), (b, (second, other_tail, _))] = data;
            probe_first |= probe;
            assert_eq!(first, second);
            if index <= 6 {
                warmed.insert(first);
            } else {
                // Face six publishes the first cubemap. The next frame fills
                // the second camera buffer with the live probe layout.
                if index >= 8 {
                    assert_eq!(pass.pre_skinned_draw_count(), 2);
                    assert!(probe);
                    assert_eq!(
                        output.report.work.created_geometry_bind_group_calls, 0,
                        "frame {index}"
                    );
                }
                assert!(
                    warmed.contains(&first),
                    "allocated a new steady scene buffer"
                );
            }
            assert_eq!((tail, other_tail), (index > 1, false));
            let expected =
                std::mem::size_of_val(pass.scene.instances.materials.surfaces.as_slice()) as u64;
            assert!(expected > 0);
            assert_eq!(a + b, expected);
            let published = views
                .as_slice()
                .iter()
                .map(|view| {
                    pass.view_submission_stats(view.target, view.id)
                        .unwrap()
                        .surface_upload_bytes
                })
                .sum::<u64>();
            assert_eq!(published, expected);
            assert_eq!(a.min(b), 0);
            if index == 10 {
                let owner = pass.target_captures.shared_upload.as_ref().unwrap().owner;
                let (owners, other) = frame
                    .packets()
                    .iter()
                    .partition::<Vec<_>, _>(|packet| packet.target().logical_id() == owner.0);
                // The renderer stamps a private copy of each packet before recording.
                let stamped = |packet: &nara_render_core::RenderFramePacket| {
                    output.report.recorded_packet(packet.target()).unwrap()
                };
                pass.target_captures
                    .discard_shared_if_owner((owner.0, owners[0].presentation_stamp()));
                assert!(pass.target_captures.shared_upload.is_some());
                assert!(pass.gpu.as_ref().unwrap().geometry.copied_current_morph());
                pass.finish_unpresented_target(stamped(other[0]), false);
                assert!(!pass.gpu.as_ref().unwrap().geometry.copied_current_morph());
                assert!(pass.target_captures.shared_upload.is_some());
                pass.finish_unpresented_target(stamped(owners[0]), false);
                assert!(pass.target_captures.shared_upload.is_none());
            }
        }
        assert!(probe_first, "probe must exercise first-upload attribution");
        // Drop the encoder that recorded the shared upload, then submit its sibling alone.
        renderer
            .passes_mut()
            .register_post_process(
                PassId("test.reject_shared_owner"),
                PostProcessStage::AfterToneMapping,
                RejectFirstTarget(RenderTarget::Image(images[0].image())),
            )
            .unwrap();
        let weights = [(wall, 0.875_f32), (second_wall, 0.625_f32)];
        for (entity, weight) in weights {
            world.get_mut::<MorphWeights3d>(entity).unwrap().weights[0] = weight;
        }
        spatial.run(&mut world);
        let mut builder = RenderFrameBuilder::new(generation, 11, &views);
        for image in images {
            builder.add_image(image);
        }
        let output = renderer
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        crate::gpu::readback::wait_for_submission(gpu, output.report.submission.clone());
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].0, images[1]);
        let survivor = nara_render_core::RenderFrameTarget::Image(output.images[0].0);
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap();
        pass.begin_target(survivor);
        assert!(pass.gpu.as_ref().unwrap().geometry.copied_current_morph());
        let shared = pass.target_captures.shared_upload.as_ref().unwrap();
        assert_eq!(
            shared.owner,
            (
                survivor.logical_id(),
                output
                    .report
                    .recorded_packet(survivor)
                    .unwrap()
                    .presentation_stamp()
            )
        );
        let data = pass.target_captures.active().uploaded.as_ref().unwrap();
        assert_eq!(data.shared_source.0, shared.residency);
        assert_eq!(
            data.surface_upload_bytes,
            std::mem::size_of_val(pass.scene.instances.materials.surfaces.as_slice()) as u64
        );
        assert!(data.surface_upload_bytes > 0);
        // Copy the exact words addressed by the surviving draws, including the
        // mesh prefix. Reading the CPU upload would miss a discarded encoder.
        let arena = pass.gpu.as_ref().unwrap().geometry.morph_buffer();
        let staging = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("morph weights after target rollback"),
            size: 8,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        for (i, (entity, _)) in weights.iter().enumerate() {
            let table = &pass.scene.instances;
            let slot = table
                .draws
                .iter()
                .position(|draw| draw.entity == *entity)
                .unwrap();
            let [_, offset, count, _] = table.data[slot].morph;
            assert_eq!(count, 1);
            encoder.copy_buffer_to_buffer(arena, u64::from(offset) * 4, &staging, i as u64 * 4, 4);
        }
        let submission = gpu.queue().submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        staging
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
        crate::gpu::readback::wait_for_submission(gpu, submission);
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert_eq!(
            &*staging.slice(..).get_mapped_range().unwrap(),
            bytemuck::bytes_of(&weights.map(|(_, weight)| weight))
        );
        staging.unmap();
        drop(output);

        // The discarded encoder pins its upload pages until submission. Exercise
        // both page orders across a full cube, then check another complete cycle.
        for index in 12..=28 {
            world.get_mut::<MorphWeights3d>(wall).unwrap().weights[0] = index as f32 / 32.;
            spatial.run(&mut world);
            let mut builder = RenderFrameBuilder::new(generation, index, &views);
            for image in images {
                builder.add_image(image);
            }
            let output = renderer
                .render_frame(&world, &builder.build().unwrap(), &[])
                .unwrap();
            crate::gpu::readback::wait_for_submission(gpu, output.report.submission.clone());
            assert_eq!(output.images.len(), 1);
            assert_eq!(output.images[0].0, images[1]);
            if index >= 23 {
                assert_eq!(
                    output.report.work.created_geometry_bind_group_calls, 0,
                    "retry frame {index}"
                );
            }
        }
        renderer.check_errors().unwrap();
    }
}
