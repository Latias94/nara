//! Records three fullscreen draws in one before-tonemapping graph node.

use std::str::FromStr;

use nara::{
    core::Vec3,
    ecs::{Resource, World},
    render_core::{Extent2d, RenderFramePacket, RenderTarget, graph::PassId},
    render_wgpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, PostProcessInvocation, PostProcessPass,
        RenderPassContext, ViewFrameContext3d, WgpuRenderError, wgpu,
    },
    render3d::Render3dShared,
};

use nara::{
    post_process3d::{
        MultiPassEffect,
        MultiPassInput::{GraphRead, Scratch},
        MultiPassScratchSpec, MultiPassStage,
    },
    render_wgpu::PostProcessViewScope,
};
const FLOAT: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: false };
const INPUTS: &[nara::post_process3d::MultiPassInput] = &[
    GraphRead(0, FLOAT),
    GraphRead(1, wgpu::TextureSampleType::Depth),
    GraphRead(2, FLOAT),
];
use crate::scene::TimePreset;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum PainterlyStyle {
    Pbr = 0,
    #[default]
    GhibliToon = 1,
    ImpastoOil = 2,
    Watercolor = 3,
    NightCafe = 4,
}

impl PainterlyStyle {
    pub const ALL: [Self; 5] = [
        Self::Pbr,
        Self::GhibliToon,
        Self::ImpastoOil,
        Self::Watercolor,
        Self::NightCafe,
    ];

    #[cfg(not(target_arch = "wasm32"))]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pbr => "PBR",
            Self::GhibliToon => "Ghibli Toon",
            Self::ImpastoOil => "Impasto Oil",
            Self::Watercolor => "Watercolor",
            Self::NightCafe => "Night Cafe",
        }
    }

    pub const fn default_preset(self) -> TimePreset {
        match self {
            Self::NightCafe => TimePreset::Night,
            _ => TimePreset::Afternoon,
        }
    }
}

impl FromStr for PainterlyStyle {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pbr" => Ok(Self::Pbr),
            "ghibli" => Ok(Self::GhibliToon),
            "oil" => Ok(Self::ImpastoOil),
            "watercolor" => Ok(Self::Watercolor),
            "night_cafe" => Ok(Self::NightCafe),
            _ => Err(format!(
                "unknown style {value:?}, expected pbr|ghibli|oil|watercolor|night_cafe"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Resource)]
pub struct PainterlySettings {
    pub style: PainterlyStyle,
    pub split_screen: bool,
}

impl PainterlySettings {
    const fn is_pbr_split(self) -> bool {
        matches!(self.style, PainterlyStyle::Pbr) && self.split_screen
    }
}

const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

pub struct PainterlyPostProcess {
    target: RenderTarget,
    lanterns: [Vec3; 3],
    settings: PainterlySettings,
    effect: MultiPassEffect,
    divider: MultiPassEffect,
}

impl PainterlyPostProcess {
    pub const ID: PassId = PassId("painterly.post_process");

    pub fn new(target: RenderTarget, lanterns: [Vec3; 3]) -> Self {
        let shader = include_str!("painterly_passes.wgsl");
        let uniform_size = size_of::<Uniform>() as u64;
        Self {
            target,
            lanterns,
            settings: PainterlySettings::default(),
            effect: MultiPassEffect::new(
                "painterly",
                shader,
                uniform_size,
                &[MultiPassScratchSpec {
                    half_resolution: false,
                    format: HDR_FORMAT,
                }; 2],
                &[
                    MultiPassStage {
                        fragment_entry: "structure_tensor",
                        inputs: INPUTS,
                        output: Some(0),
                    },
                    MultiPassStage {
                        fragment_entry: "tensor_smooth",
                        inputs: &[Scratch(0)],
                        output: Some(1),
                    },
                    MultiPassStage {
                        fragment_entry: "stylize",
                        inputs: &[
                            GraphRead(0, FLOAT),
                            GraphRead(1, wgpu::TextureSampleType::Depth),
                            GraphRead(2, FLOAT),
                            Scratch(1),
                        ],
                        output: None,
                    },
                ],
            )
            .expect("valid painterly stages"),
            divider: MultiPassEffect::new(
                "painterly",
                shader,
                uniform_size,
                &[],
                &[MultiPassStage {
                    fragment_entry: "split_divider",
                    inputs: &[GraphRead(0, FLOAT)],
                    output: None,
                }],
            )
            .expect("valid painterly divider stage"),
        }
    }
}

impl PostProcessPass for PainterlyPostProcess {
    fn render_domain(&self) -> Option<nara::render_wgpu::RenderDomain> {
        Some(nara::render_wgpu::RenderDomain::Display)
    }
    fn required_view_transients(&self) -> &[&'static str] {
        &[Render3dShared::DEPTH_LABEL, Render3dShared::NORMAL_LABEL]
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let settings = world.resource::<PainterlySettings>();
        if frame.logical_target() != self.target
            || (settings.style == PainterlyStyle::Pbr && !settings.split_screen)
        {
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
        self.divider.begin_frame();
    }
    fn plan_view_with_gpu(
        &self,
        world: &World,
        _: &RenderFramePacket,
        _: PooledTextureDescriptor,
        _: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let pbr_split = world.resource::<PainterlySettings>().is_pbr_split();
        Ok(invocation.view.map(|v| {
            let extent = Extent2d {
                width: v.viewport.physical_width,
                height: v.viewport.physical_height,
            };
            if pbr_split {
                self.divider.plan(extent)
            } else {
                self.effect.plan(extent)
            }
        }))
    }
    fn prepare(&mut self, world: &World, _frame: &RenderFramePacket) {
        self.settings = world.resource::<PainterlySettings>().to_owned();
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
        let mut view = *metadata;
        let mut raster = view.viewport;
        let mut jitter = if context.scene_color_dejittered() {
            view.jitter_pixels.to_array()
        } else {
            [0.; 2]
        };
        if let Some(plan) = context.resolved_view_plan()
            && plan.reconstruction != nara::render_wgpu::ReconstructionMode::Identity
        {
            view.viewport = plan.resolution.display_rect;
            raster = plan.resolution.render_rect;
            jitter = plan.sampling.current.jitter_pixels.to_array();
        }
        let mut uniform = Uniform::new(&view, self.settings, self.lanterns);
        uniform.raster = [
            raster.physical_x,
            raster.physical_y,
            raster.physical_width,
            raster.physical_height,
        ];
        uniform.origin[2..].copy_from_slice(&jitter.map(f32::to_bits));
        let bytes = uniform.to_bytes();
        if self.settings.is_pbr_split() {
            self.divider.record(context, pass, &bytes)
        } else {
            self.effect.record(context, pass, &bytes)
        }
    }

    fn abort_frame(&mut self) {
        self.effect.abort_frame();
        self.divider.abort_frame();
    }

    fn clear_caches(&mut self) {
        self.effect.clear_caches();
        self.divider.clear_caches();
    }
}

/// A fixed-size plain-data block matching WGSL's 16-byte matrix columns and vectors.
#[repr(C)]
#[derive(Clone, Copy)]
struct Uniform {
    inverse_projection: [[f32; 4]; 4],
    eye_time: [f32; 4],
    sun_direction: [f32; 4],
    lanterns: [[f32; 4]; 3],
    options: [u32; 4],
    origin: [u32; 4],
    raster: [u32; 4],
}

impl Uniform {
    fn new(view: &ViewFrameContext3d, settings: PainterlySettings, lanterns: [Vec3; 3]) -> Self {
        let extent = Extent2d {
            width: view.viewport.physical_width,
            height: view.viewport.physical_height,
        };
        let lanterns = lanterns.map(|position| {
            let clip = view.view_proj * position.extend(1.0);
            if clip.w <= 0.0 {
                return [0.0; 4];
            }
            let ndc = clip.truncate() / clip.w;
            [
                (ndc.x * 0.5 + 0.5) * extent.width as f32,
                (0.5 - ndc.y * 0.5) * extent.height as f32,
                1.0,
                0.0,
            ]
        });
        let shimmer_time = view
            .temporal
            .time_seconds
            .rem_euclid(std::f64::consts::TAU / 1.7);
        Self {
            inverse_projection: view.inv_view_proj.to_cols_array_2d(),
            eye_time: view.camera_position.extend(shimmer_time as f32).to_array(),
            sun_direction: view.sun_direction.extend(0.0).to_array(),
            lanterns,
            raster: [0; 4],
            origin: [view.viewport.physical_x, view.viewport.physical_y, 0, 0],
            options: [
                settings.style as u32,
                u32::from(settings.split_screen),
                extent.width,
                extent.height,
            ],
        }
    }

    fn to_bytes(self) -> [u8; size_of::<Self>()] {
        let mut bytes = [0; size_of::<Self>()];
        let words = self
            .inverse_projection
            .into_iter()
            .flatten()
            .chain(self.eye_time)
            .chain(self.sun_direction)
            .chain(self.lanterns.into_iter().flatten())
            .map(f32::to_bits)
            .chain(self.options)
            .chain(self.origin)
            .chain(self.raster);
        for (bytes, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
}

#[test]
fn pbr_split_divider_plans_zero_scratch() {
    let pass = PainterlyPostProcess::new(RenderTarget::PrimaryWindow, [Vec3::ZERO; 3]);
    let extent = Extent2d {
        width: 1280,
        height: 720,
    };
    assert!(pass.divider.plan(extent).is_empty());
    assert_eq!(pass.effect.plan(extent).len(), 2);
}
