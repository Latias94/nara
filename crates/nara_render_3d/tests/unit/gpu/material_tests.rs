use super::ImageBindings;

impl ImageBindings {
    pub(in crate::gpu) fn frame_image_group(
        &self,
        view: &wgpu::TextureView,
    ) -> Option<&wgpu::BindGroup> {
        self.materials.iter().find_map(|(key, binding)| {
            key.frame_views
                .iter()
                .flatten()
                .any(|target| target == view)
                .then_some(&binding.group)
        })
    }
}
