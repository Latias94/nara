use nara_pbr_shader::builtin::PBR_FALLBACK_UNLIT;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn coverage_clamps_finite_values_and_replaces_non_finite_values() {
    use std::{sync::mpsc, time::Duration};
    use wgpu::util::DeviceExt as _;

    let gpu = nara_render_core::gpu::GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let adapter = gpu.adapter().get_info();
    println!(
        "Coverage readback on {:?} ({})",
        adapter.backend, adapter.name
    );
    let probe = r"
        @group(0) @binding(31) var<storage, read_write> samples: array<vec4u>;
        @compute @workgroup_size(1)
        fn coverage_probe(@builtin(global_invocation_id) id: vec3u) {
            let value = bitcast<f32>(samples[id.x].x);
            samples[id.x].y = bitcast<u32>(coverage_value(value, 0.0));
            samples[id.x].z = bitcast<u32>(coverage_value(value, 1.0));
        }
    ";
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("coverage clamp probe"),
        source: wgpu::ShaderSource::Wgsl(format!("{}\n{probe}", PBR_FALLBACK_UNLIT()).into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &shader,
        entry_point: Some("coverage_probe"),
        compilation_options: Default::default(),
        cache: None,
    });
    let cases = [
        (0x7fc0_0001, 0.0f32, 1.0f32), // NaN with a payload
        (0xff80_0001, 0.0, 1.0),       // negative NaN
        (f32::INFINITY.to_bits(), 0.0, 1.0),
        (f32::NEG_INFINITY.to_bits(), 0.0, 1.0),
        ((-0.5f32).to_bits(), 0.0, 0.0),
        (0.5f32.to_bits(), 0.5, 0.5),
        (1.5f32.to_bits(), 1.0, 1.0),
    ];
    let samples = cases.map(|(bits, _, _)| [bits, 0, 0, 0]);
    let values = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: None,
        contents: bytemuck::cast_slice(&samples),
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    });
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: values.size(),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 31,
            resource: values.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(cases.len() as u32, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&values, 0, &readback, 0, Some(values.size()));
    let submission = gpu.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    let slice = readback.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        sender.send(result).unwrap()
    });
    let timeout = Duration::from_secs(10);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(timeout),
        })
        .unwrap();
    receiver.recv_timeout(timeout).unwrap().unwrap();
    let mapped = slice.get_mapped_range().unwrap();
    let actual = bytemuck::cast_slice::<_, [u32; 4]>(&mapped);
    assert_eq!(
        actual,
        &cases.map(|(bits, alpha, cutoff)| [bits, alpha.to_bits(), cutoff.to_bits(), 0])
    );
}
