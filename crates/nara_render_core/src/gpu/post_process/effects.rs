use std::collections::HashMap;

use nara_asset::Handle;
use nara_ecs::World;

use crate::{Color, Extent2d, RenderFramePacket, RenderImage2d};

use super::{
    GraphPass, PooledTextureDescriptor, PostProcessPass, RenderPassContext, SceneComposite,
    WgpuRenderError,
    effects_2d::unit,
    pipeline::{BindingCache, FullscreenPipeline},
};

/// Fast approximate antialiasing over the destination's world raster.
/// Place this after tone mapping for display-referred edge detection.
#[derive(Default)]
pub struct Fxaa(EffectState);

impl PostProcessPass for Fxaa {
    fn begin_frame(&mut self) {
        self.0.begin_frame();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.0.record(context, pass, Effect::Fxaa)
    }

    fn clear_caches(&mut self) {
        self.0 = EffectState::default();
    }
}

/// Trilinear color grading over a display-linear RGB cube in the range from zero to one.
/// The LUT remaps straight RGB and preserves the source's alpha coverage.
pub struct ColorGrading {
    size: u32,
    texels: Box<[[u8; 4]]>,
    lut: Option<wgpu::TextureView>,
    effect: EffectState,
}

impl ColorGrading {
    /// Takes `size³` linear RGBA8 texels with red varying fastest, then green, then blue.
    /// Only the RGB channels of each texel participate in the grade.
    ///
    /// # Errors
    ///
    /// Returns an error if the side length is less than two or the texel count differs from
    /// `size³`. Planning also checks the device's 3D texture size limit.
    pub fn new(size: u32, texels: impl Into<Box<[[u8; 4]]>>) -> Result<Self, WgpuRenderError> {
        let texels = texels.into();
        if size < 2 || (size as usize).checked_pow(3) != Some(texels.len()) {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid color grading LUT cube",
            ));
        }
        Ok(Self {
            size,
            texels,
            lut: None,
            effect: EffectState::default(),
        })
    }

    fn create_lut(
        context: &mut RenderPassContext<'_>,
        side: u32,
        texels: &[[u8; 4]],
    ) -> wgpu::TextureView {
        let size = wgpu::Extent3d {
            width: side,
            height: side,
            depth_or_array_layers: side,
        };
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_color_grading_lut"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        context.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(texels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(side * 4),
                rows_per_image: Some(side),
            },
            size,
        );
        texture.create_view(&Default::default())
    }
}

impl PostProcessPass for ColorGrading {
    fn plan(
        &self,
        _: &World,
        _: &RenderFramePacket,
        _: Extent2d,
        device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if self.size > device.limits().max_texture_dimension_3d {
            return Err(WgpuRenderError::Capacity("color grading LUT cube"));
        }
        Ok(Some(Vec::new()))
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if self.effect.uses_another_device(context.device) {
            self.clear_caches();
        }
        let lut = self
            .lut
            .get_or_insert_with(|| Self::create_lut(context, self.size, &self.texels));
        self.effect.record(context, pass, Effect::ColorGrading(lut))
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.lut = None;
    }
}

/// Radially darkens the world raster without changing alpha.
pub struct Vignette {
    intensity: f32,
    smoothness: f32,
    effect: EffectState,
}

impl Vignette {
    /// Intensity controls edge darkening and smoothness controls the transition width.
    /// Both values are clamped to the range from zero to one. Zero intensity skips the pass.
    #[must_use]
    pub fn new(intensity: f32, smoothness: f32) -> Self {
        Self {
            intensity: unit(intensity),
            smoothness: unit(smoothness),
            effect: EffectState::default(),
        }
    }
}

impl PostProcessPass for Vignette {
    fn plan(
        &self,
        _: &World,
        _: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok((self.intensity > 0.0).then(Vec::new))
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.effect.record(
            context,
            pass,
            Effect::Vignette([self.intensity, self.smoothness, 0.0, 0.0]),
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
    }
}

type MaskProvider = dyn Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView>;

enum MaskSource {
    External(Box<MaskProvider>),
    FrameImage(Handle<RenderImage2d>),
}

/// Composites a premultiplied outline along Sobel edges in a supplied selection mask.
/// The red channel represents coverage in the range from zero to one. The mask matches
/// the world raster's extent, including when the destination uses a fixed world canvas.
pub struct SelectionOutline {
    source: MaskSource,
    color: [f32; 4],
    mask: Option<wgpu::TextureView>,
    effect: EffectState,
}

impl SelectionOutline {
    /// The provider returns the mask's default 2D view from the renderer's device or `None`
    /// to skip this destination. It is read during planning and recording and must return
    /// the same view for both. The backing texture is single-layer, single-mip, and
    /// single-sampled, with a floating-point sample type and `TEXTURE_BINDING` usage.
    pub fn new(
        color: Color,
        mask: impl Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView> + 'static,
    ) -> Self {
        Self::with_source(color, MaskSource::External(Box::new(mask)))
    }

    /// Reads an image rendered earlier in the same submission. Declare it as a target's
    /// `RenderTargetDependency` to run this effect on that target. The producer renders a
    /// linear mask into the red channel, typically using zero and one for binary coverage.
    #[must_use]
    pub fn from_frame_image(color: Color, image: Handle<RenderImage2d>) -> Self {
        Self::with_source(color, MaskSource::FrameImage(image))
    }

    fn with_source(color: Color, source: MaskSource) -> Self {
        let a = unit(color.a);
        Self {
            source,
            color: [unit(color.r) * a, unit(color.g) * a, unit(color.b) * a, a],
            mask: None,
            effect: EffectState::default(),
        }
    }
}

impl PostProcessPass for SelectionOutline {
    fn plan(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        extent: Extent2d,
        device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if self.color[3] == 0.0 {
            return Ok(None);
        }
        let active = match &self.source {
            MaskSource::External(mask) => {
                let Some(view) = mask(world, frame) else {
                    return Ok(None);
                };
                validate_mask(&view, extent, device)?;
                true
            }
            MaskSource::FrameImage(image) => frame.image_inputs().contains(image),
        };
        Ok(active.then(Vec::new))
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        if let MaskSource::External(mask) = &self.source {
            self.mask = mask(world, frame);
        }
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mask = match self.source {
            MaskSource::External(_) => self.mask.take(),
            MaskSource::FrameImage(image) => context.frame_image(image).cloned(),
        }
        .ok_or(WgpuRenderError::InvalidTarget("missing selection mask"))?;
        validate_mask(&mask, context.target.extent, context.device)?;
        if mask.texture() == context.target.view.texture() {
            return Err(WgpuRenderError::InvalidTarget(
                "selection mask aliases the post-process output",
            ));
        }
        self.effect.record(
            context,
            pass,
            Effect::SelectionOutline {
                mask: &mask,
                color: self.color,
            },
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.mask = None;
    }
}

fn validate_mask(
    view: &wgpu::TextureView,
    extent: Extent2d,
    device: &wgpu::Device,
) -> Result<(), WgpuRenderError> {
    let texture = view.texture();
    if texture.dimension() != wgpu::TextureDimension::D2
        || texture.width() != extent.width
        || texture.height() != extent.height
        || texture.depth_or_array_layers() != 1
        || texture.mip_level_count() != 1
        || texture.sample_count() != 1
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::TEXTURE_BINDING)
        || !matches!(
            texture.format().sample_type(None, Some(device.features())),
            Some(wgpu::TextureSampleType::Float { .. })
        )
    {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid selection mask texture",
        ));
    }
    Ok(())
}

enum Effect<'a> {
    Fxaa,
    ColorGrading(&'a wgpu::TextureView),
    Vignette([f32; 4]),
    SelectionOutline {
        mask: &'a wgpu::TextureView,
        color: [f32; 4],
    },
}

impl Effect<'_> {
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::Fxaa => ("nara_fxaa", "fs_fxaa"),
            Self::ColorGrading(_) => ("nara_color_grading", "fs_color_grading"),
            Self::Vignette(_) => ("nara_vignette", "fs_vignette"),
            Self::SelectionOutline { .. } => ("nara_selection_outline", "fs_selection_outline"),
        }
    }

    fn uses_sampler(&self) -> bool {
        matches!(self, Self::Fxaa | Self::ColorGrading(_))
    }

    fn parameters(&self) -> Option<&[f32; 4]> {
        match self {
            Self::Vignette(parameters)
            | Self::SelectionOutline {
                color: parameters, ..
            } => Some(parameters),
            _ => None,
        }
    }

    fn extra(&self) -> Option<(wgpu::BindGroupLayoutEntry, &wgpu::TextureView)> {
        use wgpu::{BindingType, ShaderStages, TextureSampleType, TextureViewDimension};
        let (binding, dimension, filterable, view) = match self {
            Self::ColorGrading(view) => (3, TextureViewDimension::D3, true, *view),
            Self::SelectionOutline { mask, .. } => (4, TextureViewDimension::D2, false, *mask),
            _ => return None,
        };
        Some((
            wgpu::BindGroupLayoutEntry {
                binding,
                visibility: ShaderStages::FRAGMENT,
                ty: BindingType::Texture {
                    sample_type: TextureSampleType::Float { filterable },
                    view_dimension: dimension,
                    multisampled: false,
                },
                count: None,
            },
            view,
        ))
    }
}

#[derive(Default)]
struct EffectState {
    native: Option<EffectGpu>,
    frame: u64,
}

impl EffectState {
    fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        if let Some(native) = &mut self.native {
            native.bindings.prune(self.frame);
        }
    }

    fn uses_another_device(&self, device: &wgpu::Device) -> bool {
        self.native
            .as_ref()
            .is_some_and(|native| &native.device != device)
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
        effect: Effect<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = pass.read(0)?.target.view;
        let device = context.device;
        if self.uses_another_device(device) {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| EffectGpu::new(device, &effect));
        let parameters = effect
            .parameters()
            .map(|data| {
                context.upload_buffer(
                    "nara_post_effect_parameters",
                    wgpu::BufferUsages::UNIFORM,
                    bytemuck::bytes_of(data),
                )
            })
            .transpose()?;
        let extra = effect.extra();
        let key = EffectBinding {
            source: source.clone(),
            parameters,
            extra: extra.map(|(_, view)| view.clone()),
        };
        let group = native.bindings.get_or_create(&key, self.frame, || {
            let mut entries = Vec::with_capacity(3);
            entries.push(wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(source),
            });
            if let Some(sampler) = &native.sampler {
                entries.push(wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                });
            }
            if let Some(buffer) = &key.parameters {
                entries.push(wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(16),
                    }),
                });
            }
            if let Some((layout, texture)) = extra {
                entries.push(wgpu::BindGroupEntry {
                    binding: layout.binding,
                    resource: wgpu::BindingResource::TextureView(texture),
                });
            }
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(effect.entry().0),
                layout: &native.layout,
                entries: &entries,
            })
        });
        native
            .pipeline
            .draw_to(context.encoder, context.target.view, &[group]);
        context.record_draw_calls(1);
        Ok(())
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct EffectBinding {
    source: wgpu::TextureView,
    parameters: Option<wgpu::Buffer>,
    extra: Option<wgpu::TextureView>,
}

struct EffectGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    sampler: Option<wgpu::Sampler>,
    pipeline: FullscreenPipeline,
    bindings: BindingCache<EffectBinding, wgpu::BindGroup>,
}

impl EffectGpu {
    fn new(device: &wgpu::Device, effect: &Effect<'_>) -> Self {
        use crate::gpu::{sampler_layout_entry, texture_layout_entry};

        let (label, fragment) = effect.entry();
        let mut entries = vec![texture_layout_entry(0)];
        let sampler = effect.uses_sampler().then(|| {
            entries.push(sampler_layout_entry(1));
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(label),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        });
        if effect.parameters().is_some() {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            });
        }
        entries.extend(effect.extra().map(|(entry, _)| entry));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(label),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(label),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_post_effects"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::POST_EFFECTS.into()),
        });
        Self {
            device: device.clone(),
            layout,
            sampler,
            pipeline: FullscreenPipeline::new(
                device,
                &shader,
                &pipeline_layout,
                SceneComposite::FORMAT,
                label,
                ["vs_main", fragment],
                None,
            ),
            bindings: BindingCache(HashMap::new()),
        }
    }
}
