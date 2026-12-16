use super::*;

fn descriptor(width: u32) -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(
        crate::Extent2d::new(width, 1).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    )
}

fn key(index: usize) -> GraphResourceKey {
    GraphResourceKey::new("test.fields", "field").indexed(index)
}

#[test]
fn fields_reject_only_above_the_safety_ceiling() {
    SubmissionFields::default()
        .reserve_updates((0..512).map(|index| (key(index), descriptor(1))))
        .unwrap();
    assert!(matches!(
        SubmissionFields::default()
            .reserve_updates((0..513).map(|index| (key(index), descriptor(1)))),
        Err(WgpuRenderError::Capacity(_))
    ));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn simultaneous_resize_accounts_for_resident_and_replacement_pairs() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let mut fields = SubmissionFields::default();
    let mut work = WgpuNativeWorkStats::default();
    for index in 0..257 {
        fields
            .prepare(&gpu, &mut work, key(index), descriptor(1))
            .unwrap();
        let field = fields.fields.get_mut(&key(index)).unwrap();
        field.resident = field.replacement.take();
    }
    let resize = || (0..257).map(|index| (key(index), descriptor(2)));
    assert!(matches!(
        fields.reserve_updates(resize()),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(fields.active_textures(), 514);
    fields.reserve_updates(resize().take(255)).unwrap();
    let held = fields.committed(key(256)).unwrap().lease.clone();
    assert!(fields.retire(key(256)));
    assert!(matches!(
        fields.reserve_updates(resize().take(256)),
        Err(WgpuRenderError::TargetsBusy)
    ));
    drop(held);
    fields.reserve_updates(resize().take(256)).unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn back_to_back_writes_pipeline_across_in_flight_submissions_and_invalidate_on_failure() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let mut fields = SubmissionFields::default();
    let mut work = WgpuNativeWorkStats::default();
    let world = nara_ecs::World::new();
    let field = key(0);
    let desc = descriptor(1);

    fields.begin(world.id(), gpu.epoch());
    fields.prepare(&gpu, &mut work, field, desc).unwrap();
    fields.publish_write(field, &[1]).unwrap();
    let first = {
        let owner = gpu.owner().unwrap();
        gpu.submit_owned(&owner, [], Vec::new()).unwrap().0
    };
    fields.finish(Some(&first));
    assert_eq!(fields.committed(field).unwrap().generation, 1);

    // A second write submitted before the first completes pipelines onto the alternate slot
    // instead of serializing the CPU and GPU with TargetsBusy.
    fields
        .check_updates(
            world.id(),
            gpu.epoch(),
            |k| k == field,
            std::iter::once((field, desc)),
            std::iter::empty(),
        )
        .unwrap();
    fields.prepare(&gpu, &mut work, field, desc).unwrap();
    fields.publish_write(field, &[2]).unwrap();
    assert_eq!(fields.output(field, true).unwrap().generation, 2);
    assert_eq!(fields.committed(field).unwrap().generation, 1);
    let second = {
        let owner = gpu.owner().unwrap();
        gpu.submit_owned(&owner, [], Vec::new()).unwrap().0
    };
    fields.finish(Some(&second));
    assert_eq!(fields.committed(field).unwrap().generation, 2);
    assert_eq!(fields.active_textures(), 2);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fields_reuse_96_pairs_then_release_on_scope_change() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let mut fields = SubmissionFields::default();
    let mut work = WgpuNativeWorkStats::default();
    let world = nara_ecs::World::new();
    let updates = || (0..96).map(|i| (key(i), descriptor(2)));
    for generation in 1..=3 {
        fields
            .check_updates(
                world.id(),
                gpu.epoch(),
                |_| true,
                updates(),
                std::iter::empty(),
            )
            .unwrap();
        fields.begin(world.id(), gpu.epoch());
        fields.reserve_updates(updates()).unwrap();
        for (key, desc) in updates() {
            fields.prepare(&gpu, &mut work, key, desc).unwrap();
            fields.publish_write(key, &[1]).unwrap();
            assert_eq!(fields.output(key, true).unwrap().generation, generation);
        }
        let ticket = gpu
            .submit_owned(&gpu.owner().unwrap(), [], Vec::new())
            .unwrap()
            .0;
        fields.finish(Some(&ticket));
        assert_eq!(fields.active_textures(), 192);
        assert_eq!(work.created_texture_calls, 192);
    }
    for i in 0..48 {
        assert!(fields.retire(key(i)));
    }
    assert_eq!(fields.active_textures(), 96);
    fields.begin(nara_ecs::World::new().id(), gpu.epoch());
    assert_eq!(fields.active_textures(), 0);
    assert_eq!(fields.textures.stats().idle, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn fields_cannot_prune_a_published_read_only_lease_before_completion() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let world = nara_ecs::World::new();
    let mut fields = SubmissionFields::default();
    fields.textures.set_max_active(Some(2));
    fields.begin(world.id(), gpu.epoch());
    let old = key(0).scoped(1.try_into().unwrap());
    let new = key(1).scoped(2.try_into().unwrap());
    let mut work = WgpuNativeWorkStats::default();
    fields.prepare(&gpu, &mut work, old, descriptor(2)).unwrap();
    fields.publish_write(old, &[1]).unwrap();
    let ticket = gpu
        .submit_owned(&gpu.owner().unwrap(), [], Vec::new())
        .unwrap()
        .0;
    fields.finish(Some(&ticket));
    crate::prepare_tests::gpu::wait_for_submission(
        &gpu,
        &ticket,
        std::time::Duration::from_secs(5),
    );
    fields.settle();
    assert!(fields.fields[&old].in_flight.is_empty());
    let mut retained = Vec::new();
    fields.retain(old, false, &mut retained);
    assert_eq!(retained.len(), 1);
    let check = |fields: &mut SubmissionFields| {
        fields.check_updates(
            world.id(),
            gpu.epoch(),
            |k| k == new,
            std::iter::once((new, descriptor(2))),
            std::iter::empty(),
        )
    };
    assert!(matches!(
        check(&mut fields),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(fields.committed(old).unwrap().generation, 1);
    drop(retained);
    check(&mut fields).unwrap();
    fields.prune_scopes(|k| k == new);
    fields.prepare(&gpu, &mut work, new, descriptor(2)).unwrap();
    assert_eq!(fields.active_textures(), 2);
}
