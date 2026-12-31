use nara_render_core::gpu::{
    GpuContext, GpuEpoch, MsaaPipelines, RenderPassContext, RenderTargetView,
};
use nara_render_data::Msaa2d;

use super::{LightingTier, SOURCE_FORMAT, canvas::CanvasView};

use crate::msaa_plan::{ColorPlan2d, MSAA_SAMPLES};

impl super::ViewLighting {
    pub(super) fn plan_color(
        &self,
        format: wgpu::TextureFormat,
        load: nara_render_core::ViewLoadOp,
        isolated: bool,
        native: &super::NativeScene,
    ) -> ColorPlan2d {
        let plan = ColorPlan2d::select(
            self.sample_count(format),
            load,
            isolated,
            self.canvas,
            self.projections.splits_passes(native.backend),
            native.gpu.transient_saves_memory(),
        );
        self.color_plan.set(Some(plan));
        plan
    }
}

/// Reason a view requested four samples and rendered at one sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsaaDowngrade2d {
    CanvasGroup,
    Stencil,
    BackBufferCopy,
    LightingTier,
    HdrFormat,
}

/// Effective raster settings for one 2D view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewRasterDiagnostics2d {
    pub sample_count: u32,
    pub msaa_downgrade: Option<MsaaDowngrade2d>,
    /// Analytical lighting uses the reduced light budget and hard geometry shadows.
    pub raster_lighting: bool,
    /// The device could only run the emergency unlit path.
    pub unlit_fallback: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) enum ViewMsaa {
    #[default]
    Off,
    X4,
    Downgraded(MsaaDowngrade2d),
}

impl ViewMsaa {
    pub(super) fn select(
        requested: Msaa2d,
        canvas: Option<&CanvasView>,
        tier: LightingTier,
        supported: bool,
    ) -> Self {
        if !matches!(requested, Msaa2d::X4) {
            return Self::Off;
        }
        if let Some(canvas) = canvas {
            if canvas.depth > 0 {
                return Self::Downgraded(MsaaDowngrade2d::CanvasGroup);
            }
            if canvas.stencil {
                return Self::Downgraded(MsaaDowngrade2d::Stencil);
            }
            if !canvas.copies.is_empty() {
                return Self::Downgraded(MsaaDowngrade2d::BackBufferCopy);
            }
        }
        if tier != LightingTier::Tiled {
            Self::Downgraded(MsaaDowngrade2d::LightingTier)
        } else if supported {
            Self::X4
        } else {
            Self::Downgraded(MsaaDowngrade2d::HdrFormat)
        }
    }

    pub(super) fn for_format(self, format: wgpu::TextureFormat) -> Self {
        if matches!(self, Self::X4) && format != SOURCE_FORMAT {
            Self::Downgraded(MsaaDowngrade2d::HdrFormat)
        } else {
            self
        }
    }

    pub(super) const fn sample_count(self) -> u32 {
        if matches!(self, Self::X4) {
            MSAA_SAMPLES
        } else {
            1
        }
    }

    pub(super) fn diagnostic(self, tier: LightingTier) -> ViewRasterDiagnostics2d {
        ViewRasterDiagnostics2d {
            sample_count: self.sample_count(),
            msaa_downgrade: match self {
                Self::Downgraded(reason) => Some(reason),
                _ => None,
            },
            raster_lighting: tier == LightingTier::Raster,
            unlit_fallback: tier == LightingTier::Unlit,
        }
    }
}

pub(super) fn hdr_support(gpu: &GpuContext) -> (bool, bool) {
    use crate::gpu::admission::{blendable, raster};
    let hdr = |samples| {
        raster(&[SOURCE_FORMAT], None, samples)
            .admit(gpu, "nara.2d.hdr", &[])
            .is_ok()
    };
    let blendable = gpu.linear_scene_format() == Some(SOURCE_FORMAT)
        && hdr(1)
        && blendable(gpu, SOURCE_FORMAT).is_ok();
    let multisampled = blendable && gpu.supports_msaa_4x(&[SOURCE_FORMAT]) && hdr(MSAA_SAMPLES);
    (blendable, multisampled)
}

#[derive(Default)]
pub(super) struct ViewMsaaPipelines(Option<(GpuEpoch, MsaaPipelines)>);

impl ViewMsaaPipelines {
    pub(super) fn begin_frame(&mut self) {
        if let Some((_, pipelines)) = &mut self.0 {
            pipelines.begin_frame();
        }
    }

    pub(super) fn get(&mut self, ctx: &RenderPassContext<'_>) -> &mut MsaaPipelines {
        if self
            .0
            .as_ref()
            .is_some_and(|(epoch, _)| *epoch != ctx.epoch)
        {
            self.0 = None;
        }
        &mut self
            .0
            .get_or_insert_with(|| {
                let mut pipelines = MsaaPipelines::new(ctx.device, ctx.pipeline_cache());
                pipelines.begin_frame();
                (ctx.epoch, pipelines)
            })
            .1
    }
}

pub(super) fn resolve(
    encoder: &mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
    source: RenderTargetView<'_>,
    destination: RenderTargetView<'_>,
) {
    drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("nara_2d_msaa_resolve"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: source.view,
            depth_slice: None,
            resolve_target: Some(destination.view),
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Load,
                store: wgpu::StoreOp::Discard,
            },
        })],
        ..Default::default()
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_msaa_requires_tiled_lighting_and_resolvable_hdr() {
        let select = |tier, supported| ViewMsaa::select(Msaa2d::X4, None, tier, supported);
        let hdr = select(LightingTier::Tiled, true).diagnostic(LightingTier::Tiled);
        assert_eq!(hdr.sample_count, 4);
        assert_eq!(hdr.msaa_downgrade, None);

        let ldr = select(LightingTier::Tiled, true)
            .for_format(wgpu::TextureFormat::Rgba8Unorm)
            .diagnostic(LightingTier::Tiled);
        assert_eq!(ldr.sample_count, 1);
        assert_eq!(ldr.msaa_downgrade, Some(MsaaDowngrade2d::HdrFormat));
        assert!(matches!(
            select(LightingTier::Tiled, false),
            ViewMsaa::Downgraded(MsaaDowngrade2d::HdrFormat)
        ));

        let raster = select(LightingTier::Raster, true).diagnostic(LightingTier::Raster);
        assert_eq!(raster.sample_count, 1);
        assert_eq!(raster.msaa_downgrade, Some(MsaaDowngrade2d::LightingTier));
        assert!(raster.raster_lighting);
    }

    #[test]
    fn view_msaa_downgrades_canvas_groups_stencil_and_back_buffer_copies() {
        let mut canvas = CanvasView::default();
        let select = |canvas: &CanvasView| {
            ViewMsaa::select(Msaa2d::X4, Some(canvas), LightingTier::Tiled, true)
        };
        assert!(matches!(select(&canvas), ViewMsaa::X4));
        canvas.depth = 1;
        assert!(matches!(
            select(&canvas),
            ViewMsaa::Downgraded(MsaaDowngrade2d::CanvasGroup)
        ));
        canvas.depth = 0;
        canvas.stencil = true;
        assert!(matches!(
            select(&canvas),
            ViewMsaa::Downgraded(MsaaDowngrade2d::Stencil)
        ));
        canvas.stencil = false;
        canvas.copies.push(crate::sprite::PainterOrder {
            layer: 0,
            z: 0.0,
            sort_key: 0,
            sort_y: 0.0,
        });
        assert!(matches!(
            select(&canvas),
            ViewMsaa::Downgraded(MsaaDowngrade2d::BackBufferCopy)
        ));
    }
}
