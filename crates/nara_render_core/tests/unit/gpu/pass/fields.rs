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
fn over_64_new_fields_exceed_capacity() {
    assert!(matches!(
        SubmissionFields::default()
            .reserve_updates((0..65).map(|index| (key(index), descriptor(1)))),
        Err(WgpuRenderError::Capacity(_))
    ));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn simultaneous_resize_accounts_for_resident_and_replacement_pairs() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let mut fields = SubmissionFields::default();
    let mut work = WgpuNativeWorkStats::default();
    for index in 0..33 {
        fields
            .prepare(&gpu, &mut work, key(index), descriptor(1))
            .unwrap();
        let field = fields.fields.get_mut(&key(index)).unwrap();
        field.resident = field.replacement.take();
    }
    let resize = || (0..33).map(|index| (key(index), descriptor(2)));
    assert!(matches!(
        fields.reserve_updates(resize()),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(fields.active_textures(), 66);
    fields.reserve_updates(resize().take(31)).unwrap();
    let held = fields.committed(key(32)).unwrap().lease.clone();
    assert!(fields.retire(key(32)));
    assert!(matches!(
        fields.reserve_updates(resize().take(32)),
        Err(WgpuRenderError::TargetsBusy)
    ));
    drop(held);
    fields.reserve_updates(resize().take(32)).unwrap();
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
