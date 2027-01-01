//! Screen-space creases and halftone dots over the shared depth and normal targets.

use super::{ToonSettings, ToonStyle};
use nara::{
    post_process3d::{MultiPassEffect, MultiPassInput::GraphRead, MultiPassStage},
    prelude::*,
    render_core::{RenderFramePacket, graph::PassId},
    render_wgpu::{
        GraphPass, PooledTextureDescriptor, PostProcessPass, PostProcessViewScope,
        RenderPassContext, WgpuRenderError, wgpu,
    },
};

const FLOAT: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: false };
const INPUTS: &[nara::post_process3d::MultiPassInput] = &[
    GraphRead(0, FLOAT),
    GraphRead(1, wgpu::TextureSampleType::Depth),
    GraphRead(2, FLOAT),
];

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct InkUniform {
    ink_color_strength: [f32; 4], // xyz=ink color, w=crease strength
    origin: [f32; 4],
    params: [f32; 4], // x=halftone_strength, y=width, z=height, w=unused
}

/// L2 `PostProcessPass` reading shared `"3d.depth"` and `"3d.normal"` from `ToonShrinePipeline`.
pub struct InkCreasePostProcess {
    target: RenderTarget,
    settings: ToonSettings,
    effect: MultiPassEffect,
}

impl InkCreasePostProcess {
    pub const PASS_ID: PassId = PassId("toon.ink_crease");

    fn active(&self, world: &World, frame: &RenderFramePacket) -> bool {
        frame.logical_target() == self.target
            && world.get_resource::<ToonSettings>().is_none_or(|settings| {
                settings.outlines_enabled || settings.style == ToonStyle::ComicHalftone
            })
    }

    pub fn new(target: RenderTarget) -> Self {
        Self {
            target,
            settings: ToonSettings::default(),
            effect: MultiPassEffect::new(
                "toon.ink",
                include_str!("ink.wgsl"),
                size_of::<InkUniform>() as u64,
                &[],
                &[MultiPassStage {
                    fragment_entry: "fs_main",
                    inputs: INPUTS,
                    output: None,
                }],
            )
            .expect("valid ink stage"),
        }
    }
}

impl PostProcessPass for InkCreasePostProcess {
    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        if !self.active(world, frame) {
            return PostProcessViewScope::Views(Vec::new());
        }
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter(|v| v.mapping_3d().is_some())
                .map(|v| v.id)
                .collect(),
        )
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn plan(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        _extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(self.active(world, frame).then(Vec::new))
    }

    fn prepare(&mut self, world: &World, _frame: &RenderFramePacket) {
        self.settings = world
            .get_resource::<ToonSettings>()
            .cloned()
            .unwrap_or_default();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let metadata = context
            .active_view_id()
            .and_then(|id| context.view_frame_context_3d(id))
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing active 3D view metadata",
            ))?;
        let viewport = metadata.viewport;
        let preset = self.settings.time_of_day.lighting();
        let crease_strength = if !self.settings.outlines_enabled {
            0.0
        } else if self.settings.style == ToonStyle::SoftGhibli {
            0.48
        } else {
            0.88
        };
        let halftone = if self.settings.style == ToonStyle::ComicHalftone {
            1.0
        } else {
            0.0
        };
        let uniform = InkUniform {
            ink_color_strength: [
                preset.ink_color.x,
                preset.ink_color.y,
                preset.ink_color.z,
                crease_strength,
            ],
            origin: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                0.0,
                0.0,
            ],
            params: [
                halftone,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
                0.0,
            ],
        };
        self.effect
            .record(context, pass, bytemuck::bytes_of(&uniform))
    }

    fn abort_frame(&mut self) {
        self.effect.abort_frame();
    }

    fn clear_caches(&mut self) {
        self.effect.clear_caches();
    }
}
