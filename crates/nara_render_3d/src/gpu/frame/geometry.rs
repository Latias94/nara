use std::sync::Weak;

use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_render_core::gpu::{
    RenderPassContext, bind_group, binding, sampler_binding, texture_binding,
};

use super::Binding;

#[derive(Default)]
pub(in crate::gpu) struct GeometryBindings {
    draws: Option<wgpu::Buffer>,
    entries: Vec<GeometryBinding>,
    frame: u64,
}

struct GeometryBinding {
    buffer: wgpu::Buffer,
    residency: Weak<()>,
    wind_residency: Weak<()>,
    ranges: [Binding; 4],
    group: wgpu::BindGroup,
    used: u64,
}

impl GeometryBindings {
    pub(in crate::gpu) fn begin_frame(&mut self, frame: u64) {
        self.frame = frame;
        self.prune();
    }

    fn prune(&mut self) {
        self.entries.retain(|entry| {
            self.frame.saturating_sub(entry.used) <= 3
                && entry.residency.strong_count() != 0
                && entry.wind_residency.strong_count() != 0
        });
    }

    pub(super) fn get(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        draws: &wgpu::Buffer,
        (buffer, residency): (&wgpu::Buffer, Weak<()>),
        ranges: [Binding; 4],
        wind: &crate::WorldWind3dView<'_>,
    ) -> wgpu::BindGroup {
        if self.draws.as_ref() != Some(draws) {
            self.entries.clear();
            self.draws = Some(draws.clone());
        } else {
            self.prune();
        }
        // A pooled buffer can alternate between render targets with different layouts.
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.buffer == *buffer
                && entry.ranges == ranges
                && entry.wind_residency.ptr_eq(&wind.noise_residency)
        }) {
            entry.used = self.frame;
            return entry.group.clone();
        }
        let [joints, instances, surfaces, morph] = ranges;
        let wind_sampler = context.image_sampler(SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::Repeat,
            ..SamplerDescriptor::LINEAR_CLAMP
        });
        let group = bind_group(
            context.device,
            "nara_3d_geometry",
            layout,
            &[
                binding(0, draws.as_entire_binding()),
                joints.entry(1, buffer),
                instances.entry(2, buffer),
                surfaces.entry(3, buffer),
                morph.entry(4, buffer),
                texture_binding(5, wind.noise),
                sampler_binding(6, &wind_sampler),
            ],
        );
        context.record_geometry_bind_group_creation();
        if residency.strong_count() != 0 && wind.noise_residency.strong_count() != 0 {
            self.entries.push(GeometryBinding {
                buffer: buffer.clone(),
                residency,
                wind_residency: wind.noise_residency.clone(),
                ranges,
                group: group.clone(),
                used: self.frame,
            });
        }
        group
    }
}
