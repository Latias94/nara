use bytemuck::{Pod, Zeroable};
use nara_ecs::World;
use nara_render_3d::Render3dShared;
use nara_render_core::{
    RenderFramePacket, ViewDimension,
    gpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext, WgpuRenderError,
        post_process::{
            PostProcessInvocation, PostProcessPass, PostProcessViewScope, PreparedViews,
        },
    },
};
use nara_render_data_3d::{InkCreaseSettings3d, PainterlySettings3d};

use crate::multi_pass::{MultiPassEffect, MultiPassInput, MultiPassScratchSpec, MultiPassStage};

const PAINTERLY_LABELS: &[&str] = &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL];
const INK_LABELS: &[&str] = &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL];
const FLOAT: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
const COLOR: MultiPassInput = MultiPassInput::GraphRead(0, FLOAT);
const DEPTH: MultiPassInput = MultiPassInput::GraphRead(1, wgpu::TextureSampleType::Depth);
const NORMAL: MultiPassInput = MultiPassInput::GraphRead(2, FLOAT);
const REACTIVE: MultiPassInput = MultiPassInput::OptionalColor(3);
const HALF_TENSOR: MultiPassScratchSpec = MultiPassScratchSpec {
    half_resolution: true,
    format: wgpu::TextureFormat::Rgba16Float,
};
pub(super) const PAINTERLY: &[MultiPassStage] = &[
    MultiPassStage {
        fragment_entry: "fs_structure_tensor",
        inputs: &[COLOR],
        output: Some(0),
    },
    MultiPassStage {
        fragment_entry: "fs_tensor_blur",
        inputs: &[MultiPassInput::Scratch(0)],
        output: Some(1),
    },
    MultiPassStage {
        fragment_entry: "fs_painterly",
        inputs: &[COLOR, DEPTH, NORMAL, MultiPassInput::Scratch(1), REACTIVE],
        output: None,
    },
];
pub(super) const INK_CREASE: &[MultiPassStage] = &[MultiPassStage {
    fragment_entry: "fs_ink_crease",
    inputs: &[COLOR, DEPTH, NORMAL],
    output: None,
}];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct StylizedUniform {
    viewport: [f32; 4],
    projection_z: [f32; 4],
    jitter_and_fade: [f32; 4],
    parameters: [f32; 4],
    extra: [f32; 4],
    ink: [f32; 4],
    calligraphy: [f32; 4],
    geometry: nara_render_core::gpu::RegionUniform,
}

pub(super) const UNIFORM_SIZE: u64 = size_of::<StylizedUniform>() as u64;

macro_rules! stylized_pass {
    ($(#[$doc:meta])* $pass:ident, $settings:ident, $name:literal, $labels:expr, $optional:expr, $scratch:expr, $stages:expr,
        $active:expr, $parameters:expr) => {
        $(#[$doc])*
        pub struct $pass {
            effect: MultiPassEffect,
            settings: PreparedViews<$settings>,
        }

        impl Default for $pass {
            fn default() -> Self {
                Self {
                    effect: MultiPassEffect::new(
                        $name, crate::builtin::STYLIZED(), UNIFORM_SIZE, $scratch, $stages,
                    ).expect("valid stock post-process stages"),
                    settings: PreparedViews::new(),
                }
            }
        }

        impl PostProcessPass for $pass {
            #[cfg(not(target_family = "wasm"))]
            fn pipelined_transfer(&self) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
                Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
            }

            fn render_domain(&self)->Option<nara_render_core::gpu::RenderDomain>{Some(nara_render_core::gpu::RenderDomain::Display)}
            fn overwrites_viewport(&self) -> bool { true }

            fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
                PostProcessViewScope::Views(frame.views().iter().filter(|view| {
                    view.dimension() == ViewDimension::ThreeD
                        && world.get::<$settings>(view.camera_entity).is_some_and(|settings| {
                            settings.enabled && ($active)(settings) && settings.validate().is_ok()
                        })
                }).map(|view| view.id).collect())
            }

            fn required_view_transients(&self) -> &[&'static str] {
                $labels
            }

            fn optional_view_transient(&self) -> Option<&'static str> { $optional }

            fn plan_view_with_gpu(
                &self,
                _: &World,
                _: &RenderFramePacket,
                output: PooledTextureDescriptor,
                gpu: &GpuContext,
                invocation: PostProcessInvocation<'_>,
            ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
                if !crate::supports_resolved_depth(gpu) || !self.effect.supports(output,gpu) {return Ok(None);}
                Ok(invocation.view.filter(|view|view.mapping_3d().is_some()).map(|view| self.effect.plan(view.viewport.extent())))
            }

            fn prepare_view(&mut self, world: &World, frame: &RenderFramePacket, invocation: PostProcessInvocation<'_>) {
                if let Some(settings) = invocation.view.and_then(|view| world.get::<$settings>(view.camera_entity)) {
                    self.settings.push(frame, invocation, *settings);
                }
            }

            fn begin_planning(&mut self) {
                self.settings.clear();
            }

            fn begin_frame(&mut self) {
                self.settings.clear();
                self.effect.begin_frame();
            }

            fn record(&mut self, context: &mut RenderPassContext<'_>, graph: GraphPass<'_>) -> Result<(), WgpuRenderError> {
                let (_,view) = crate::camera_view(context,graph,false,true)?;
                graph.read(2)?;
                let settings = self.settings.take(context)?;
                let viewport = view.viewport;
                let [dx, dy] = crate::geometry_jitter(context,&view);
                let projection = view.projection;
                let (parameters, mut extra, ink, calligraphy) = ($parameters)(settings);
                extra[3] = u8::from(graph.has_read(3)).into();
                let uniform = StylizedUniform {
                    viewport: [viewport.physical_x, viewport.physical_y, viewport.physical_width, viewport.physical_height].map(|pixel| pixel as f32),
                    projection_z: [projection.z_axis.z, projection.z_axis.w, projection.w_axis.z, projection.w_axis.w],
                    jitter_and_fade: [dx, dy, settings.distance_fade_start, settings.distance_fade_end],
                    parameters,
                    extra,
                    ink,
                    calligraphy,
                    geometry:crate::geometry_uniform(context,&view)?,
                };
                self.effect.record(context, graph, bytemuck::bytes_of(&uniform))
            }

            fn abort_frame(&mut self) {
                self.settings.clear();
                self.effect.abort_frame();
            }

            fn clear_caches(&mut self) {
                self.settings.clear();
                self.effect.clear_caches();
            }
        }
    };
}

stylized_pass!(
    /// Applies directional, edge-aware Kuwahara smoothing to linear HDR scene color.
    PainterlyPass3d,
    PainterlySettings3d,
    "nara_painterly",
    PAINTERLY_LABELS,
    Some(Render3dShared::REACTIVE_MASK_LABEL),
    &[HALF_TENSOR; 2],
    PAINTERLY,
    |settings: &PainterlySettings3d| settings.strength > 0.0,
    |settings: PainterlySettings3d| (
        [
            settings.strength,
            settings.brush_radius,
            settings.anisotropy,
            settings.sharpness
        ],
        [
            settings.highlight_threshold,
            settings.highlight_protection,
            0.0,
            0.0
        ],
        [0.0; 4],
        [0.0; 4],
    )
);

stylized_pass!(
    /// Draws thin ink along visible depth silhouettes and view-space normal creases.
    InkCreasePass3d,
    InkCreaseSettings3d,
    "nara_ink_crease",
    INK_LABELS,
    None,
    &[],
    INK_CREASE,
    |settings: &InkCreaseSettings3d| settings.opacity * settings.ink_color.a > 0.0
        && (settings.depth_weight > 0.0 || settings.crease_weight > 0.0),
    ink_parameters
);

// Keep thickness in display pixels even when geometry runs at a lower resolution.
fn ink_parameters(settings: InkCreaseSettings3d) -> ([f32; 4], [f32; 4], [f32; 4], [f32; 4]) {
    (
        [
            settings.thickness,
            settings.depth_threshold,
            settings.normal_threshold,
            settings.depth_weight,
        ],
        [settings.crease_weight, 0.0, 0.0, 0.0],
        [
            settings.ink_color.r,
            settings.ink_color.g,
            settings.ink_color.b,
            settings.opacity * settings.ink_color.a,
        ],
        [
            settings.far_opacity_scale,
            settings.far_width_scale,
            settings.foliage_chatter_suppression,
            0.0,
        ],
    )
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/ink.rs"]
mod gpu_native;
