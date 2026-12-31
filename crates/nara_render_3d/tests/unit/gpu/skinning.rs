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
