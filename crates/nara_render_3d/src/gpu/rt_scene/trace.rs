use nara_render_core::gpu::{bind_group, binding, ray_tracing::RtSceneResources};

/// Inline tracing kernel with one resident TLAS binding. Each builder slot pairs
/// its TLAS with a unique metadata buffer. Never retain the scene Arc here.
pub struct RtTracePipeline {
    pub pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    label: &'static str,
    with_metadata: bool,
    resident: Option<(wgpu::Buffer, wgpu::BindGroup)>,
    used: bool,
}

impl RtTracePipeline {
    pub fn new(
        device: &wgpu::Device,
        label: &'static str,
        with_metadata: bool,
        build: impl FnOnce(&wgpu::BindGroupLayout) -> wgpu::ComputePipeline,
    ) -> Self {
        let entries = nara_render_core::gpu::ray_tracing::scene_layout_entries();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &entries[..1 + usize::from(with_metadata)],
        });
        Self {
            pipeline: build(&layout),
            layout,
            label,
            with_metadata,
            resident: None,
            used: false,
        }
    }

    pub fn clear(&mut self) {
        self.resident = None;
        self.used = false;
    }

    pub fn begin_frame(&mut self) {
        if !self.used {
            self.clear();
        }
        self.used = false;
    }

    pub fn retain_scene(&mut self, scene: Option<&RtSceneResources>) {
        if scene
            .filter(|s| s.instance_count != 0)
            .map(|s| &s.meta_buffer)
            != self.resident.as_ref().map(|(key, _)| key)
        {
            self.clear();
        }
    }

    /// Returns the binding and whether it was newly allocated.
    pub fn group(
        &mut self,
        device: &wgpu::Device,
        scene: &RtSceneResources,
    ) -> (wgpu::BindGroup, bool) {
        self.used = true;
        if let Some((key, group)) = &self.resident
            && key == &scene.meta_buffer
        {
            return (group.clone(), false);
        }
        let entries = [
            binding(0, scene.tlas.as_binding()),
            binding(1, scene.meta_buffer.as_entire_binding()),
        ];
        let group = bind_group(
            device,
            self.label,
            &self.layout,
            &entries[..1 + usize::from(self.with_metadata)],
        );
        self.resident = Some((scene.meta_buffer.clone(), group.clone()));
        (group, true)
    }
}
