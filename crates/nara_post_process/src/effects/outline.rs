use super::*;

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

    fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
        matches!(self.source, MaskSource::ColoredView(..))
            .then_some(nara_render_core::gpu::RenderDomain::Display)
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
        let plan = context
            .resolved_view_plan()
            .filter(|_| matches!(self.source, MaskSource::ColoredView(..)));
        let extent = plan.map_or(context.target.extent, |p| p.resolution.render_allocation);
        let jitter = plan.map_or([0.; 2], |p| p.sampling.current.jitter_pixels.to_array());
        validate_mask(&mask, extent, context.device)?;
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
                .extend(pass.read_view_indices(1).iter().flat_map(|&index| {
                    let view = &context.frame.views()[index];
                    let display = viewport_bounds(view.viewport, context.target.extent);
                    let render = plan
                        .and_then(|_| context.view_plan(view.id))
                        .map_or(display, |p| {
                            viewport_bounds(p.resolution.render_rect, extent)
                        });
                    [display, render]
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
                    jitter[0],
                    jitter[1],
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
