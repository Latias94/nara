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
