use std::collections::HashMap;

use nara_asset::Handle;
use nara_ecs::World;

use crate::{Color, Extent2d, RenderFramePacket, RenderImage2d, ViewportRect};

use super::{
    GraphPass, PooledTextureDescriptor, PostProcessPass, PostProcessViewScope, RenderPassContext,
    SceneComposite, WgpuRenderError,
    effects_2d::unit,
    pipeline::{BindingCache, FullscreenPipeline},
};

pub(super) type TargetFilter = dyn Fn(&RenderFramePacket) -> bool;

pub(super) fn accepts_target(filter: Option<&TargetFilter>, frame: &RenderFramePacket) -> bool {
    filter.map_or_else(|| !frame.views().is_empty(), |filter| filter(frame))
}

/// Fast approximate antialiasing over the destination's world raster.
/// Place this after tone mapping for display-referred edge detection.
#[derive(Default)]
pub struct Fxaa {
    filter: Option<Box<TargetFilter>>,
    scope: PostProcessViewScope,
    effect: EffectState,
}

impl Fxaa {
    /// Chooses destinations using their logical target and captured views.
    /// By default the effect runs only on targets with world views.
    #[must_use]
    pub fn with_target_filter(
        mut self,
        filter: impl Fn(&RenderFramePacket) -> bool + 'static,
    ) -> Self {
        self.filter = Some(Box::new(filter));
        self
    }

    /// Restricts filtering to the pixels within each selected world viewport.
    #[must_use]
    pub fn with_view_scope(mut self, scope: PostProcessViewScope) -> Self {
        self.set_view_scope(scope);
        self
    }

    pub fn set_view_scope(&mut self, scope: PostProcessViewScope) {
        self.scope = scope;
    }
}

impl PostProcessPass for Fxaa {
    fn view_scope(&self, _: &World, _: &RenderFramePacket) -> PostProcessViewScope {
        self.scope.clone()
    }

    fn plan(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(accepts_target(self.filter.as_deref(), frame).then(Vec::new))
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        self.effect.record(context, source, Effect::Fxaa);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
    }
}

/// Transfer function of the LUT coordinates and texel values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LutDomain {
    /// Interpolates sRGB-encoded texels in sRGB, then decodes the result to linear light.
    #[default]
    Srgb,
    /// Interpolates linear texels in linear light.
    Linear,
}

/// Trilinear color grading over an RGB cube in the range from zero to one.
/// The LUT remaps straight RGB and preserves the source's alpha coverage.
pub struct ColorGrading {
    size: u32,
    texels: Box<[[u8; 4]]>,
    domain: LutDomain,
    lut: Option<GradingLut>,
    filter: Option<Box<TargetFilter>>,
    scope: PostProcessViewScope,
    effect: EffectState,
}

impl ColorGrading {
    /// Takes `size³` sRGB RGBA8 texels with red varying fastest, then green, then blue.
    /// Only the RGB channels of each texel participate in the grade.
    ///
    /// # Errors
    ///
    /// Returns an error if the side length is less than two or the texel count differs from
    /// `size³`. Planning also checks the device's 3D texture size limit.
    pub fn new(size: u32, texels: impl Into<Box<[[u8; 4]]>>) -> Result<Self, WgpuRenderError> {
        let texels = texels.into();
        Self::validate_lut(size, &texels)?;
        Ok(Self {
            size,
            texels,
            domain: LutDomain::Srgb,
            lut: None,
            filter: None,
            scope: PostProcessViewScope::Target,
            effect: EffectState::default(),
        })
    }

    #[must_use]
    pub fn with_domain(mut self, domain: LutDomain) -> Self {
        self.set_domain(domain);
        self
    }

    pub fn set_domain(&mut self, domain: LutDomain) {
        self.domain = domain;
    }

    /// Chooses destinations using their logical target and captured views.
    /// By default the effect runs only on targets with world views.
    #[must_use]
    pub fn with_target_filter(
        mut self,
        filter: impl Fn(&RenderFramePacket) -> bool + 'static,
    ) -> Self {
        self.filter = Some(Box::new(filter));
        self
    }

    /// Restricts the output to selected world viewports.
    #[must_use]
    pub fn with_view_scope(mut self, scope: PostProcessViewScope) -> Self {
        self.set_view_scope(scope);
        self
    }

    pub fn set_view_scope(&mut self, scope: PostProcessViewScope) {
        self.scope = scope;
    }

    /// Replaces the LUT, reusing its GPU texture whenever the cube size is unchanged.
    /// Returns an error for the same invalid dimensions as [`Self::new`].
    pub fn set_lut(
        &mut self,
        size: u32,
        texels: impl Into<Box<[[u8; 4]]>>,
    ) -> Result<(), WgpuRenderError> {
        let texels = texels.into();
        Self::validate_lut(size, &texels)?;
        if size != self.size {
            self.lut = None;
        } else if let Some(lut) = &mut self.lut {
            lut.dirty |= self.texels != texels;
        }
        self.size = size;
        self.texels = texels;
        Ok(())
    }

    fn validate_lut(size: u32, texels: &[[u8; 4]]) -> Result<(), WgpuRenderError> {
        if size < 2 || (size as usize).checked_pow(3) != Some(texels.len()) {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid color grading LUT cube",
            ));
        }
        Ok(())
    }
}

struct GradingLut {
    device: wgpu::Device,
    view: wgpu::TextureView,
    dirty: bool,
}

impl GradingLut {
    fn new(context: &mut RenderPassContext<'_>, side: u32) -> Self {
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
            // Interpolate encoded sRGB values before decoding. An sRGB texture view would
            // decode each texel before filtering and distort even an identity LUT in shadows.
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self {
            device: context.device.clone(),
            view: texture.create_view(&Default::default()),
            dirty: true,
        }
    }

    fn upload(&mut self, context: &mut RenderPassContext<'_>, texels: &[[u8; 4]]) {
        if !self.dirty {
            return;
        }
        let texture = self.view.texture();
        let side = texture.width();
        context.write_texture(
            texture.as_image_copy(),
            bytemuck::cast_slice(texels),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(side * 4),
                rows_per_image: Some(side),
            },
            texture.size(),
        );
        self.dirty = false;
    }
}

impl PostProcessPass for ColorGrading {
    fn view_scope(&self, _: &World, _: &RenderFramePacket) -> PostProcessViewScope {
        self.scope.clone()
    }

    fn plan(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        _: Extent2d,
        device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !accepts_target(self.filter.as_deref(), frame) {
            return Ok(None);
        }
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
        let source = stock_source(context, pass)?;
        if self
            .lut
            .as_ref()
            .is_some_and(|lut| &lut.device != context.device)
        {
            self.lut = None;
        }
        let lut = self
            .lut
            .get_or_insert_with(|| GradingLut::new(context, self.size));
        lut.upload(context, &self.texels);
        let domain = if self.domain == LutDomain::Srgb {
            1.0
        } else {
            0.0
        };
        self.effect.record(
            context,
            source,
            Effect::ColorGrading {
                lut: &lut.view,
                parameters: [domain, 0.0, 0.0, 0.0],
            },
        );
        Ok(())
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
    roundness: f32,
    filter: Option<Box<TargetFilter>>,
    scope: PostProcessViewScope,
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
            roundness: 0.0,
            filter: None,
            scope: PostProcessViewScope::Target,
            effect: EffectState::default(),
        }
    }

    /// Chooses destinations using their logical target and captured views.
    /// By default the effect runs only on targets with world views.
    #[must_use]
    pub fn with_target_filter(
        mut self,
        filter: impl Fn(&RenderFramePacket) -> bool + 'static,
    ) -> Self {
        self.filter = Some(Box::new(filter));
        self
    }

    /// Centers and fits the vignette within each selected world viewport.
    #[must_use]
    pub fn with_view_scope(mut self, scope: PostProcessViewScope) -> Self {
        self.set_view_scope(scope);
        self
    }

    pub fn set_view_scope(&mut self, scope: PostProcessViewScope) {
        self.scope = scope;
    }

    /// Interpolates between a vignette fitted to the effect region and a circle in raster pixels.
    #[must_use]
    pub fn with_roundness(mut self, roundness: f32) -> Self {
        self.set_roundness(roundness);
        self
    }

    pub fn set_intensity(&mut self, intensity: f32) {
        self.intensity = unit(intensity);
    }

    pub fn set_smoothness(&mut self, smoothness: f32) {
        self.smoothness = unit(smoothness);
    }

    pub fn set_roundness(&mut self, roundness: f32) {
        self.roundness = unit(roundness);
    }
}

impl PostProcessPass for Vignette {
    fn view_scope(&self, _: &World, _: &RenderFramePacket) -> PostProcessViewScope {
        self.scope.clone()
    }

    fn plan(
        &self,
        _: &World,
        frame: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok((self.intensity > 0.0 && accepts_target(self.filter.as_deref(), frame)).then(Vec::new))
    }

    fn begin_frame(&mut self) {
        self.effect.begin_frame();
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        self.effect.record(
            context,
            source,
            Effect::Vignette([self.intensity, self.smoothness, self.roundness, 0.0]),
        );
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
    }
}

type MaskProvider = dyn Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView>;

enum MaskSource {
    External(Box<MaskProvider>),
    FrameImage(Handle<RenderImage2d>),
    View([&'static str; 1]),
}

/// Composites a premultiplied outline along Sobel edges in a supplied selection mask.
/// The red channel represents coverage in the range from zero to one. The mask matches
/// the world raster's extent, including when the destination uses a fixed world canvas.
pub struct SelectionOutline {
    source: MaskSource,
    color: [f32; 4],
    mask: Option<wgpu::TextureView>,
    scope: PostProcessViewScope,
    viewports: Vec<[u32; 4]>,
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

    /// Reads a single-sampled coverage mask from the named view-graph attachment. Outlines
    /// stay within the producer views' viewports. Destinations without the mask skip the effect.
    #[must_use]
    pub fn from_view_mask(color: Color, label: &'static str) -> Self {
        Self::with_source(color, MaskSource::View([label]))
    }

    fn with_source(color: Color, source: MaskSource) -> Self {
        let mut outline = Self {
            source,
            color: [0.0; 4],
            mask: None,
            scope: PostProcessViewScope::Target,
            viewports: Vec::new(),
            effect: EffectState::default(),
        };
        outline.set_color(color);
        outline
    }

    pub fn set_color(&mut self, color: Color) {
        let a = unit(color.a);
        self.color = [unit(color.r) * a, unit(color.g) * a, unit(color.b) * a, a];
    }

    /// Restricts mask sampling and outline output to each selected world viewport.
    #[must_use]
    pub fn with_view_scope(mut self, scope: PostProcessViewScope) -> Self {
        self.set_view_scope(scope);
        self
    }

    pub fn set_view_scope(&mut self, scope: PostProcessViewScope) {
        self.scope = scope;
    }
}

impl PostProcessPass for SelectionOutline {
    fn view_scope(&self, _: &World, _: &RenderFramePacket) -> PostProcessViewScope {
        self.scope.clone()
    }

    fn required_view_transients(&self) -> &[&'static str] {
        match &self.source {
            MaskSource::View(label) if self.color[3] > 0.0 => label,
            _ => &[],
        }
    }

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
        match &self.source {
            MaskSource::External(mask) => {
                let Some(view) = mask(world, frame) else {
                    return Ok(None);
                };
                validate_mask(&view, extent, device)?;
            }
            MaskSource::FrameImage(image) => {
                let Some(producer) = frame.explicit_image_input(*image) else {
                    return Ok(None);
                };
                if producer.extent() != extent {
                    return Err(WgpuRenderError::InvalidTarget(
                        "selection mask image extent differs from the world raster",
                    ));
                }
            }
            MaskSource::View(_) => {}
        }
        Ok(Some(Vec::new()))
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
        let source = stock_source(context, pass)?;
        let mask = match self.source {
            MaskSource::External(_) => self.mask.take(),
            MaskSource::FrameImage(image) => context.frame_image(image).cloned(),
            MaskSource::View(_) => Some(pass.read(1)?.target.view.clone()),
        }
        .ok_or(WgpuRenderError::InvalidTarget("missing selection mask"))?;
        validate_mask(&mask, context.target.extent, context.device)?;
        if mask.texture() == context.target.view.texture() {
            return Err(WgpuRenderError::InvalidTarget(
                "selection mask aliases the post-process output",
            ));
        }
        let viewports = if matches!(self.source, MaskSource::View(_)) {
            self.viewports.clear();
            self.viewports
                .extend(pass.read_view_indices(1).iter().map(|&index| {
                    viewport_bounds(context.frame.views()[index].viewport, context.target.extent)
                }));
            Some(OutlineViewports::upload(context, &self.viewports)?)
        } else {
            None
        };
        self.effect.record(
            context,
            source,
            Effect::SelectionOutline {
                mask: &mask,
                color: self.color,
                viewports: viewports.as_ref(),
            },
        );
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.mask = None;
    }
}

fn viewport_bounds(viewport: ViewportRect, extent: Extent2d) -> [u32; 4] {
    let x = viewport.physical_x;
    let y = viewport.physical_y;
    [
        x,
        y,
        x.saturating_add(viewport.physical_width).min(extent.width),
        y.saturating_add(viewport.physical_height)
            .min(extent.height),
    ]
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct OutlineViewports {
    buffer: wgpu::Buffer,
    size: wgpu::BufferSize,
}

impl OutlineViewports {
    fn upload(
        context: &mut RenderPassContext<'_>,
        viewports: &[[u32; 4]],
    ) -> Result<Self, WgpuRenderError> {
        let bytes = bytemuck::cast_slice(viewports);
        let size = wgpu::BufferSize::new(bytes.len() as u64)
            .filter(|size| size.get() <= context.device.limits().max_storage_buffer_binding_size)
            .ok_or(WgpuRenderError::Capacity("selection outline viewports"))?;
        let buffer = context.upload_buffer(
            "nara_selection_outline_viewports",
            wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        Ok(Self { buffer, size })
    }
}

fn stock_source<'a>(
    context: &RenderPassContext<'_>,
    pass: GraphPass<'a>,
) -> Result<&'a wgpu::TextureView, WgpuRenderError> {
    let source = pass.read(0)?.target;
    if source.format != SceneComposite::FORMAT || context.target.format != SceneComposite::FORMAT {
        return Err(WgpuRenderError::InvalidTarget(
            "invalid stock post-process format",
        ));
    }
    Ok(source.view)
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
    ColorGrading {
        lut: &'a wgpu::TextureView,
        parameters: [f32; 4],
    },
    Vignette([f32; 4]),
    SelectionOutline {
        mask: &'a wgpu::TextureView,
        color: [f32; 4],
        viewports: Option<&'a OutlineViewports>,
    },
}

impl Effect<'_> {
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::Fxaa => ("nara_fxaa", "fs_fxaa"),
            Self::ColorGrading { .. } => ("nara_color_grading", "fs_color_grading"),
            Self::Vignette(_) => ("nara_vignette", "fs_vignette"),
            Self::SelectionOutline {
                viewports: Some(_), ..
            } => ("nara_selection_outline_views", "fs_selection_outline_views"),
            Self::SelectionOutline { .. } => ("nara_selection_outline", "fs_selection_outline"),
        }
    }

    fn uses_sampler(&self) -> bool {
        matches!(self, Self::ColorGrading { .. })
    }

    fn uses_viewport(&self) -> bool {
        !matches!(self, Self::ColorGrading { .. })
    }

    fn parameters(&self) -> Option<&[f32; 4]> {
        match self {
            Self::Vignette(parameters)
            | Self::ColorGrading { parameters, .. }
            | Self::SelectionOutline {
                color: parameters, ..
            } => Some(parameters),
            _ => None,
        }
    }

    fn extra(&self) -> Option<(wgpu::BindGroupLayoutEntry, &wgpu::TextureView)> {
        use wgpu::{BindingType, ShaderStages, TextureSampleType, TextureViewDimension};
        let (binding, dimension, filterable, view) = match self {
            Self::ColorGrading { lut, .. } => (3, TextureViewDimension::D3, true, *lut),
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

    fn viewports(&self) -> Option<&OutlineViewports> {
        match self {
            Self::SelectionOutline { viewports, .. } => *viewports,
            _ => None,
        }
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
            native.viewport_uniforms.prune(self.frame);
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
        source: &wgpu::TextureView,
        effect: Effect<'_>,
    ) {
        let device = context.device;
        if self.uses_another_device(device) {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| EffectGpu::new(device, &effect));
        if let Some(data) = effect.parameters() {
            let uniform = native
                .uniform
                .get_or_insert_with(|| EffectUniform::new(context));
            uniform.upload(context, *data);
        }
        let viewport_uniform = if effect.uses_viewport() {
            let extent = context.target.extent;
            let bounds = context
                .active_viewport()
                .map_or([0, 0, extent.width, extent.height], |viewport| {
                    viewport_bounds(viewport, extent)
                });
            Some(
                native
                    .viewport_uniforms
                    .get_or_create(&bounds, self.frame, || {
                        // Different viewports in one submission need their own immutable bounds.
                        let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("nara_post_effect_viewport"),
                            size: 16,
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        });
                        context.write_buffer(&buffer, 0, bytemuck::bytes_of(&bounds));
                        buffer
                    }),
            )
        } else {
            None
        };
        let extra = effect.extra();
        let key = EffectBinding {
            source: source.clone(),
            extra: extra.map(|(_, view)| view.clone()),
            viewports: effect.viewports().cloned(),
            viewport_uniform: viewport_uniform.cloned(),
        };
        let group = native.bindings.get_or_create(&key, self.frame, || {
            let mut entries = Vec::with_capacity(5);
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
            if let Some(uniform) = &native.uniform {
                entries.push(wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.buffer.as_entire_binding(),
                });
            }
            if let Some((layout, texture)) = extra {
                entries.push(wgpu::BindGroupEntry {
                    binding: layout.binding,
                    resource: wgpu::BindingResource::TextureView(texture),
                });
            }
            if let Some(viewports) = effect.viewports() {
                entries.push(wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &viewports.buffer,
                        offset: 0,
                        size: Some(viewports.size),
                    }),
                });
            }
            if let Some(viewport) = viewport_uniform {
                entries.push(wgpu::BindGroupEntry {
                    binding: 6,
                    resource: viewport.as_entire_binding(),
                });
            }
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(effect.entry().0),
                layout: &native.layout,
                entries: &entries,
            })
        });
        let mut pass = context.begin_color_pass(
            effect.entry().0,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        native.pipeline.draw(&mut pass, &[group]);
        drop(pass);
        context.record_draw_calls(1);
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct EffectBinding {
    source: wgpu::TextureView,
    extra: Option<wgpu::TextureView>,
    viewports: Option<OutlineViewports>,
    viewport_uniform: Option<wgpu::Buffer>,
}

struct EffectUniform {
    buffer: wgpu::Buffer,
    uploaded: Option<[f32; 4]>,
}

impl EffectUniform {
    fn new(context: &mut RenderPassContext<'_>) -> Self {
        Self {
            buffer: context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_post_effect_parameters"),
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            uploaded: None,
        }
    }

    fn upload(&mut self, context: &mut RenderPassContext<'_>, data: [f32; 4]) {
        if self.uploaded != Some(data) {
            context.write_buffer(&self.buffer, 0, bytemuck::bytes_of(&data));
            self.uploaded = Some(data);
        }
    }
}

struct EffectGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    sampler: Option<wgpu::Sampler>,
    uniform: Option<EffectUniform>,
    viewport_uniforms: BindingCache<[u32; 4], wgpu::Buffer>,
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
        if effect.viewports().is_some() {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            });
        }
        if effect.uses_viewport() {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(16),
                },
                count: None,
            });
        }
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
            uniform: None,
            viewport_uniforms: BindingCache(HashMap::new()),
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
