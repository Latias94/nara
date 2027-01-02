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
        BindGroupKind, BindingCache, ColorGradingSettings, CompositeParameters, FxaaSettings,
        GpuAllocationId, GradingSnapshot, GraphPass, LutDomain, PooledTextureDescriptor,
        PostProcessInvocation, PostProcessPass, PostProcessViewScope, RenderPassContext,
        WgpuRenderError, bind_group_with_kind, binding,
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

mod outline;
mod pipeline;
#[cfg(test)]
mod tests;

pub use outline::SelectionOutline;
use pipeline::{Effect, EffectState, OutlineViewports, viewport_bounds};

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
    fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
        Some(nara_render_core::gpu::RenderDomain::Display)
    }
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
    prepared: PreparedViews<GradingSnapshot>,
    luts: HashMap<LutKey, (GradingLut, (u64, u64))>,
    lut_use: u64,
    lut_epoch: Option<nara_render_core::gpu::GpuEpoch>,
    effect: EffectState,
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

    fn snapshot(
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) -> GradingSnapshot {
        let settings = invocation
            .view
            .map(|view| grading_settings(world, frame, view))
            .unwrap_or_default();
        let images = [&settings.lut, &settings.secondary_lut]
            .map(|lut| Self::resolve_lut_image(world, lut.as_ref()));
        GradingSnapshot { settings, images }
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
            self.effect.invalidate_texture(&evicted.view);
        }
    }

    fn check_lut_device(&mut self, context: &RenderPassContext<'_>) {
        if self.lut_epoch.is_some_and(|e| e != context.epoch)
            || self.effect.uses_another_device(context.device)
        {
            self.clear_caches();
        }
        self.lut_epoch = Some(context.epoch);
    }
    /// Resolve the retained LUT pair on the recording device. Fused instances are keyed by
    /// content so a later invocation cannot overwrite an earlier queued upload.
    pub fn prepare_fused_luts(
        &mut self,
        context: &mut RenderPassContext<'_>,
        run: &mut crate::fusion::FusedRun,
    ) -> [wgpu::TextureView; 2] {
        self.check_lut_device(context);
        let Some(input) = run.grading.as_ref() else {
            let key = LutKey::Empty;
            let (empty, used) = self
                .luts
                .entry(key)
                .or_insert_with(|| (GradingLut::new(context, 1), (0, 0)));
            used.0 = self.effect.frame;
            return [empty.view.clone(), empty.view.clone()];
        };
        let (a, primary) = self.lut_view(context, input, 0, true);
        let (b, secondary) = if input.images[1].is_some() {
            self.lut_view(context, input, 1, true)
        } else {
            (a.clone(), 0.)
        };
        run.uniform.set_grading(&input.settings, primary, secondary);
        [a, b]
    }
    fn lut_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        input: &GradingSnapshot,
        index: usize,
        immutable: bool,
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
            Some(_) if !immutable && input.settings.secondary_lut.is_none() => {
                LutKey::Editable(side, context.active_view_id())
            }
            Some(image) => LutKey::Resident(side, image.content_hash()),
        };
        let domain = lut.map_or(0.0, |lut| 1.0 + f32::from(lut.domain == LutDomain::Srgb));
        let frame = self.effect.frame;
        if !self.luts.contains_key(&key) {
            self.trim_luts(Self::MAX_CACHED_LUTS - 1);
        }
        self.lut_use = self.lut_use.saturating_add(1);
        let (resident, used) = self
            .luts
            .entry(key)
            .or_insert_with(|| (GradingLut::new(context, side), (0, 0)));
        *used = (frame, self.lut_use);
        if let Some(image) = image {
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
    fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
        Some(nara_render_core::gpu::RenderDomain::Display)
    }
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
        self.effect.retain_live_bindings();
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        self.prepared
            .push(frame, invocation, Self::snapshot(world, frame, invocation));
    }

    fn composite_parameters(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) -> Option<CompositeParameters> {
        Some(CompositeParameters::ColorGrading(
            Self::snapshot(world, frame, invocation).into(),
        ))
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let source = stock_source(context, pass)?;
        self.check_lut_device(context);
        let input = self.prepared.take(context)?;
        let (primary, primary_domain) = self.lut_view(context, &input, 0, false);
        let (secondary, secondary_domain) = if input.images[1].is_some() {
            self.lut_view(context, &input, 1, false)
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
                parameters: crate::fusion::grading_parameters(
                    settings,
                    primary_domain,
                    secondary_domain,
                ),
            },
        )
    }

    fn clear_caches(&mut self) {
        self.effect = EffectState::default();
        self.luts.clear();
        self.lut_epoch = None;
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
