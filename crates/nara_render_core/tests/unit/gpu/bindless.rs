use super::*;
use crate::gpu::GpuAllocation;
use nara_asset::image::{AnisotropyClamp, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};

fn hash(value: u8) -> ImageContentHash {
    ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![value; 4],
    )
    .unwrap()
    .content_hash()
}
fn view(device: &wgpu::Device) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
        .create_view(&Default::default())
}

#[test]
fn compact_prefix_tracks_allocation_and_mip_changes() {
    let (device, _) = wgpu::Device::noop(&Default::default());
    let fixed = std::array::from_fn(|_| view(&device));
    let mut table = BindlessTextureTable::new(4096, fixed.clone());
    let mut refs = Vec::new();
    table.collect_views(&mut refs);
    assert_eq!(refs, fixed.each_ref());
    let zero = PhysicalImageRevision::ZERO;
    let a = GpuAllocation::default();
    let b = GpuAllocation::default();
    let first = view(&device);
    let second = view(&device);
    for (frame, id, rev, image, expected) in [
        (1, a.id(), zero, &first, 1),
        (2, a.id(), zero, &first, 1),
        (3, a.id(), zero.next(), &second, 2),
        (4, b.id(), zero.next(), &first, 3),
    ] {
        assert_eq!(table.acquire(hash(1), image, Some(id), rev, frame), Some(3));
        assert_eq!(table.revision(), expected);
        let mut refs = vec![&first];
        table.collect_views(&mut refs);
        assert_eq!(refs.len(), 4);
        assert_eq!(refs[3], image);
    }
    assert_eq!(pack_bindless_slot(4095, 15), 0x000f_0fff);
}

#[test]
fn eviction_preserves_current_slots_and_repairs_compacted_indices() {
    let (device, _) = wgpu::Device::noop(&Default::default());
    let mut table = BindlessTextureTable::new(6, std::array::from_fn(|_| view(&device)));
    let v = view(&device);
    let get = |t: &mut BindlessTextureTable, h, f| {
        t.acquire(hash(h), &v, None, PhysicalImageRevision::ZERO, f)
    };
    for i in 0..3 {
        assert_eq!(get(&mut table, i, 1), Some(3 + i as u32));
    }
    assert_eq!(get(&mut table, 3, 1), None);
    assert_eq!(table.revision(), 3);
    assert_eq!(get(&mut table, 0, 2), Some(3));
    assert_eq!(get(&mut table, 3, 2), Some(4));
    assert_eq!(get(&mut table, 2, 2), Some(5));
    assert_eq!(get(&mut table, 1, 2), None);
    assert_eq!(get(&mut table, 2, 3), Some(5));
    table.begin_frame(122, 120);
    assert_eq!(table.active_texture_count(), 6);
    table.begin_frame(123, 120);
    assert_eq!(table.active_texture_count(), 4);
    assert_eq!(get(&mut table, 2, 123), Some(3));
    assert_eq!(table.revision(), 5);
    table.begin_frame(244, 120);
    assert_eq!(table.active_texture_count(), 3);
}

#[test]
fn palette_deduplicates_and_rejects_the_seventeenth_sampler() {
    let (device, _) = wgpu::Device::noop(&Default::default());
    let create = |_| device.create_sampler(&Default::default());
    let mut palette = StaticSamplerPalette::new(16, create);
    for i in 1..=16 {
        let desc = SamplerDescriptor {
            anisotropy_clamp: AnisotropyClamp::new(i).unwrap(),
            ..Default::default()
        };
        assert_eq!(palette.acquire(desc, create), Some(u32::from(i - 1)));
        assert_eq!(
            palette.acquire(desc, |_| unreachable!()),
            Some(u32::from(i - 1))
        );
    }
    assert_eq!(
        palette.acquire(SamplerDescriptor::NEAREST_CLAMP, |_| unreachable!()),
        None
    );
    assert_eq!(palette.revision(), 15);
    assert_eq!(palette.sampler_refs().len(), 16);
}

#[test]
fn sampler_arrays_share_the_stage_element_budget() {
    for (total, expected) in [
        (3, None),
        (4, Some((3, 1))),
        (4096, Some((4080, 16))),
        (8192, Some((4096, 16))),
    ] {
        let caps = crate::gpu::MaterialSubmissionCaps {
            texture_binding_array: true,
            max_texture_binding_array_elements: total,
            max_sampler_binding_array_elements: 16,
            ..Default::default()
        };
        assert_eq!(caps.bindless_material_limits(), expected);
    }
}
