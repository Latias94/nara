use std::time::Duration;

use nara_render_core::gpu::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePipelineSpec,
    GpuComputeGraph, readback_compute_buffer,
};
use nara_render_host::OffscreenRunner;

use super::*;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn zero_skirt_clipmaps_share_the_displaced_snow_edge() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let source = format!(
        "{}\n{}",
        TERRAIN_3D(),
        r"
        @group(1) @binding(0) var<storage, read_write> edge: array<vec4f>;
        @compute @workgroup_size(1) fn sample_edge(@builtin(global_invocation_id) id: vec3u) {
            let fine = terrain_vertex(id.x * 17u, 0u);
            let cell = id.x / 2u;
            let start = terrain_vertex((4u + cell) * 17u + 4u, 1u);
            let end = terrain_vertex((5u + cell) * 17u + 4u, 1u);
            let coarse = mix(start.world, end.world, f32(id.x % 2u) * 0.5);
            let height = displaced_height(fine.grid_position).y;
            edge[id.x] = vec4f(abs(fine.world - coarse), height - fine.local_height);
        }
    "
    );
    let pipeline = ComputePipelineSpec {
        label: "snow clipmap seam",
        source: &source,
        entry_point: "sample_edge",
    }
    .compile(&gpu)
    .unwrap();
    let mut uniform = TerrainUniform::zeroed();
    uniform.world_from_local = Mat4::IDENTITY.to_cols_array_2d();
    uniform.clip_from_local = uniform.world_from_local;
    uniform.normal_from_local = padded_mat3(Mat3::IDENTITY);
    uniform.grid = [33, 33, 16, 2];
    uniform.terrain = [32.0, 32.0, 1.0, 0.0];
    uniform.slope[0] = -1.0;
    uniform.rings[0] = [17.0, 17.0, 1.0, 1.0];
    uniform.rings[1] = [16.0, 16.0, 2.0, 2.0];
    uniform.layers[0].receptivity_bias[0] = 1.0;
    uniform.material_grid[2] = 1;
    uniform.accumulation.cascades[0] = [-16.0, -16.0, 1.0 / 32.0, 1.0 / 32.0];
    uniform.accumulation.wet[2] = 1.0;
    uniform.accumulation.scales = [1.0; 4];
    let params = ComputeBuffer::new(
        &gpu,
        "seam parameters",
        size_of::<TerrainUniform>() as u64,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    params.write_pod(&gpu, 0, &[uniform]).unwrap();
    let grid = ComputeBuffer::new(
        &gpu,
        "flat terrain grid",
        33 * 33 * 4,
        wgpu::BufferUsages::STORAGE,
    )
    .unwrap();
    let results = ComputeBuffer::new(
        &gpu,
        "seam results",
        17 * 16,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    )
    .unwrap();
    let snow = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("uneven snow"),
        size: wgpu::Extent3d {
            width: 1,
            height: 32,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let mut texels = [[0u8; 4]; 32];
    texels[9][0] = 255;
    texels[10][0] = 255;
    gpu.queue().write_texture(
        snow.as_image_copy(),
        bytemuck::cast_slice(&texels),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: None,
        },
        snow.size(),
    );
    let snow = snow.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "measure fine and coarse seam vertices",
                pipeline: &pipeline,
                workgroups: [17, 1, 1],
                bind_groups: &[
                    ComputeBindGroup {
                        group: 0,
                        bindings: &[
                            ComputeBinding::UniformBuffer {
                                binding: 0,
                                buffer: &params,
                            },
                            ComputeBinding::StorageBuffer {
                                binding: 1,
                                buffer: &grid,
                                read_only: true,
                            },
                            ComputeBinding::StorageBuffer {
                                binding: 2,
                                buffer: &grid,
                                read_only: true,
                            },
                            ComputeBinding::TextureView {
                                binding: 7,
                                view: &snow,
                                storage: false,
                            },
                        ],
                    },
                    ComputeBindGroup {
                        group: 1,
                        bindings: &[ComputeBinding::StorageBuffer {
                            binding: 0,
                            buffer: &results,
                            read_only: false,
                        }],
                    },
                ],
            },
        )
        .unwrap();
    graph.submit(&gpu).unwrap();
    let bytes = readback_compute_buffer(&gpu, &results, Duration::from_secs(10)).unwrap();
    let rows = bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|chunk| bytemuck::pod_read_unaligned::<[f32; 4]>(chunk))
        .collect::<Vec<_>>();
    assert!(rows[1][3] > rows[0][3] + 0.01 && rows[1][3] > rows[2][3] + 0.01);
    for (vertex, [x, y, z, _]) in rows.into_iter().enumerate() {
        assert!(
            Vec3::new(x, y, z).max_element() < 1e-6,
            "seam vertex {vertex}: {x}, {y}, {z}"
        );
    }
}
