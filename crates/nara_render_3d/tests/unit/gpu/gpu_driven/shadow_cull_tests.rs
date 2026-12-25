use super::*;
use nara_pbr_shader::binding_budget::assert_webgpu_core_counts;

#[test]
fn webgpu_core_shadow_cull_shader_validates() {
    use naga::{AddressSpace, ShaderStage, valid};
    let source = PBR_SHADOW_CULL();
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::empty())
        .validate(&module)
        .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    assert_eq!(module.entry_points.len(), 3);
    for entry in &module.entry_points {
        assert_eq!(entry.stage, ShaderStage::Compute);
        assert!(entry.workgroup_size.into_iter().product::<u32>() <= 256);
    }

    // The three kernels share one fixed layout. Check the entire layout even
    // when individual kernels use a subset of the buffers.
    let mut counts = [0; 5];
    for (_, var) in module.global_variables.iter() {
        assert_ne!(var.space, AddressSpace::WorkGroup);
        let Some(binding) = &var.binding else {
            continue;
        };
        assert_eq!(binding.group, 0);
        assert!(!matches!(
            module.types[var.ty].inner,
            naga::TypeInner::BindingArray { .. }
        ));
        match (binding.binding, var.space) {
            (0, AddressSpace::Uniform) => counts[4] += 1,
            (1..=6, AddressSpace::Storage { .. }) => counts[2] += 1,
            _ => panic!("unexpected shadow resource {binding:?}"),
        }
    }
    assert_eq!(counts, [0, 0, 6, 0, 1]);
    assert_webgpu_core_counts("PBR shadow cull", counts);
}

#[test]
fn sparse_shadow_uploads_match_full_replacement_through_resize_and_reset() {
    fn upload(
        cache: &mut UploadCache,
        gpu: &mut Vec<u8>,
        rows: &[ShadowInstanceBounds],
    ) -> Vec<(u64, usize)> {
        let bytes: &[u8] = bytemuck::cast_slice(rows);
        gpu.resize(bytes.len(), 0xcd);
        let mut writes = Vec::new();
        cache.write_rows(rows, |offset, data| {
            assert_eq!(offset % wgpu::COPY_BUFFER_ALIGNMENT, 0);
            assert_eq!(data.len() as u64 % wgpu::COPY_BUFFER_ALIGNMENT, 0);
            writes.push((offset, data.len()));
            let start = offset as usize;
            gpu[start..start + data.len()].copy_from_slice(data);
        });
        assert_eq!(gpu.as_slice(), bytes);
        assert_eq!(cache.bytes, bytes);
        writes
    }
    let mut rows: Vec<_> = (0..2000)
        .map(|draw_slot| ShadowInstanceBounds {
            minimum: [0.0; 3],
            maximum: [1.0; 3],
            draw_slot,
            group_index: draw_slot / 10,
        })
        .collect();
    let mut cache = UploadCache::default();
    let mut gpu = Vec::new();
    assert_eq!(upload(&mut cache, &mut gpu, &rows), [(0, 64000)]);
    let ptr = cache.bytes.as_ptr();
    assert!(upload(&mut cache, &mut gpu, &rows).is_empty());
    rows[985].minimum[0] += 0.5;
    rows[985].maximum[0] += 0.5;
    assert_eq!(
        upload(&mut cache, &mut gpu, &rows),
        [(985 * 32, 4), (985 * 32 + 16, 4)]
    );
    rows[0].minimum[0] = -0.0;
    rows[0].minimum[1] = 0.25;
    rows[7].group_index = 2;
    rows[8].minimum[0] = 0.5;
    rows[1999].group_index = 1;
    assert_eq!(
        upload(&mut cache, &mut gpu, &rows),
        [(0, 8), (252, 8), (63996, 4)]
    );
    assert_eq!(ptr, cache.bytes.as_ptr());
    rows.push(rows[0]);
    assert_eq!(upload(&mut cache, &mut gpu, &rows), [(0, 64032)]);
    rows.swap_remove(17);
    assert_eq!(upload(&mut cache, &mut gpu, &rows), [(0, 64000)]);
    cache = UploadCache::default();
    gpu.fill(0xcd);
    assert_eq!(upload(&mut cache, &mut gpu, &rows), [(0, 64000)]);
    assert!(upload(&mut cache, &mut gpu, &[]).is_empty());
    assert_eq!(upload(&mut cache, &mut gpu, &rows), [(0, 64000)]);
}
