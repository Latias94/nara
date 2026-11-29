//! HDR compositing and the stock 2D world effects.

mod bloom;
mod effects_2d;
mod pipeline;

use std::collections::HashMap;

use nara_ecs::Resource;

use crate::{Extent2d, WorldCanvasFrame};

use super::{
    PooledTextureDescriptor, RenderPassContext, RenderTargetView, WgpuRenderError,
    premultiplied_clear_color,
};
use bloom::BloomPipelines;
use effects_2d::{nonnegative, unit};
use pipeline::{FullscreenPipeline, PostProcessBindings};

pub use effects_2d::{Bloom2d, PostProcess2d, ScreenFade2d, Vignette2d};

/// Selects the scene-to-display mapping and the filter for the stock Bloom effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Resource)]
pub struct HdrSettings {
    pub tone_mapping: ToneMapping,
    pub bloom: BloomMode,
}

impl HdrSettings {
    #[must_use]
    pub const fn needs_tone_mapping(self) -> bool {
        !matches!(self.tone_mapping, ToneMapping::None)
    }
}

/// Maps straight, scene-linear RGB to display-linear RGB before restoring alpha coverage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum ToneMapping {
    /// Preserves the scene's linear values up to the output range.
    #[default]
    None = 0,
    /// ACES fitted reference rendering and output transforms.
    Aces = 1,
    /// AgX base look with an analytical contrast fit.
    AgX = 2,
}

/// Selects the scratch attachments and blur filter for an enabled [`Bloom2d`] effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BloomMode {
    /// The stock 2D separable blur at half resolution.
    #[default]
    Classic,
    /// A multiscale blur using the mip levels of one half-resolution texture.
    MipChain,
}

/// Scratch attachments leased by the host through the GPU submission.
#[derive(Clone, Copy)]
pub enum BloomInput<'a> {
    /// Two half-resolution HDR targets, rounded up for odd scene extents.
    /// Each view must be a sampled and renderable 2D view of its own single-layer,
    /// single-mip, single-sample [`PostProcessPass::FORMAT`] texture.
    Classic([RenderTargetView<'a>; 2]),
    /// A texture matching [`PostProcessPass::bloom_texture_descriptor`].
    MipChain(&'a wgpu::Texture),
}

/// The scene and scratch attachments supplied by the host's render graph.
#[derive(Clone, Copy)]
pub struct PostProcessInput<'a> {
    pub scene: RenderTargetView<'a>,
    /// Scratch is required when [`PostProcess2d::has_bloom`] is true.
    pub bloom: Option<BloomInput<'a>>,
}

/// Composites a linear scene into the final color attachment before overlays.
#[derive(Default)]
pub struct PostProcessPass {
    native: Option<NativePostProcess>,
}

impl PostProcessPass {
    pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

    /// Describes the single transient texture used by [`BloomMode::MipChain`].
    #[must_use]
    pub fn bloom_texture_descriptor(scene: Extent2d) -> PooledTextureDescriptor {
        const MAX_BLOOM_MIPS: u32 = 6;

        let mut descriptor = PooledTextureDescriptor::target(bloom_extent(scene), Self::FORMAT);
        descriptor.mip_level_count = descriptor
            .size
            .max_mips(descriptor.dimension)
            .min(MAX_BLOOM_MIPS);
        descriptor
    }

    /// Ages cached bindings once per submission, including frames that skip this pass.
    pub fn begin_frame(&mut self) {
        if let Some(native) = &mut self.native {
            native.bindings.begin_frame();
        }
    }

    /// Records bloom and the final composite into the host's encoder.
    pub fn execute(
        &mut self,
        context: &mut RenderPassContext<'_>,
        input: PostProcessInput<'_>,
        effects: PostProcess2d,
        hdr: HdrSettings,
    ) -> Result<(), WgpuRenderError> {
        let target = context.target;
        if input.scene.extent.is_empty() || target.extent.is_empty() {
            return Err(WgpuRenderError::InvalidTarget("empty post-process extent"));
        }
        let scratch = match (effects.has_bloom(), hdr.bloom, input.bloom) {
            (false, _, _) => None,
            (true, BloomMode::Classic, Some(scratch @ BloomInput::Classic(attachments))) => {
                validate_classic_bloom(input.scene, target, attachments)?;
                Some(scratch)
            }
            (true, BloomMode::MipChain, Some(scratch @ BloomInput::MipChain(texture))) => {
                if !matches_bloom_texture(
                    texture,
                    Self::bloom_texture_descriptor(input.scene.extent),
                ) {
                    return Err(WgpuRenderError::InvalidTarget("invalid bloom mip texture"));
                }
                Some(scratch)
            }
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing scratch for the selected bloom mode",
                ));
            }
        };

        let canvas = context.frame.world_canvas();
        let viewport = canvas.map(CanvasViewport::new);
        let rect = viewport.map_or(
            [
                0.0,
                0.0,
                target.extent.width as f32,
                target.extent.height as f32,
            ],
            CanvasViewport::edges,
        );
        let clear = canvas.map_or(wgpu::Color::TRANSPARENT, |canvas| {
            premultiplied_clear_color(canvas.bar_color())
        });
        let settings = Settings::new(
            effects,
            hdr.tone_mapping,
            input.scene.extent,
            rect,
            target.format,
        );
        let uniform = context.upload_buffer(
            "nara_post_process_settings",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&settings),
        )?;

        let device = context.device;
        if self
            .native
            .as_ref()
            .is_some_and(|native| &native.device != device)
        {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| NativePostProcess::new(device));
        let scene = native.bindings.texture(device, input.scene.view);
        let uniform = native.bindings.uniform(device, &uniform);
        let bloom = scratch.map(|scratch| {
            native
                .bloom
                .get_or_insert_with(|| {
                    BloomPipelines::new(device, &native.shader, &native.bindings.layouts)
                })
                .record(
                    context,
                    &native.shader,
                    &mut native.bindings,
                    scratch,
                    [&scene, &uniform],
                    settings.bloom_radius,
                )
        });
        let composite = native
            .composites
            .entry((target.format, bloom.is_some()))
            .or_insert_with(|| {
                let (layout, entry_point) = if bloom.is_some() {
                    (
                        &native.bindings.layouts.composite_bloom,
                        "fs_composite_bloom",
                    )
                } else {
                    (&native.bindings.layouts.with_settings, "fs_composite")
                };
                FullscreenPipeline::new(
                    device,
                    &native.shader,
                    layout,
                    target.format,
                    "nara_post_composite",
                    ["vs_main", entry_point],
                    None,
                )
            });

        let mut pass = composite.begin(context.encoder, target.view, wgpu::LoadOp::Clear(clear));
        if viewport.is_none_or(|viewport| viewport.apply(&mut pass)) {
            if let Some(bloom) = &bloom {
                composite.draw(&mut pass, &[&scene, &uniform, bloom]);
            } else {
                composite.draw(&mut pass, &[&scene, &uniform]);
            }
        }
        Ok(())
    }
}

fn bloom_extent(scene: Extent2d) -> Extent2d {
    Extent2d {
        width: scene.width.div_ceil(2),
        height: scene.height.div_ceil(2),
    }
}

fn validate_classic_bloom(
    scene: RenderTargetView<'_>,
    target: RenderTargetView<'_>,
    attachments: [RenderTargetView<'_>; 2],
) -> Result<(), WgpuRenderError> {
    let extent = bloom_extent(scene.extent);
    let descriptor = PooledTextureDescriptor::target(extent, PostProcessPass::FORMAT);
    let textures = attachments.map(|attachment| attachment.view.texture());
    for (attachment, texture) in attachments.into_iter().zip(textures) {
        if attachment.extent != extent
            || attachment.format != descriptor.format
            || !matches_bloom_texture(texture, descriptor)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid classic bloom attachment",
            ));
        }
    }

    if textures[0] == textures[1]
        || textures
            .into_iter()
            .any(|texture| texture == scene.view.texture() || texture == target.view.texture())
    {
        return Err(WgpuRenderError::InvalidTarget(
            "classic bloom attachments must use distinct textures",
        ));
    }
    Ok(())
}

fn matches_bloom_texture(texture: &wgpu::Texture, descriptor: PooledTextureDescriptor) -> bool {
    let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    texture.size() == descriptor.size
        && texture.format() == descriptor.format
        && texture.dimension() == descriptor.dimension
        && texture.sample_count() == descriptor.sample_count
        && texture.mip_level_count() == descriptor.mip_level_count
        && texture.usage().contains(usage)
}

const HALF_FLOAT_MAX: f32 = 65_504.0;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Settings {
    physical_rect: [f32; 4],
    fade: [f32; 4],
    bloom_threshold: f32,
    bloom_intensity: f32,
    bloom_radius: f32,
    vignette_intensity: f32,
    vignette_smoothness: f32,
    rgb_limit: f32,
    tone_mapping: u32,
    padding: u32,
}

impl Settings {
    fn new(
        effects: PostProcess2d,
        tone_mapping: ToneMapping,
        scene: Extent2d,
        physical_rect: [f32; 4],
        format: wgpu::TextureFormat,
    ) -> Self {
        let fade = effects.screen_fade.map_or([0.0; 4], |fade| {
            let a = fade.opacity();
            [
                unit(fade.color.r) * a,
                unit(fade.color.g) * a,
                unit(fade.color.b) * a,
                a,
            ]
        });
        let bloom = effects.bloom;
        let max_radius = scene.width.max(scene.height) as f32;
        let vignette = effects.vignette;
        // Float outputs can carry the headroom of the linear scene raster.
        let rgb_limit = match format.remove_srgb_suffix() {
            wgpu::TextureFormat::Rgba8Unorm
            | wgpu::TextureFormat::Bgra8Unorm
            | wgpu::TextureFormat::Rgb10a2Unorm
            | wgpu::TextureFormat::Rgba16Unorm => 1.0,
            _ => HALF_FLOAT_MAX,
        };
        Self {
            physical_rect,
            fade,
            bloom_threshold: bloom.map_or(0.0, |bloom| nonnegative(bloom.threshold)),
            bloom_intensity: bloom.map_or(0.0, |bloom| {
                nonnegative(bloom.intensity).min(HALF_FLOAT_MAX)
            }),
            bloom_radius: bloom.map_or(0.0, |bloom| nonnegative(bloom.radius).min(max_radius)),
            vignette_intensity: vignette.map_or(0.0, |vignette| unit(vignette.intensity)),
            vignette_smoothness: vignette.map_or(0.0, |vignette| unit(vignette.smoothness)),
            rgb_limit,
            tone_mapping: tone_mapping as u32,
            padding: 0,
        }
    }
}

struct NativePostProcess {
    device: wgpu::Device,
    shader: wgpu::ShaderModule,
    bloom: Option<BloomPipelines>,
    composites: HashMap<(wgpu::TextureFormat, bool), FullscreenPipeline>,
    bindings: PostProcessBindings,
}

impl NativePostProcess {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_post_process"),
                source: wgpu::ShaderSource::Wgsl(include_str!("post_process.wgsl").into()),
            }),
            bloom: None,
            composites: HashMap::new(),
            bindings: PostProcessBindings::new(device),
        }
    }
}

/// The physical canvas rectangle and its covered pixel centers.
#[derive(Clone, Copy)]
pub struct CanvasViewport {
    edges: [f32; 4],
}

impl CanvasViewport {
    #[must_use]
    pub fn new(canvas: WorldCanvasFrame) -> Self {
        let mapping = canvas.mapping();
        let rect = mapping.content_rect();
        let scale = mapping.pixels_per_point();
        let min = rect.min.map(|point| point * scale);
        let max = rect.max.map(|point| point * scale);
        Self {
            edges: [min[0], min[1], max[0], max[1]],
        }
    }

    #[must_use]
    pub const fn edges(self) -> [f32; 4] {
        self.edges
    }

    /// Sets the viewport and scissor when the fitted canvas covers at least one pixel.
    pub fn apply(self, pass: &mut wgpu::RenderPass<'_>) -> bool {
        // Draw the integer pixel centers covered by the fractional canvas rectangle.
        let [left, top, right, bottom] = self.edges.map(|edge| (edge - 0.5).ceil().max(0.0) as u32);
        if right <= left || bottom <= top {
            return false;
        }
        let width = right - left;
        let height = bottom - top;
        pass.set_viewport(
            left as f32,
            top as f32,
            width as f32,
            height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(left, top, width, height);
        true
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use crate::gpu::GpuContext;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn classic_bloom_checks_metadata_backing_textures_and_aliases() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let format = PostProcessPass::FORMAT;
        let scene_extent = Extent2d::new(5, 3).unwrap();
        let half = Extent2d::new(3, 2).unwrap();
        let texture = |extent, usage| {
            let descriptor = PooledTextureDescriptor::target(extent, format);
            gpu.device().create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: descriptor.size,
                mip_level_count: descriptor.mip_level_count,
                sample_count: descriptor.sample_count,
                dimension: descriptor.dimension,
                format,
                usage,
                view_formats: &[],
            })
        };
        let view =
            |texture: wgpu::Texture| texture.create_view(&wgpu::TextureViewDescriptor::default());
        let attachment = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let sampled = attachment | wgpu::TextureUsages::TEXTURE_BINDING;
        let scene = RenderTargetView {
            view: &view(texture(scene_extent, sampled)),
            extent: scene_extent,
            format,
        };
        let target = RenderTargetView {
            view: &view(texture(scene_extent, attachment)),
            ..scene
        };
        let first = RenderTargetView {
            view: &view(texture(half, sampled)),
            extent: half,
            format,
        };
        let second = RenderTargetView {
            view: &view(texture(half, sampled)),
            ..first
        };
        assert!(validate_classic_bloom(scene, target, [first, second]).is_ok());

        let wrong_metadata = RenderTargetView {
            extent: scene_extent,
            ..first
        };
        let wrong_texture_size = RenderTargetView {
            view: &view(texture(scene_extent, sampled)),
            ..first
        };
        let missing_usage = RenderTargetView {
            view: &view(texture(half, attachment)),
            ..first
        };
        for invalid in [wrong_metadata, wrong_texture_size, missing_usage] {
            assert!(matches!(
                validate_classic_bloom(scene, target, [first, invalid]),
                Err(WgpuRenderError::InvalidTarget(
                    "invalid classic bloom attachment"
                ))
            ));
        }

        let aliased = RenderTargetView {
            view: &view(first.view.texture().clone()),
            ..first
        };
        assert_ne!(first.view, aliased.view);
        for (target, attachments) in [(target, [first, aliased]), (second, [first, second])] {
            assert!(matches!(
                validate_classic_bloom(scene, target, attachments),
                Err(WgpuRenderError::InvalidTarget(
                    "classic bloom attachments must use distinct textures"
                ))
            ));
        }
    }
}
