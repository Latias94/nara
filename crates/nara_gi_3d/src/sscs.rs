use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_ecs::World;
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureWrite, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, ViewBlackboard,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderViewId,
    gpu::{
        GraphResourceKey, PooledTextureDescriptor, WgpuRenderError, bind_group, buffer_binding,
        texture_binding,
    },
};

use crate::{
    SscsSettings,
    screen::{ScreenCamera, viewport_extent},
};

const LABEL: &str = "nara_3d_contact_shadows";
pub(super) const ENTRIES: [wgpu::BindGroupLayoutEntry; 3] = [
    super::compute_entry(0, super::uniform::<ContactView>()),
    super::compute_entry(1, super::sampled(wgpu::TextureSampleType::Depth)),
    super::compute_entry(2, super::storage(wgpu::TextureFormat::R32Float)),
];

#[derive(Default)]
pub(super) struct ContactShadows {
    settings: HashMap<RenderViewId, SscsSettings>,
    pipeline: Option<wgpu::ComputePipeline>,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ContactView {
    camera: ScreenCamera,
    toward_light: [f32; 4],
    settings: [f32; 4],
    caster: [u32; 4],
}

impl RenderFeature3d for ContactShadows {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::SCREEN_DEPTH
                | FeatureFlags::COMPUTE_ONLY
                | FeatureFlags::REQUIRE_SHADOW_CASCADES,
            shared_writes: &[FeatureTextureWrite {
                key: Render3dShared::CONTACT_SHADOWS,
                hook: FeatureHook::Compute,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.settings.clear();
        self.settings.extend(
            frames
                .iter()
                .flat_map(|frame| frame.views())
                .filter_map(|view| {
                    let settings = world.get::<SscsSettings>(view.camera_entity)?.sanitized();
                    settings.is_active().then_some((view.id, settings))
                }),
        );
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inspect_demand(world, frames);
        self.extract_inspected(world, frames);
    }
    fn extract_inspected(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.settings.contains_key(&view.id)
    }

    fn texture_descriptor(
        &self,
        view: &ExtractedView,
        _: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        Some(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            ..PooledTextureDescriptor::target(viewport_extent(view)?, wgpu::TextureFormat::R32Float)
        })
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        let settings = self.settings[&view.view.id];
        let caster = view
            .directional_shadow_caster
            .ok_or(WgpuRenderError::InvalidTarget(
                "contact shadows require a directional caster",
            ))?;
        let depth = view.opaque_depth.ok_or(WgpuRenderError::InvalidTarget(
            "contact shadows require resolved depth",
        ))?;
        let (output, _) = board.write(Render3dShared::CONTACT_SHADOWS)?;
        let extent = viewport_extent(view.view).ok_or(WgpuRenderError::InvalidTarget(
            "invalid contact shadow viewport",
        ))?;
        let uniform = ContactView {
            camera: ScreenCamera::new(view),
            toward_light: caster.toward_light.extend(0.0).to_array(),
            settings: [
                settings.max_distance,
                settings.thickness,
                settings.fade_start,
                settings.intensity,
            ],
            caster: [caster.index + 1, settings.step_count, 0, 0],
        };
        let uniform = gpu.upload_buffer(
            LABEL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        let pipeline = self.pipeline.get_or_insert_with(|| {
            super::compute_pipeline(gpu.device(), LABEL, crate::shader::SSCS, &ENTRIES)
        });
        let group = bind_group(
            gpu.device(),
            LABEL,
            &pipeline.get_bind_group_layout(0),
            &[
                buffer_binding(
                    0,
                    &uniform,
                    0,
                    wgpu::BufferSize::new(size_of::<ContactView>() as u64),
                ),
                texture_binding(1, depth),
                texture_binding(2, output),
            ],
        );
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(LABEL),
            ..Default::default()
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        let [x, y, z] = crate::shader::dispatch::dispatch_workgroups_2d(
            [extent.width, extent.height],
            crate::shader::SSCS_MAIN_WORKGROUP_SIZE,
        );
        pass.dispatch_workgroups(x, y, z);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
    }
}
