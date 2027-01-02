use super::*;
use nara_render_core::{
    RenderFrameSourceGeneration, RenderPresentationStamp, RenderTarget, gpu::DeviceLifecycle,
};

#[test]
fn rejected_target_rolls_back_only_its_own_deformation_recording() {
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let owner = (RenderTarget::PrimaryWindow, stamp);
    let mut runtime = PreSkinRuntime {
        owner: Some(owner),
        recorded: Some(1),
        dispatches: 1,
        history_matches: true,
        ..Default::default()
    };
    runtime.allocations.insert(
        1,
        DeformedAllocation {
            current: 0..64,
            previous: None,
        },
    );
    assert!(!runtime.discard_target((
        owner.0,
        RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        }
    )));
    assert!(runtime.has_streams(&[1]));
    assert!(runtime.discard_target(owner));
    assert!(!runtime.has_streams(&[1]));
    assert_eq!(
        (runtime.owner, runtime.recorded, runtime.dispatches),
        (None, None, 0)
    );
    assert!(!runtime.history_matches);
    runtime.owner = Some(owner);
    runtime.recorded = Some(2);
    assert!(runtime.discard_pending());
    assert_eq!(runtime.recorded, None);
    runtime.owner = Some(owner);
    runtime.recorded = Some(3);
    runtime.submit_target(owner);
    assert!(!runtime.discard_pending());
    assert_eq!(runtime.recorded, Some(3));
}

#[test]
fn shared_mesh_survives_until_its_final_deformation_owner_releases() {
    let mesh = MeshKey(crate::geometry::quad(nara_core::Vec2::ONE).unwrap());
    let key = DeformationKey {
        mesh: mesh.clone(),
        lod: 0,
        palette_owner: 1,
        palette_generation: 0,
        palette_slot: 0,
        morph_signature: 0,
        output_layout: 0,
        winding: 0,
    };
    let other = DeformationKey {
        palette_owner: 2,
        ..key.clone()
    };
    let pending = DeformationKey {
        palette_owner: 3,
        ..key.clone()
    };
    let epoch = DeviceLifecycle::default().begin_request().unwrap();
    let mut pass = PreSkinPass {
        shader: (),
        pool: DeformedVertexPool::new(epoch, 4096, &wgpu::Limits::default()).unwrap(),
        sources: HashMap::from([(
            mesh.clone(),
            Source {
                owners: HashSet::from([key.clone(), other.clone()]),
                pending_owners: HashSet::from([pending]),
                rest: (),
                morph: (),
            },
        )]),
    };
    pass.discard();
    assert!(pass.sources[&mesh].pending_owners.is_empty());
    pass.release(&key).unwrap();
    pass.release(&key).unwrap();
    assert!(pass.sources[&mesh].owners.contains(&other));
    pass.release(&other).unwrap();
    assert!(pass.sources.is_empty());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn rollback_dirties_baked_instances_and_retracts_unsubmitted_motion() {
    use bytemuck::Zeroable;
    use nara_render_core::gpu::RenderViewPass;
    let gpu = crate::gpu::gpu_driven::noop_gpu(None);
    let frame = crate::gpu::tests::feature_frame(&mut nara_ecs::World::new());
    let mut renderer = Gpu3dPass::default();
    renderer.device_data(&gpu).unwrap();
    renderer
        .scene
        .instances
        .data
        .push(crate::gpu::instances::DrawData::zeroed());
    renderer.motion.history.submitted_frame = Some(1);
    for abort in [false, true] {
        let data = renderer.gpu.as_mut().unwrap();
        let table = &mut renderer.scene.instances;
        data.pre_skin.owner = Some((frame.logical_target(), frame.presentation_stamp()));
        data.pre_skin.recorded = Some(2);
        data.instances.set_baked(table, [0].into());
        assert!(table.dirty.remove(&0));
        renderer.motion.history.recording = Some(2);
        if abort {
            renderer.abort_frame();
        } else {
            renderer.finish_unpresented_target(&frame, false);
        }
        assert!(renderer.scene.instances.dirty.remove(&0));
        assert_eq!(renderer.gpu.as_ref().unwrap().pre_skin.recorded, None);
        renderer.finish_frame_extraction(true);
        assert_eq!(renderer.motion.history.submitted_frame, Some(1));
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn pre_skin_runtime_caches_bind_groups_and_invalidates_on_epoch_change() {
    use nara_asset::{
        AssetSlot,
        model::{MeshAsset, MeshAttributes, VertexSkin},
    };
    use nara_core::{Mat4, Vec3};
    use nara_ecs::World;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        gpu::{GpuFrameResources, RenderTargetView, WgpuNativeWorkStats},
    };
    use nara_render_data_3d::{Mesh3d, SkinnedMesh};
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

    let gpu1 = crate::gpu::gpu_driven::noop_gpu(None);
    let gpu2 = crate::gpu::gpu_driven::noop_gpu(None);
    assert_ne!(gpu1.epoch(), gpu2.epoch());

    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0],
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let mut world = World::new();
    world.spawn((
        Mesh3d(AssetSlot::inline(Arc::new(mesh))),
        SkinnedMesh::new(vec![Mat4::IDENTITY]).unwrap(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let mut table = InstanceTable::default();
    table.sync(&world, &crate::gpu::lod::LodViews::default());
    assert!(table.has_deformed_meshes());

    let mut runtime = PreSkinRuntime::default();
    let extent = Extent2d::new(8, 8).unwrap();
    let empty_views = ExtractedViews::default();
    let mut builder = nara_render_core::RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &empty_views,
    );
    builder.add_image(
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
    );
    let packet = builder.build().unwrap().packets()[0].clone();

    let run_frame = |gpu: &GpuContext,
                     resources: &mut GpuFrameResources,
                     runtime: &mut PreSkinRuntime,
                     frame: u64| {
        resources.begin_frame(gpu.epoch());
        runtime.begin_frame();
        let tex = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("skin_cache_target"),
            size: wgpu::Extent3d {
                width: 8,
                height: 8,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = tex.create_view(&Default::default());
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        let mut work = WgpuNativeWorkStats::default();
        let mut ctx = RenderPassContext::new(
            gpu,
            &mut encoder,
            RenderTargetView {
                view: &view,
                extent,
                format: wgpu::TextureFormat::Rgba8Unorm,
            },
            &packet,
            &mut work,
            resources,
        );
        runtime.record(&mut ctx, &table, frame, true).unwrap();
        gpu.queue().submit([encoder.finish()]);
        if let Some(pass) = &mut runtime.pass {
            pass.pool
                .commit_frame(SubmissionTicket {
                    epoch: gpu.epoch(),
                    serial: frame,
                })
                .unwrap();
            pass.pool.retire_completed(frame);
        }
    };

    let mut res1 = GpuFrameResources::new(&gpu1);
    run_frame(&gpu1, &mut res1, &mut runtime, 1);
    assert_eq!(runtime.dispatches, 1);
    let epoch1 = runtime.bindings.as_ref().unwrap().epoch;
    assert_eq!(epoch1, gpu1.epoch());
    let output_id1 = runtime.bindings.as_ref().unwrap().output_allocation.id();

    run_frame(&gpu1, &mut res1, &mut runtime, 2);
    assert_eq!(runtime.dispatches, 1);
    assert_eq!(
        runtime.bindings.as_ref().unwrap().output_allocation.id(),
        output_id1,
        "steady-state frames must reuse the cached PreSkinRuntime bindings"
    );

    // Switching device epoch invalidates cached bindings and rebuilds for the new device.
    let mut res2 = GpuFrameResources::new(&gpu2);
    run_frame(&gpu2, &mut res2, &mut runtime, 3);
    assert_eq!(runtime.dispatches, 1);
    assert_eq!(runtime.bindings.as_ref().unwrap().epoch, gpu2.epoch());
    assert_ne!(
        runtime.bindings.as_ref().unwrap().output_allocation.id(),
        output_id1
    );
}
