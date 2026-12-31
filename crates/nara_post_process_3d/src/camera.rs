//! HDR effects driven by camera components and the graph's resolved 3D attachments.

mod kernel;
#[cfg(test)]
#[path = "../tests/unit/camera_optics.rs"]
mod tests;

use nara_core::Mat4;
use nara_ecs::{Component, World};
use nara_render_data_3d::{
    DepthOfFieldSettings, MotionBlurSettings, MotionVectors3d, SsrSettings, TaaSettings,
};

use nara_render_core::{
    Extent2d, RenderFramePacket, RenderViewId, ViewDimension, ViewportRect,
    gpu::{
        GpuCapabilitiesSummary, GpuContext, GraphPass, PooledTextureDescriptor, RenderPassContext,
        ViewFrameContext3d, WgpuRenderError,
    },
};

use kernel::{CameraUniform, Kernel, NativeKernel};
use nara_render_core::gpu::post_process::{
    HDR_SCENE_FORMAT, MOTION_VECTORS_DEMAND, PostProcessInvocation, PostProcessPass,
    PostProcessViewScope, PreparedViews, TEMPORAL_AA_DEMAND,
};

use nara_render_core::gpu::ray_tracing::ActiveRtScene;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SsrTracingBackend {
    HybridScreenAndRayQuery {
        instance_count: u32,
        blas_count: u32,
    },
    ScreenSpaceFallback {
        reason: &'static str,
    },
}

/// World-local diagnostics shared with the renderer during read-only extraction.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct SsrRuntimeStatus(Arc<Mutex<Option<SsrTracingBackend>>>);

impl SsrRuntimeStatus {
    /// Backend of the last recorded dispatch across views, or None before first use.
    pub fn backend(&self) -> Option<SsrTracingBackend> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, backend: SsrTracingBackend) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(backend);
    }
}

const SSR_STORAGE_TEXTURE_BINDINGS: u32 = 1;

fn supports_effect(
    kernel: Kernel,
    format: wgpu::TextureFormat,
    capabilities: GpuCapabilitiesSummary,
) -> bool {
    format == HDR_SCENE_FORMAT
        && (!matches!(kernel, Kernel::Ssr)
            || capabilities.supports_compute_storage_textures_count(SSR_STORAGE_TEXTURE_BINDINGS))
}

struct ViewEffect<S, const N: usize> {
    labels: [&'static str; N],
    settings: PreparedViews<S>,
    kernel: NativeKernel,
}

trait CameraEffect: Component + Copy {
    fn resolve<'a>(
        world: &'a World,
        _frame: &'a RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a Self> {
        world.get::<Self>(view.camera_entity)
    }
}
impl CameraEffect for TaaSettings {}
impl CameraEffect for MotionBlurSettings {}
impl CameraEffect for SsrSettings {
    fn resolve<'a>(
        world: &'a World,
        _: &RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a Self> {
        use nara_render_3d::{Camera, MsaaSamples};
        let settings = world.get::<Self>(view.camera_entity)?;
        let msaa = world
            .get::<Camera>(view.camera_entity)
            .and_then(Camera::pbr)
            .is_some_and(|c| c.msaa == MsaaSamples::X4);
        ssr_admitted(world, view.viewport.extent(), msaa).then_some(settings)
    }
}

// Decide before publishing surface demands or requesting a history pair. The
// graph still accounts for the exact shared slots and any other active effects.
fn ssr_admitted(world: &World, extent: Extent2d, msaa: bool) -> bool {
    use nara_render_core::gpu::{RenderMemoryBudget, RenderQualityTier};
    let budget = world
        .get_resource::<RenderMemoryBudget>()
        .copied()
        .unwrap_or_else(RenderMemoryBudget::for_target);
    if msaa
        && (!budget.allow_ssr_with_msaa
            || world.get_resource::<RenderQualityTier>() == Some(&RenderQualityTier::Low))
    {
        return false;
    }
    budget.max_active_texture_bytes.is_none_or(|limit| {
        let pixels = u64::from(extent.width) * u64::from(extent.height);
        let hdr = u64::from(HDR_SCENE_FORMAT.block_copy_size(None).unwrap());
        // AfterOpaque writers can prevent center-sample replay. Reserve the full
        // color + three reflectance MRTs, their resolves, depth and both histories.
        let samples = if msaa { 4 } else { 1 };
        let bytes = 4 * hdr * (samples + u64::from(msaa)) + 4 * samples + 2 * hdr;
        pixels.saturating_mul(bytes) <= limit
    })
}

fn ssr_mrt_supported(limits: &wgpu::Limits) -> bool {
    use nara_render_core::gpu::{PipelineRequirementsExt, PipelineTarget};
    PipelineTarget::Raster {
        colors: &[HDR_SCENE_FORMAT; 3],
        depth: None,
        samples: 1,
        vertex_buffers: 0,
    }
    .requirements(&[])
    .check_against_device(
        limits,
        wgpu::DownlevelFlags::empty(),
        wgpu::Features::empty(),
    )
    .is_ok()
}

#[test]
fn ssr_policy_precedes_surface_demand_and_recovers() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget, RenderQualityTier};
    let mut world = World::new();
    let small = Extent2d::new(320, 180).unwrap();
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::CompactTbdr,
    ));
    assert!(!ssr_admitted(&world, small, true));
    assert!(ssr_admitted(&world, small, false));
    world.insert_resource(RenderMemoryBudget::for_preset(RenderBudgetPreset::Desktop));
    world.insert_resource(RenderQualityTier::Low);
    assert!(!ssr_admitted(&world, small, true));
    world.insert_resource(RenderQualityTier::High);
    let uhd = Extent2d::new(3840, 2160).unwrap();
    assert!(!ssr_admitted(&world, uhd, true));
    assert!(ssr_admitted(&world, uhd, false));
    assert!(ssr_admitted(
        &world,
        Extent2d::new(1920, 1080).unwrap(),
        true
    ));
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(96 << 20);
    assert!(ssr_admitted(&world, small, true));
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::BalancedUma,
    ));
    assert!(!ssr_admitted(
        &world,
        Extent2d::new(2560, 1440).unwrap(),
        true
    ));
    for (targets, bytes, ok) in [(2, 32, false), (3, 23, false), (3, 24, true)] {
        assert_eq!(
            ssr_mrt_supported(&wgpu::Limits {
                max_color_attachments: targets,
                max_color_attachment_bytes_per_sample: bytes,
                ..Default::default()
            }),
            ok
        );
    }
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(1);
    assert!(!ssr_admitted(&world, small, false));
}
impl CameraEffect for DepthOfFieldSettings {
    fn resolve<'a>(
        world: &'a World,
        frame: &'a RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a Self> {
        if frame.post_process_mode() == nara_render_core::PostProcessMode::Disabled {
            return None;
        }
        match frame.view_override::<nara_render_data_3d::ResolvedAtmosphere>(view.id) {
            Some(atmosphere) => atmosphere.dof.as_ref(),
            None => world.get::<Self>(view.camera_entity),
        }
    }
}

impl<S: CameraEffect, const N: usize> ViewEffect<S, N> {
    const fn new(labels: [&'static str; N], kernel: Kernel) -> Self {
        Self {
            labels,
            settings: PreparedViews::new(),
            kernel: NativeKernel::new(kernel),
        }
    }

    fn view_scope(
        world: &World,
        frame: &RenderFramePacket,
        needs_velocity: bool,
        active: impl Fn(&S) -> bool,
    ) -> PostProcessViewScope {
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter(|view| {
                    view.dimension() == ViewDimension::ThreeD
                        && S::resolve(world, frame, view).is_some_and(&active)
                        && (!needs_velocity
                            || world
                                .get::<MotionVectors3d>(view.camera_entity)
                                .is_none_or(|value| value.enabled))
                })
                .map(|view| view.id)
                .collect(),
        )
    }
}

// Each effect follows the same graph lifecycle. Its record method owns the effect-specific work.
macro_rules! camera_pass {
    ($(#[$doc:meta])* $name:ident, $settings:ident, $active:expr, $count:literal, $kernel:ident $(+ $state:ident)?,
        $labels:pat, $inputs:expr $(, $plan:item)?) => {
        $(#[$doc])*
        pub struct $name(ViewEffect<$settings, $count> $(, $state)?);

        impl $name {
            #[must_use]
            pub const fn new($labels: [&'static str; $count]) -> Self {
                Self(ViewEffect::new($inputs, Kernel::$kernel) $(, $state::EMPTY)?)
            }
        }

        impl PostProcessPass for $name {
            #[cfg(not(target_family = "wasm"))]
            fn pipelined_transfer(&self) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
                Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
            }

            fn overwrites_viewport(&self) -> bool { true }

            fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
                let needs_velocity = self.view_demands().contains(&MOTION_VECTORS_DEMAND);
                ViewEffect::<$settings, $count>::view_scope(world, frame, needs_velocity, $active)
            }

            fn required_view_transients(&self) -> &[&'static str] {
                if matches!(Kernel::$kernel, Kernel::Taa) {
                    &self.0.labels[..$count - 1]
                } else {
                    &self.0.labels
                }
            }

            fn optional_view_transient(&self) -> Option<&'static str> {
                matches!(Kernel::$kernel, Kernel::Taa).then_some(self.0.labels[$count - 1])
            }

            fn view_demands(&self) -> &'static [&'static str] {
                match Kernel::$kernel {
                    Kernel::Taa => &[MOTION_VECTORS_DEMAND, TEMPORAL_AA_DEMAND],
                    Kernel::MotionBlur => &[MOTION_VECTORS_DEMAND],
                    Kernel::DepthOfField => &[DOF_DEMAND],
                    _ => &[],
                }
            }

            fn history_textures(&self, view: &nara_render_core::ExtractedView) -> Vec<(&'static str, PooledTextureDescriptor)> {
                let extent = view.viewport.extent();
                match Kernel::$kernel {
                    Kernel::Taa => vec![(TAA_HISTORY, PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT))],
                    Kernel::Ssr => vec![(SSR_HISTORY, ssr_storage(extent))],
                    _ => Vec::new(),
                }
            }

            $($plan)?

            fn begin_frame(&mut self) {
                self.0.settings.clear();
                self.0.kernel.begin_frame();
            }

            fn prepare_view(&mut self, world: &World, frame: &RenderFramePacket, invocation: PostProcessInvocation<'_>) {
                if let Some(value) = invocation.view.and_then(|view| $settings::resolve(world, frame, view)) {
                    self.0.settings.push(frame, invocation, *value);
                }
                $(self.1 = $state::extract(world);)?
            }

            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                graph: GraphPass<'_>,
            ) -> Result<(), WgpuRenderError> {
                if let Some(id) = context.active_view_id()
                    && let Some(&view) = context.view_frame_context_3d(id)
                {
                    let settings = self.0.settings.take(context)?;
                    let label = match Kernel::$kernel {
                        Kernel::Taa => "3d.taa",
                        Kernel::Ssr => "3d.ssr",
                        Kernel::MotionBlur => "3d.motion_blur",
                        Kernel::DepthOfField => "3d.depth_of_field",
                    };
                    context.record_scope(label, |context| {
                        self.record_view(context, graph, id, settings, view)
                    })?;
                }
                Ok(())
            }

            fn clear_caches(&mut self) {
                self.0.kernel.clear();
                $(self.1 = $state::EMPTY;)?
            }
        }
    };
}

camera_pass!(
    /// Reprojects viewport-local HDR history before tone mapping. The labels are depth and velocity.
    TaaPass,
    TaaSettings,
    |settings| settings.enabled
        && (bounded(settings.blend_factor, 0.0, 0.99) > 0.0
            || bounded(settings.sharpen_strength, 0.0, 1.0) > 0.0),
    3,
    Taa,
    [depth, velocity, reactive],
    [depth, velocity, reactive],
    fn plan_view_with_gpu(
        &self,
        _: &World,
        _: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        _: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(supports_effect(Kernel::Taa, output.format, gpu.capabilities()).then(Vec::new))
    }
);

const TAA_HISTORY: &str = "nara.taa.color";
const SSR_HISTORY: &str = "nara.ssr.virtual_image";

impl TaaPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: TaaSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let viewport = view.viewport;
        let extent = Extent2d {
            width: viewport.physical_width,
            height: viewport.physical_height,
        };
        let descriptor = PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT);
        let scene = graph.read(0)?.target.view;
        let depth = graph.read(1)?.target.view;
        let velocity = graph.read(2)?.target.view;
        let reactive = if graph.has_read(3) {
            graph.read(3)?.target.view
        } else {
            scene
        };
        let (current, previous, valid) = {
            // Lighting changes invalidate the sample, but the resident texture can stay bound.
            // The shader skips reprojection and writes the current scene as the new history.
            let [pair] = context.prepare_history_group(
                id,
                [(TAA_HISTORY, descriptor, view.temporal.reset_geometry)],
            )?;
            (
                pair.current.clone(),
                pair.prev.cloned(),
                pair.history_valid && !view.temporal.reset_lighting,
            )
        };
        let [dx, dy] = view.jitter_pixels.to_array();
        let blend = bounded(settings.blend_factor, 0.0, 0.99);
        let sharpen = bounded(settings.sharpen_strength, 0.0, 1.0);
        let uniform = CameraUniform::new(
            view,
            [
                blend,
                bounded(settings.variance_gamma, 0.0, 4.0),
                sharpen,
                0.0,
            ],
            [
                dx,
                dy,
                u8::from(valid).into(),
                u8::from(graph.has_read(3)).into(),
            ],
        );
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
        kernel.draw(
            context,
            false,
            (
                &current,
                [0, 0, extent.width, extent.height],
                crate::Coverage::Full,
            ),
            [
                scene,
                depth,
                velocity,
                previous.as_ref().unwrap_or(scene),
                reactive,
            ],
        );
        kernel.draw(
            context,
            true,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::Viewport,
            ),
            [&current, depth, velocity, scene, scene],
        );
        context.mark_history_written(id, TAA_HISTORY);
        if valid && (blend > 0.0 || sharpen > 0.0) {
            context.mark_scene_color_dejittered();
        }
        Ok(())
    }
}

const MIN_TILE_SIZE: u32 = 16;

camera_pass!(
    /// Gathers shutter-weighted motion before tone mapping. The labels are depth and velocity.
    MotionBlurPass,
    MotionBlurSettings,
    |settings| settings.enabled
        && bounded(settings.shutter_scale, 0.0, 4.0) > 0.0
        && bounded(settings.max_blur_px, 0.0, 64.0) >= 0.5,
    2,
    MotionBlur,
    [depth, velocity],
    [depth, velocity],
    fn plan_view_with_gpu(
        &self,
        _: &World,
        _: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        _: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !supports_effect(Kernel::MotionBlur, output.format, gpu.capabilities()) {
            return Ok(None);
        }
        let extent = output.size;
        let tiles = Extent2d {
            width: extent.width.div_ceil(MIN_TILE_SIZE),
            height: extent.height.div_ceil(MIN_TILE_SIZE),
        };
        Ok(Some(vec![PooledTextureDescriptor::target(
            tiles,
            wgpu::TextureFormat::Rg16Float,
        )]))
    }
);

impl MotionBlurPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: MotionBlurSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let shutter = bounded(settings.shutter_scale, 0.0, 4.0);
        let radius = bounded(settings.max_blur_px, 0.0, 64.0);
        let reset = view.temporal.reset_geometry || shutter == 0.0 || radius < 0.5;
        if reset
            && Some(view.viewport)
                != nara_render_core::ViewportRect::from_extent(view.attachment_extent)
        {
            // Partial views already preserve the previous scene through the graph seed.
            return Ok(());
        }
        let [dx, dy] = if context.scene_color_dejittered() {
            view.jitter_pixels.to_array()
        } else {
            [0.0; 2]
        };
        let tile_size = (radius.ceil() as u32).max(MIN_TILE_SIZE);
        let uniform = CameraUniform::new(
            view,
            [
                if reset { 0.0 } else { shutter },
                radius,
                settings.sample_count.clamp(2, 32) as f32,
                bounded(settings.velocity_threshold, 0.0, 64.0),
            ],
            [tile_size as f32, dx, dy, 0.0],
        );
        let scene = graph.read(0)?.target.view;
        let depth = graph.read(1)?.target.view;
        let velocity = graph.read(2)?.target.view;
        let tiles = graph.write(1)?.target.view;
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
        if reset {
            // The full-view path still writes every pixel on a camera cut, without a tile pass.
            kernel.draw(
                context,
                false,
                (
                    graph.write(0)?.target.view,
                    uniform.scissor(),
                    crate::Coverage::Viewport,
                ),
                [scene, depth, velocity, scene, scene],
            );
            return Ok(());
        }
        kernel.draw(
            context,
            true,
            (
                tiles,
                [
                    0,
                    0,
                    view.viewport.physical_width.div_ceil(tile_size),
                    view.viewport.physical_height.div_ceil(tile_size),
                ],
                crate::Coverage::Full,
            ),
            [scene, depth, velocity, scene, scene],
        );
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::Viewport,
            ),
            [scene, depth, velocity, tiles, scene],
        );
        Ok(())
    }
}

const DOF_DEMAND: &str = "nara.3d.dof.resolved_depth";

fn dof_active(settings: &DepthOfFieldSettings) -> bool {
    settings.enabled && bounded(settings.max_blur_px, 0.0, 48.0) >= 0.5
}

pub(super) const DOF_DIAGNOSTICS: nara_render_3d::DepthEffectDiagnostics =
    nara_render_3d::DepthEffectDiagnostics {
        demand: DOF_DEMAND,
        requested: |world, frame, view| {
            DepthOfFieldSettings::resolve(world, frame, view).is_some_and(dof_active)
        },
        missing_inputs: warn_dof_inputs,
    };

camera_pass!(
    /// Gathers near- and far-field HDR bokeh before tone mapping. The label is resolved depth.
    DepthOfFieldPass,
    DepthOfFieldSettings,
    dof_active,
    1,
    DepthOfField,
    [depth],
    [depth],
    fn plan_view_with_gpu(
        &self,
        _: &World,
        _: &RenderFramePacket,
        output: PooledTextureDescriptor,
        _: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !DOF_DIAGNOSTICS.inputs_available(output.format == HDR_SCENE_FORMAT, true) {
            return Ok(None);
        }
        Ok(invocation.view.map(|view| {
            let extent = view.viewport.extent();
            let half = Extent2d {
                width: extent.width.div_ceil(2),
                height: extent.height.div_ceil(2),
            };
            let layer = PooledTextureDescriptor::target(half, HDR_SCENE_FORMAT);
            vec![
                layer,
                layer,
                PooledTextureDescriptor::target(half, wgpu::TextureFormat::Rg16Float),
                layer,
                layer,
            ]
        }))
    }
);

#[cfg(test)]
static DOF_WARNING_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static DOF_WARNING: std::sync::Once = std::sync::Once::new();

fn warn_dof_inputs() {
    DOF_WARNING.call_once(|| {
        #[cfg(test)]
        DOF_WARNING_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
            severity: nara_core::DiagnosticSeverity::Warning,
            code: Some("dof_missing_inputs".into()),
            message:
                "Depth of field requires HDR scene color and resolved depth from the same view."
                    .into(),
            location: None,
        })
    });
}

fn coc_radius_scale(
    projection: Mat4,
    viewport: ViewportRect,
    focal_length: f32,
    focus: f32,
    f_stop: f32,
) -> f32 {
    let sensor_height = 2.0 * focal_length / projection.y_axis.y;
    let pixels_per_meter =
        if projection.z_axis.w != 0.0 && sensor_height.is_finite() && sensor_height > 0.0 {
            viewport.physical_height as f32 / sensor_height
        } else {
            viewport.physical_width as f32 / 0.036
        };
    // Convert the thin-lens circle's diameter in meters to a radius in physical pixels.
    focal_length * focal_length * pixels_per_meter / (2.0 * f_stop * (focus - focal_length))
}

fn tilt_parameters(
    settings: DepthOfFieldSettings,
    hook: Option<(nara_render_data::TiltShiftHook, f32)>,
) -> ([f32; 4], [f32; 2], f32) {
    let finite = |x: f32, fallback| if x.is_finite() { x } else { fallback };
    let height = bounded(settings.focus_band_height, 0.0, 1.0);
    let (center, half_width, feather, weight) = if height > 0.0 {
        (
            finite(settings.focus_band_center_y, 0.5).clamp(0.0, 1.0),
            height * 0.5,
            0.35,
            1.0,
        )
    } else if let Some((hook, weight)) = hook.filter(|(h, _)| h.is_valid()) {
        (
            hook.center_y,
            hook.half_width.clamp(0.0, 1.0),
            hook.feather,
            bounded(weight, 0.0, 1.0),
        )
    } else {
        (0.5, 0.0, 0.35, 0.0)
    };
    let angle = finite(settings.tilt_angle_radians, 0.0).clamp(-1.2, 1.2);
    let scales =
        [settings.near_blur_scale, settings.far_blur_scale].map(|x| finite(x, 1.0).clamp(0.0, 4.0));
    ([angle, center, half_width, feather], scales, weight)
}

impl DepthOfFieldPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: DepthOfFieldSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let (Ok(color), Ok(depth)) = (graph.read(0), graph.read(1)) else {
            warn_dof_inputs();
            return Ok(());
        };
        if color.target.format != HDR_SCENE_FORMAT || !depth.target.format.is_depth_stencil_format()
        {
            warn_dof_inputs();
            return Ok(());
        }
        let radius = bounded(settings.max_blur_px, 0.0, 48.0);
        let focal_length = bounded(settings.focal_length_mm, 1.0, 1000.0) * 0.001;
        let focus = bounded(settings.focus_distance, focal_length + 0.001, 1e8);
        let f_stop = bounded(settings.aperture_f_stop, 0.5, 128.0);
        let scale = coc_radius_scale(view.projection, view.viewport, focal_length, focus, f_stop);
        let [dx, dy] = if context.scene_color_dejittered() {
            view.jitter_pixels.to_array()
        } else {
            [0.0; 2]
        };
        let hook = context
            .frame
            .view_override::<nara_render_data_3d::ResolvedAtmosphere>(id)
            .and_then(|a| Some((a.tilt_shift?, a.tilt_shift_weight)));
        let (tilt, [near, far], weight) = tilt_parameters(settings, hook);
        let mut uniform =
            CameraUniform::new(view, [focus, scale, radius, weight], [dx, dy, near, far]);
        uniform.tilt = tilt;
        let scene = color.target.view;
        let depth = depth.target.view;
        let layers = [graph.write(1)?.target.view, graph.write(2)?.target.view];
        let radii = graph.write(3)?.target.view;
        let gathered = [graph.write(4)?.target.view, graph.write(5)?.target.view];
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
        kernel.draw_layers(
            context,
            [layers[0], layers[1], radii],
            [scene, depth, scene, scene, scene],
        );
        kernel.draw_layers(
            context,
            gathered,
            [scene, depth, layers[0], layers[1], radii],
        );
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::Viewport,
            ),
            [scene, depth, gathered[0], gathered[1], scene],
        );
        Ok(())
    }
}

camera_pass!(
    /// Replaces environment specular on SSR hits using depth, normal and roughness,
    /// Fresnel and reflection weight, and environment specular with anisotropic spread.
    SsrPass,
    SsrSettings,
    SsrSettings::is_active,
    4,
    Ssr + SsrInputs,
    labels,
    labels,
    fn plan_view_with_gpu(
        &self,
        _: &World,
        _: &RenderFramePacket,
        output: PooledTextureDescriptor,
        gpu: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        if !supports_effect(Kernel::Ssr, output.format, gpu.capabilities())
            || !ssr_mrt_supported(&gpu.device().limits())
        {
            return Ok(None);
        }
        Ok(invocation.view.map(|_| Vec::new()))
    }
);

fn ssr_storage(extent: Extent2d) -> PooledTextureDescriptor {
    let mut descriptor = PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT);
    descriptor.usage |= wgpu::TextureUsages::STORAGE_BINDING;
    descriptor
}

struct SsrInputs {
    scene: Option<ActiveRtScene>,
    status: Option<SsrRuntimeStatus>,
}

impl SsrInputs {
    const EMPTY: Self = Self {
        scene: None,
        status: None,
    };

    fn extract(world: &World) -> Self {
        Self {
            scene: world.get_resource::<ActiveRtScene>().cloned(),
            status: world.get_resource::<SsrRuntimeStatus>().cloned(),
        }
    }
}

impl SsrPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: SsrSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let cutoff = bounded(settings.roughness_cutoff, 0.0, 1.0);
        let intensity = bounded(settings.intensity, 0.0, 8.0);
        let distance = bounded(settings.max_distance, 0.0, 1e5);
        let extent = view.viewport.extent();
        let (current, previous, valid) = {
            let [pair] = context.prepare_history_group(
                id,
                [(
                    SSR_HISTORY,
                    ssr_storage(extent),
                    view.temporal.reset_geometry || view.temporal.reset_lighting,
                )],
            )?;
            (pair.current.clone(), pair.prev.cloned(), pair.history_valid)
        };
        let gpu = context.gpu_context();
        let rt = if !gpu.supports_inline_ray_query() {
            Err("inline ray queries unavailable on this device")
        } else {
            self.1
                .scene
                .as_ref()
                .ok_or("no active ray tracing scene")
                .and_then(|active| {
                    active
                        .snapshot(gpu.epoch())
                        .ok_or("empty scene or mismatched GPU epoch")
                })
        };
        let mut uniform = CameraUniform::new(
            view,
            [
                settings.max_steps.clamp(1, 128) as f32,
                bounded(settings.thickness, 0.0001, distance.max(0.0001)),
                distance,
                cutoff,
            ],
            [intensity, f32::from(valid), 0.0, 0.0],
        );
        if rt.is_ok() {
            // Use the captured camera basis to avoid cancellation far from the origin.
            let pose = context
                .active_view()
                .and_then(|v| v.mapping_3d())
                .and_then(|m| m.world_to_view_normal_matrix())
                .map(|m| Mat4::from_mat3(m.transpose()))
                .unwrap_or_else(|| {
                    (view.inv_view_proj.as_dmat4() * view.projection.as_dmat4()).as_mat4()
                });
            uniform.set_ssr_pose(pose, view.camera_position);
        }
        let scene = graph.read(0)?.target.view;
        let surface = graph.read(2)?.target.view;
        let material = graph.read(3)?.target.view;
        let environment = graph.read(4)?.target.view;
        let depth = graph.read(1)?.target.view;
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
        kernel.dispatch_ssr(
            context,
            extent,
            rt.as_ref().ok(),
            [
                scene,
                depth,
                surface,
                material,
                environment,
                previous.as_ref().unwrap_or(scene),
                &current,
            ],
        )?;
        if let Some(status) = &self.1.status {
            status.publish(match rt {
                Ok(scene) => SsrTracingBackend::HybridScreenAndRayQuery {
                    instance_count: scene.instance_count,
                    blas_count: scene.blas_count,
                },
                Err(reason) => SsrTracingBackend::ScreenSpaceFallback { reason },
            });
        }
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::Viewport,
            ),
            [scene, depth, surface, material, environment, &current],
        );
        context.mark_history_written(id, SSR_HISTORY);
        Ok(())
    }
}

fn bounded(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        min
    }
}
