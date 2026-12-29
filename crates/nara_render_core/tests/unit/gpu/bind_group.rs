use super::*;
use crate::gpu::{GpuAllocation, ResidencyBindGroupCache};

#[test]
fn borrowed_bindings_distinguish_every_resource_component_and_survive_pressure() {
    use BindGroupResource as R;
    let mut cache = ResidencyBindGroupCache::new(1, 2);
    let allocation = GpuAllocation::default();
    let entries = [
        (
            0,
            R::Buffer {
                buffer: 1,
                offset: 0,
                size: wgpu::BufferSize::new(16),
            },
        ),
        (
            1,
            R::TextureView {
                view: 2,
                revision: PhysicalImageRevision::ZERO,
            },
        ),
        (2, R::Sampler(3)),
    ];
    let mut count = 0;
    for change in 0..=7 {
        let mut key = entries.clone();
        let mut layout = 1;
        match change {
            0 => layout += 1,
            1 => key[0].0 += 1,
            2..=4 => {
                if let R::Buffer {
                    buffer,
                    offset,
                    size,
                } = &mut key[0].1
                {
                    match change {
                        2 => *buffer += 1,
                        3 => *offset += 4,
                        _ => *size = None,
                    }
                }
            }
            5..=6 => {
                if let R::TextureView { view, revision } = &mut key[1].1 {
                    if change == 5 {
                        *view += 1;
                    } else {
                        *revision = revision.next();
                    }
                }
            }
            _ => key[2].1 = R::Sampler(4),
        }
        for (layout, key) in [(layout, &key), (1, &entries)] {
            let ids = [Some(allocation.id())];
            let serial = cache.get_or_create_borrowed(&layout, key, ids, || {
                count += 1;
                count
            });
            assert_eq!(
                cache.get_or_create_borrowed(&layout, key, ids, || 0),
                serial
            );
            assert_eq!(cache.len(), 1);
        }
    }
    assert_eq!(count, 16);
    drop(allocation);
    cache.begin_frame();
    assert!(cache.is_empty());
    let mut disabled = ResidencyBindGroupCache::new(0, 1);
    assert_eq!(disabled.get_or_create_borrowed(&1, &entries, [], || 7), 7);
    assert!(disabled.is_empty());
}

#[test]
fn layout_entries_match_explicit_descriptors() {
    use LayoutEntries as L;
    let d = TextureViewDimension::D2;
    let format = wgpu::TextureFormat::R32Float;
    let access = wgpu::StorageTextureAccess::WriteOnly;
    let visibility = ShaderStages::FRAGMENT;
    let actual = LayoutEntries(visibility).sequential([
        L::uniform::<[u32; 4]>(true),
        L::storage::<u32>(true, false),
        L::sampled(TextureSampleType::Uint, d, false),
        L::depth(d, true),
        L::storage_texture(access, format, d),
        L::FILTERING,
        L::NON_FILTERING,
        L::COMPARISON,
    ]);
    let expected = [
        BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: true,
            min_binding_size: wgpu::BufferSize::new(16),
        },
        BindingType::Buffer {
            ty: BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(4),
        },
        BindingType::Texture {
            sample_type: TextureSampleType::Uint,
            view_dimension: d,
            multisampled: false,
        },
        BindingType::Texture {
            sample_type: TextureSampleType::Depth,
            view_dimension: d,
            multisampled: true,
        },
        BindingType::StorageTexture {
            access,
            format,
            view_dimension: d,
        },
        BindingType::Sampler(SamplerBindingType::Filtering),
        BindingType::Sampler(SamplerBindingType::NonFiltering),
        BindingType::Sampler(SamplerBindingType::Comparison),
    ];
    for (i, ty) in expected.into_iter().enumerate() {
        assert_eq!(
            actual[i],
            BindGroupLayoutEntry {
                binding: i as u32,
                visibility,
                ty,
                count: None
            }
        );
    }
}
