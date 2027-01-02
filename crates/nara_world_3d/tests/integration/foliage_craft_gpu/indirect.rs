// Compile beside the private uniform so the readback probe uses the shipping pipelines
// and layouts without making GPU slot handles part of the public API.
mod gpu_native {
    use super::super::*;
    use nara_render_core::gpu::{ComputeBuffer, readback_compute_buffer};
    use std::time::Duration;
    use wgpu::BufferUsages as Usage;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn indirect_counts_and_reverse_compaction_respect_the_combined_cap() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let state =
            FoliageGpu::new(&gpu, Default::default(), &mut Default::default(), 1 << 20).unwrap();
        let buffer = |size, usage| ComputeBuffer::new(&gpu, "foliage probe", size, usage).unwrap();
        let mut uniform = FoliageUniform::zeroed();
        uniform.grid_axes = padded_mat3(Mat3::IDENTITY);
        uniform.normal_from_local = uniform.grid_axes;
        uniform.height_from_eye = [0., 1., 0., 0.];
        uniform.local_from_grid = [[1., 0., 0., 0.], [0., 1., 0., 0.]];
        uniform.camera_spacing[3] = 1.;
        uniform.grid_offsets = [-16.; 4];
        uniform.cells = [32, 32, 5, 5];
        uniform.field = [33, 33, 0, 4];
        uniform.terrain = [32., 32., 1., -1.];
        uniform.limits = [0., 0., 100000., 10.];
        uniform.species_params[0] = [1., 1., 1., 0.];
        uniform.species_colors[0][3] = 1.;
        let parameters = buffer(
            size_of::<FoliageUniform>() as u64,
            Usage::UNIFORM | Usage::COPY_DST,
        );
        const HEIGHT_WORDS: u32 = 33 * 33;
        let flat = buffer(
            u64::from(HEIGHT_WORDS + 32) * 4,
            Usage::STORAGE | Usage::COPY_DST,
        );
        let splats = buffer(4, Usage::STORAGE);
        let blades = buffer(BLADE_SIZE * 1024, Usage::STORAGE | Usage::COPY_SRC);
        let args = buffer(32, Usage::STORAGE | Usage::INDIRECT | Usage::COPY_SRC);
        let groups = uniform.workgroups();
        let scratch = buffer(u64::from(groups) * GROUP_SCAN_SIZE, Usage::STORAGE);
        let cull = bind_cull_resources(
            gpu.device(),
            "cull",
            &state.compute_layout,
            [
                parameters.buffer(),
                flat.buffer(),
                splats.buffer(),
                blades.buffer(),
                args.buffer(),
                splats.buffer(),
            ],
            &state.accumulation_fallback,
        );
        let scan = bind_buffers(
            gpu.device(),
            "scan",
            &state.scratch_layout,
            [scratch.buffer()],
        );
        let read = |buffer| readback_compute_buffer(&gpu, buffer, Duration::from_secs(10)).unwrap();
        for (limit, mixed, threshold, mask) in [
            (1024, 0, 10., 0u32),
            (257, 1, 10., 0),
            (257, 0, 0., 0),
            (257, 0, 50., 0),
            (1024, 0, 10., 0x0f),
            (1024, 0, 10., u32::MAX),
        ] {
            // One candidate in each cell. A row occupies exactly one mask word.
            uniform.clipmap[3] = HEIGHT_WORDS;
            flat.write_bytes(
                &gpu,
                u64::from(HEIGHT_WORDS) * 4,
                bytemuck::cast_slice(&[mask; 32]),
            )
            .unwrap();
            uniform.blade = [0.2, 1., 1., limit as f32];
            uniform.clump_cell_origin[2] = mixed;
            uniform.edge_camera[2] = threshold;
            parameters
                .write_bytes(&gpu, 0, bytemuck::bytes_of(&uniform))
                .unwrap();
            let mut encoder = gpu.device().create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_bind_group(0, &cull, &[]);
                pass.set_bind_group(1, &scan, &[]);
                for (pipeline, count) in state.compute.iter().zip([groups, 1, groups]) {
                    pass.set_pipeline(pipeline);
                    pass.dispatch_workgroups(count, 1, 1);
                }
            }
            gpu.queue().submit([encoder.finish()]);
            let [near, far]: [[u32; 4]; 2] = bytemuck::pod_read_unaligned(&read(&args));
            assert_eq!(near, [7 + mixed, near[1], 0, 0]);
            assert_eq!(far, [3 + mixed, far[1], 20, 0]);
            let expected = limit.min(1024 - 32 * mask.count_ones());
            assert_eq!(near[1] + far[1], expected);
            assert_eq!(near[1] > 0, expected > 0 && threshold > 0.);
            assert_eq!(far[1] > 0, expected > 0 && threshold < 50.);
            let data = read(&blades);
            let mut cells = std::collections::BTreeSet::new();
            for index in (0..near[1]).chain(limit - far[1]..limit) {
                let start = (index as u64 * BLADE_SIZE) as usize;
                let [x, y, z, h]: [f32; 4] = bytemuck::pod_read_unaligned(&data[start..start + 16]);
                assert_eq!(mask & (1 << ((x + 16.) as u32)), 0);
                assert!(h > 0. && cells.insert((x.floor() as i32, z.floor() as i32)));
                assert_eq!(Vec3::new(x, y, z).length() >= threshold, index >= near[1]);
            }
        }
    }
}
