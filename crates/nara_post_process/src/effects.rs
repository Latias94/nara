use std::collections::HashMap;

use nara_asset::{
    AssetResolver, Handle,
    image::{ImageAsset, ImageContentHash},
};
use nara_ecs::World;

use nara_render_core::{
    Color, Extent2d, ExtractedView, RenderFramePacket, RenderImage2d, RenderViewId, ViewDimension,
    ViewportRect,
    gpu::{
        BindGroupKind, BindingCache, ColorGradingSettings, FxaaSettings, GpuAllocationId,
        GraphPass, LutDomain, PooledTextureDescriptor, PostProcessInvocation, PostProcessPass,
        PostProcessViewScope, RenderPassContext, WgpuRenderError, bind_group_with_kind, binding,
        post_process::{FullscreenPipeline, HDR_SCENE_FORMAT, PreparedViews, buffer_layout},
        sampler_layout_entry, texture_layout_entry,
    },
};
use nara_render_settings::scene_effects::{finite_or, unit};

macro_rules! view_scope_methods {
    ($description:literal) => {
        #[doc = $description]
        #[must_use]
        pub fn with_view_scope(mut self, scope: PostProcessViewScope) -> Self {
            self.set_view_scope(scope);
            self
        }

        /// Selects the target or viewports to process on subsequent frames.
        pub fn set_view_scope(&mut self, scope: PostProcessViewScope) {
            self.scope = scope;
        }
    };
}

fn cameras(
    frame: &RenderFramePacket,
    active: impl Fn(&ExtractedView) -> bool,
) -> PostProcessViewScope {
    PostProcessViewScope::Views(
        frame
            .views()
            .iter()
            .filter(|view| active(view))
            .map(|view| view.id)
            .collect(),
    )
}

/// Fast approximate anti-aliasing pass configured by per-camera [`FxaaSettings`].
#[derive(Default)]
pub struct Fxaa {
    settings: PreparedViews<FxaaSettings>,
    effect: EffectState,
}

impl PostProcessPass for Fxaa {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }

    fn overwrites_viewport(&self) -> bool {
        true
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        cameras(frame, |view| {
            world
                .get::<FxaaSettings>(view.camera_entity)
                .is_some_and(|settings| {
                    settings.enabled && finite_or(settings.max_span_px, 8.0) > 0.0
                })
        })
    }

    fn begin_frame(&mut self) {
        self.settings.clear();
        self.effect.begin_frame();
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        let settings = invocation
            .view
            .and_then(|view| world.get::<FxaaSettings>(view.camera_entity))
            .copied()
            .unwrap_or_default();
        self.settings.push(frame, invocation, settings);
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        let settings = self.settings.take(context)?;
        self.effect.record(
            context,
            source,
            Effect::Fxaa([
                unit(settings.edge_threshold).max(0.0001),
                unit(settings.edge_threshold_min).max(0.0001),
                finite_or(settings.max_span_px, 8.0).clamp(1.0, 16.0),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
            ]),
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
    }
}

/// Color grading and 3D LUT pass configured by per-camera [`ColorGradingSettings`].
#[derive(Default)]
pub struct ColorGrading {
    prepared: PreparedViews<GradingInput>,
    luts: HashMap<LutKey, (GradingLut, (u64, u64))>,
    lut_use: u64,
    effect: EffectState,
}

struct GradingInput {
    settings: ColorGradingSettings,
    images: [Option<ImageAsset>; 2],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LutKey {
    Empty,
    Editable(u32, Option<RenderViewId>),
    Resident(u32, ImageContentHash),
}

struct GradingLut {
    view: wgpu::TextureView,
    uploaded: Option<ImageContentHash>,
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
            view: texture.create_view(&Default::default()),
            uploaded: None,
        }
    }

    fn upload(&mut self, context: &mut RenderPassContext<'_>, image: &ImageAsset) {
        let hash = image.content_hash();
        if self.uploaded == Some(hash) {
            return;
        }
        let Some(pixels) = image.try_resident_base_pixels() else {
            return;
        };
        let texture = self.view.texture();
        let side = texture.width();
        context.write_texture(
            texture.as_image_copy(),
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(side * 4),
                rows_per_image: Some(side),
            },
            texture.size(),
        );
        self.uploaded = Some(hash);
    }
}

impl ColorGrading {
    const MAX_CACHED_LUTS: usize = 32;

    fn resolve_lut_image(
        world: &World,
        lut: Option<&nara_render_core::gpu::ColorGradingLut>,
    ) -> Option<ImageAsset> {
        let lut = lut?;
        AssetResolver::resolve(world, Some(lut.image()))
            .value
            .filter(|image| lut.accepts(image))
            .cloned()
    }

    fn trim_luts(&mut self, max: usize) {
        while self.luts.len() > max {
            let Some((&oldest, _)) = self
                .luts
                .iter()
                .filter(|(_, (_, (used_frame, _)))| *used_frame != self.effect.frame)
                .min_by_key(|(_, (_, used))| *used)
            else {
                // Every remaining LUT is needed by the submission currently being encoded.
                break;
            };
            let (evicted, _) = self.luts.remove(&oldest).unwrap();
            if let Some(native) = &mut self.effect.native {
                native
                    .bindings
                    .retain(|key| !key.extra.contains(&evicted.view));
            }
        }
    }

    fn lut_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        input: &GradingInput,
        index: usize,
    ) -> (wgpu::TextureView, f32) {
        let configured = if index == 0 {
            &input.settings.lut
        } else {
            &input.settings.secondary_lut
        };
        let image = input.images[index].as_ref().filter(|image| {
            image.extent().width <= context.device.limits().max_texture_dimension_3d
        });
        let lut = configured.as_ref().filter(|_| image.is_some());
        let side = lut.map_or(1, |lut| lut.size());
        let key = match image {
            None => LutKey::Empty,
            // A standalone LUT supports in-place hot editing. Keep blend sources immutable
            // so multiple cameras and pairs can share their uploads within a submission.
            Some(_) if input.settings.secondary_lut.is_none() => {
                LutKey::Editable(side, context.active_view_id())
            }
            Some(image) => LutKey::Resident(side, image.content_hash()),
        };
        let domain = lut.map_or(0.0, |lut| 1.0 + f32::from(lut.domain == LutDomain::Srgb));
        let frame = self.effect.frame;
        let has_image = image.is_some();
        if !self.luts.contains_key(&key) {
            self.trim_luts(Self::MAX_CACHED_LUTS - 1);
        }
        self.lut_use += 1;
        let (resident, used) = self
            .luts
            .entry(key)
            .or_insert_with(|| (GradingLut::new(context, side), (0, 0)));
        *used = (frame, self.lut_use);
        if let Some(image) = input.images[index].as_ref().filter(|_| has_image) {
            resident.upload(context, image);
        }
        (resident.view.clone(), domain)
    }
}

fn grading_settings(
    world: &World,
    frame: &RenderFramePacket,
    view: &ExtractedView,
) -> ColorGradingSettings {
    let mut settings = world
        .get::<ColorGradingSettings>(view.camera_entity)
        .cloned()
        .unwrap_or_default();
    if let Some(resolved) = frame.view_override::<ColorGradingSettings>(view.id) {
        settings.tint = resolved.tint;
        settings.exposure = resolved.exposure;
        settings.lut.clone_from(&resolved.lut);
        settings.secondary_lut.clone_from(&resolved.secondary_lut);
        settings.lut_blend = resolved.lut_blend;
        settings.lut_identity_mix = resolved.lut_identity_mix;
    }
    settings
}

impl PostProcessPass for ColorGrading {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }

    fn overwrites_viewport(&self) -> bool {
        true
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        cameras(frame, |view| {
            let settings = grading_settings(world, frame, view);
            settings.enabled
                && (settings.lut.is_some()
                    || settings.secondary_lut.is_some()
                    || finite_or(settings.exposure, 0.0) != 0.0
                    || finite_or(settings.contrast, 1.0) != 1.0
                    || finite_or(settings.saturation, 1.0) != 1.0
                    || finite_or(settings.temperature, 0.0) != 0.0
                    || finite_or(settings.tint, 0.0) != 0.0)
        })
    }

    fn begin_frame(&mut self) {
        self.prepared.clear();
        self.effect.frame = self.effect.frame.saturating_add(1);
        self.trim_luts(Self::MAX_CACHED_LUTS);
        if let Some(native) = &mut self.effect.native {
            native
                .bindings
                .retain(|key| key.allocations.iter().flatten().all(|id| id.is_live()));
        }
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        let settings = invocation
            .view
            .map(|view| grading_settings(world, frame, view))
            .unwrap_or_default();
        let images = [&settings.lut, &settings.secondary_lut]
            .map(|lut| Self::resolve_lut_image(world, lut.as_ref()));
        self.prepared
            .push(frame, invocation, GradingInput { settings, images });
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        if self.effect.uses_another_device(context.device) {
            self.clear_caches();
        }
        let input = self.prepared.take(context)?;
        let (primary, primary_domain) = self.lut_view(context, &input, 0);
        let (secondary, secondary_domain) = if input.images[1].is_some() {
            self.lut_view(context, &input, 1)
        } else {
            (primary.clone(), 0.0)
        };
        let settings = &input.settings;
        self.effect.record(
            context,
            source,
            Effect::ColorGrading {
                luts: [&primary, &secondary],
                source_id: pass.read_residency(0),
                parameters: [
                    finite_or(settings.exposure, 0.0).clamp(-16.0, 16.0).exp2(),
                    finite_or(settings.contrast, 1.0).clamp(0.0, 4.0),
                    finite_or(settings.saturation, 1.0).clamp(0.0, 4.0),
                    settings.lut_blend_weight(),
                    finite_or(settings.temperature, 0.0).clamp(-1.0, 1.0),
                    finite_or(settings.tint, 0.0).clamp(-1.0, 1.0),
                    primary_domain,
                    // -1 explicitly selects identity mixing. Zero still means unavailable.
                    if settings.lut_identity_mix && settings.secondary_lut.is_none() {
                        -1.0
                    } else {
                        secondary_domain
                    },
                ],
            },
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.luts.clear();
    }
}

#[cfg(not(target_family = "wasm"))]
type MaskProvider = dyn Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView> + Send;
#[cfg(target_family = "wasm")]
type MaskProvider = dyn Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView>;

enum MaskSource {
    External(Box<MaskProvider>),
    FrameImage(Handle<RenderImage2d>),
    View([&'static str; 1]),
    ColoredView([&'static str; 1], fn(&World, &ExtractedView) -> f32),
}

/// Composites a premultiplied outline along Sobel edges in a supplied selection mask.
/// The red channel represents coverage in the range from zero to one. The mask matches
/// the world raster's extent, including when the destination uses a fixed world canvas.
pub struct SelectionOutline {
    source: MaskSource,
    color: [f32; 4],
    prepared: PreparedViews<(Option<wgpu::TextureView>, f32)>,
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
        mask: impl Fn(&World, &RenderFramePacket) -> Option<wgpu::TextureView>
        + nara_render_core::gpu::post_process::MaybeSend
        + 'static,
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

    /// Composites outlines from a premultiplied color mask, sampling the width from each camera.
    /// A nonpositive width disables the effect.
    #[must_use]
    pub fn from_colored_view_mask(
        label: &'static str,
        width: fn(&World, &ExtractedView) -> f32,
    ) -> Self {
        Self::with_source(Color::WHITE, MaskSource::ColoredView([label], width))
    }

    fn with_source(color: Color, source: MaskSource) -> Self {
        let mut outline = Self {
            source,
            color: [0.0; 4],
            prepared: PreparedViews::new(),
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

    view_scope_methods!(
        "Restricts mask sampling and outline output to each selected world viewport."
    );
}

impl PostProcessPass for SelectionOutline {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        if let MaskSource::ColoredView(_, width) = self.source {
            return cameras(frame, |view| {
                let selected = match &self.scope {
                    PostProcessViewScope::Target => true,
                    PostProcessViewScope::Views(ids) => ids.contains(&view.id),
                };
                selected
                    && view.dimension() == ViewDimension::ThreeD
                    && finite_or(width(world, view), 1.0) > 0.0
            });
        }
        self.scope.clone()
    }

    fn required_view_transients(&self) -> &[&'static str] {
        match &self.source {
            MaskSource::View(label) if self.color[3] > 0.0 => label,
            MaskSource::ColoredView(label, _) => label,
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
        let enabled = match self.source {
            MaskSource::ColoredView(..) => true,
            _ => self.color[3] > 0.0,
        };
        if !enabled {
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
            MaskSource::View(_) | MaskSource::ColoredView(..) => {}
        }
        Ok(Some(Vec::new()))
    }

    fn begin_frame(&mut self) {
        self.prepared.clear();
        self.effect.begin_frame();
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        let mask = match &self.source {
            MaskSource::External(provider) => provider(world, frame),
            _ => None,
        };
        let width = match (&self.source, invocation.view) {
            (MaskSource::ColoredView(_, width), Some(view)) => {
                finite_or(width(world, view), 1.0).clamp(1.0, 8.0)
            }
            _ => 1.0,
        };
        self.prepared.push(frame, invocation, (mask, width));
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        let (external, width) = self.prepared.take(context)?;
        let mask = match self.source {
            MaskSource::External(_) => external,
            MaskSource::FrameImage(image) => context.frame_image(image).cloned(),
            MaskSource::View(_) | MaskSource::ColoredView(..) => {
                Some(pass.read(1)?.target.view.clone())
            }
        }
        .ok_or(WgpuRenderError::InvalidTarget("missing selection mask"))?;
        validate_mask(&mask, context.target.extent, context.device)?;
        if mask.texture() == context.target.view.texture() {
            return Err(WgpuRenderError::InvalidTarget(
                "selection mask aliases the post-process output",
            ));
        }
        let viewports = if matches!(
            self.source,
            MaskSource::View(_) | MaskSource::ColoredView(..)
        ) {
            self.viewports.clear();
            self.viewports
                .extend(pass.read_view_indices(1).iter().map(|&index| {
                    viewport_bounds(context.frame.views()[index].viewport, context.target.extent)
                }));
            Some(OutlineViewports::upload(context, &self.viewports)?)
        } else {
            None
        };
        let [red, green, blue, alpha] = self.color;
        self.effect.record(
            context,
            source,
            Effect::SelectionOutline {
                mask: &mask,
                parameters: [
                    red,
                    green,
                    blue,
                    alpha,
                    width,
                    f32::from(matches!(self.source, MaskSource::ColoredView(..))),
                    0.0,
                    0.0,
                ],
                viewports: viewports.as_ref(),
            },
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.prepared.clear();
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
    if source.format != HDR_SCENE_FORMAT || context.target.format != HDR_SCENE_FORMAT {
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
    Fxaa([f32; 8]),
    ColorGrading {
        luts: [&'a wgpu::TextureView; 2],
        source_id: Option<GpuAllocationId>,
        parameters: [f32; 8],
    },
    SelectionOutline {
        mask: &'a wgpu::TextureView,
        parameters: [f32; 8],
        viewports: Option<&'a OutlineViewports>,
    },
}

impl Effect<'_> {
    fn entry(&self) -> (&'static str, &'static str) {
        match self {
            Self::Fxaa(_) => ("nara_fxaa", "fs_fxaa"),
            Self::ColorGrading { .. } => ("nara_color_grading", "fs_color_grading"),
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

    fn parameters(&self) -> &[f32; 8] {
        match self {
            Self::Fxaa(parameters)
            | Self::ColorGrading { parameters, .. }
            | Self::SelectionOutline { parameters, .. } => parameters,
        }
    }

    fn extra(&self) -> impl Iterator<Item = (wgpu::BindGroupLayoutEntry, &wgpu::TextureView)> {
        use wgpu::{BindingType, ShaderStages, TextureSampleType, TextureViewDimension as Dim};
        let extras = match self {
            Self::ColorGrading { luts, .. } => [
                Some((3, Dim::D3, true, luts[0])),
                Some((4, Dim::D3, true, luts[1])),
            ],
            Self::SelectionOutline { mask, .. } => [Some((7, Dim::D2, false, *mask)), None],
            _ => [None, None],
        };
        extras
            .into_iter()
            .flatten()
            .map(|(binding, dimension, filterable, view)| {
                (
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
                )
            })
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
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        if self.uses_another_device(device) {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| EffectGpu::new(device, context.pipeline_cache(), &effect));
        let (uniform, uniform_id) = context.upload_buffer_with_allocation(
            "nara_post_effect_parameters",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(effect.parameters()),
        )?;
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
        let key = EffectBinding {
            source: source.clone(),
            uniform: uniform.clone(),
            extra: effect.extra().map(|(_, view)| view.clone()).collect(),
            allocations: match effect {
                Effect::ColorGrading { source_id, .. } => [source_id, Some(uniform_id)],
                _ => [None; 2],
            },
            viewports: effect.viewports().cloned(),
            viewport_uniform: viewport_uniform.cloned(),
        };
        let group = native.bindings.get_or_create(&key, self.frame, || {
            use wgpu::BindingResource::{Buffer, Sampler, TextureView};

            let mut entries = Vec::with_capacity(6);
            entries.push(binding(0, TextureView(source)));
            if let Some(sampler) = &native.sampler {
                entries.push(binding(1, Sampler(sampler)));
            }
            entries.push(binding(
                2,
                Buffer(wgpu::BufferBinding {
                    buffer: &uniform,
                    offset: 0,
                    size: std::num::NonZeroU64::new(32),
                }),
            ));
            for (layout, texture) in effect.extra() {
                entries.push(binding(layout.binding, TextureView(texture)));
            }
            if let Some(viewports) = effect.viewports() {
                let resource = Buffer(wgpu::BufferBinding {
                    buffer: &viewports.buffer,
                    offset: 0,
                    size: Some(viewports.size),
                });
                entries.push(binding(5, resource));
            }
            if let Some(viewport) = viewport_uniform {
                entries.push(binding(6, viewport.as_entire_binding()));
            }
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                effect.entry().0,
                &native.layout,
                &entries,
            )
        });
        context.insert_debug_marker(match effect {
            Effect::Fxaa(_) => "post.fxaa",
            Effect::ColorGrading { .. } => "post.color_grading",
            Effect::SelectionOutline { .. } => "post.selection_outline",
        });
        let mut pass = context.begin_color_pass(
            effect.entry().0,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        native.pipeline.draw(&mut pass, &[group]);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct EffectBinding {
    source: wgpu::TextureView,
    uniform: wgpu::Buffer,
    extra: Vec<wgpu::TextureView>,
    allocations: [Option<GpuAllocationId>; 2],
    viewports: Option<OutlineViewports>,
    viewport_uniform: Option<wgpu::Buffer>,
}

struct EffectGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    sampler: Option<wgpu::Sampler>,
    viewport_uniforms: BindingCache<[u32; 4], wgpu::Buffer>,
    pipeline: FullscreenPipeline,
    bindings: BindingCache<EffectBinding, wgpu::BindGroup>,
}

impl EffectGpu {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        effect: &Effect<'_>,
    ) -> Self {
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
        use wgpu::BufferBindingType::{Storage, Uniform};
        let size = wgpu::BufferSize::new(16);
        entries.push(buffer_layout(2, Uniform, wgpu::BufferSize::new(32)));
        entries.extend(effect.extra().map(|(entry, _)| entry));
        if effect.viewports().is_some() {
            entries.push(buffer_layout(5, Storage { read_only: true }, size));
        }
        if effect.uses_viewport() {
            entries.push(buffer_layout(6, Uniform, size));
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
            viewport_uniforms: BindingCache::default(),
            pipeline: FullscreenPipeline::new(
                device,
                &shader,
                &pipeline_layout,
                HDR_SCENE_FORMAT,
                label,
                ["vs_main", fragment],
                None,
                cache,
            ),
            bindings: BindingCache::default(),
        }
    }
}

#[cfg(test)]
mod streamable_lut_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nara_asset::image::{
        ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags, ImageFormat,
        ImageMipLoadError, ImageMipProvider, StreamableImageDescriptor,
    };
    use nara_render_core::gpu::ColorGradingLut;

    use super::*;

    struct CountingProvider(AtomicUsize);

    impl ImageMipProvider for CountingProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                "unexpected mip {level} read"
            ))))
        }
    }

    fn streamable_lut_image(
        side: u32,
        tail_base_mip: u32,
        provider: Arc<CountingProvider>,
    ) -> ImageAsset {
        let extent = ImageExtent::new(side, side * side);
        let mip_count = extent.mip_level_count();
        let mut tail_pixels = Vec::new();
        for level in tail_base_mip..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            tail_pixels.resize(tail_pixels.len() + ext.pixel_count() as usize * 4, 255);
        }
        let descriptor = StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base_mip,
            ImageContentHash::for_streamable(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                ImageFlags::empty(),
                mip_count,
                [7; 32],
                b"lut",
            ),
            tail_pixels,
            provider,
        )
        .unwrap();
        ImageAsset::from_streamable(descriptor)
    }

    #[test]
    fn color_grading_lut_rejects_non_resident_streamable_images_cleanly() {
        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let non_resident = streamable_lut_image(16, 2, Arc::clone(&provider));
        assert!(non_resident.try_resident_base_pixels().is_none());

        // Inline construction rejects non-resident streamable LUTs immediately.
        assert!(
            ColorGradingLut::try_from_image(
                16,
                nara_asset::AssetSlot::inline(non_resident.clone()),
            )
            .is_err()
        );

        // Handle-based LUTs also reject non-resident streamable images during resolution.
        let mut world = World::new();
        let mut server = nara_asset::AssetServer::new();
        let handle_non_resident = server.reserve_anonymous::<ImageAsset>().unwrap();
        let handle_resident = server.reserve_anonymous::<ImageAsset>().unwrap();
        let resident_tail0 = streamable_lut_image(16, 0, Arc::clone(&provider));
        assert!(resident_tail0.try_resident_base_pixels().is_some());
        let mut assets = nara_asset::Assets::<ImageAsset>::default();
        assets.insert(handle_non_resident, non_resident.clone());
        assets.insert(handle_resident, resident_tail0.clone());
        world.insert_resource(assets);

        let lut_non_resident = ColorGradingLut::try_from_image(16, handle_non_resident).unwrap();
        assert!(!lut_non_resident.accepts(&non_resident));
        assert!(ColorGrading::resolve_lut_image(&world, Some(&lut_non_resident)).is_none());
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);

        let lut_resident = ColorGradingLut::try_from_image(16, handle_resident).unwrap();
        assert!(lut_resident.accepts(&resident_tail0));
        assert!(ColorGrading::resolve_lut_image(&world, Some(&lut_resident)).is_some());
        assert!(
            ColorGradingLut::try_from_image(16, nara_asset::AssetSlot::inline(resident_tail0),)
                .is_ok()
        );
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    }
}
