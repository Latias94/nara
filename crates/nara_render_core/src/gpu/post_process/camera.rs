//! HDR effects driven by camera components and the graph's resolved 3D attachments.

mod kernel;

use nara_ecs::{Component, World};

use crate::{
    Extent2d, RenderFramePacket, RenderViewId, ViewDimension,
    gpu::{GraphPass, PooledTextureDescriptor, RenderPassContext, View3dMetadata, WgpuRenderError},
};

use super::{PostProcessPass, PostProcessViewScope, SceneComposite};
use kernel::{CameraUniform, Kernel, NativeKernel};

/// Enables temporal antialiasing on a 3D camera with resolved depth and motion vectors.
#[derive(Clone, Copy, Debug, Component, PartialEq)]
pub struct TaaSettings {
    /// History weight before luminance and motion rejection, in `0..=0.99`.
    pub blend_factor: f32,
    /// Standard deviations retained by the YCoCg neighborhood clip, in `0..=4`.
    pub variance_gamma: f32,
    /// RCAS strength in `0..=1`. Zero disables sharpening.
    pub sharpen_strength: f32,
}

impl Default for TaaSettings {
    fn default() -> Self {
        Self {
            blend_factor: 0.90,
            variance_gamma: 1.25,
            sharpen_strength: 0.25,
        }
    }
}

/// Enables depth-aware motion blur on a 3D camera.
#[derive(Clone, Copy, Debug, Component, PartialEq)]
pub struct MotionBlurSettings {
    /// Shutter duration as a multiple of the time between rendered frames.
    pub shutter_scale: f32,
    /// Maximum tail length in physical pixels, capped at 64.
    pub max_blur_px: f32,
    /// Maximum samples along the motion vector, clamped to `2..=32`.
    pub sample_count: u32,
    /// Minimum shutter-scaled displacement in physical pixels.
    pub velocity_threshold: f32,
}

impl Default for MotionBlurSettings {
    fn default() -> Self {
        Self {
            shutter_scale: 0.5,
            max_blur_px: 24.0,
            sample_count: 12,
            velocity_threshold: 0.5,
        }
    }
}

/// Enables signed thin-lens depth of field on a 3D camera, using one world unit as a meter.
#[derive(Clone, Copy, Debug, Component, PartialEq)]
pub struct DepthOfFieldSettings {
    /// Distance to the focal plane along the camera axis, in meters.
    pub focus_distance: f32,
    pub aperture_f_stop: f32,
    /// Lens focal length in millimeters. Sensor width is 36 mm.
    pub focal_length_mm: f32,
    /// Maximum circle-of-confusion radius in physical pixels, capped at 48.
    pub max_blur_px: f32,
}

impl Default for DepthOfFieldSettings {
    fn default() -> Self {
        Self {
            focus_distance: 5.0,
            aperture_f_stop: 2.8,
            focal_length_mm: 50.0,
            max_blur_px: 16.0,
        }
    }
}

/// Enables screen-space reflections on visible opaque and masked PBR surfaces.
#[derive(Clone, Copy, Debug, Component, PartialEq)]
pub struct SsrSettings {
    /// Ray steps before binary refinement, clamped to `1..=128`.
    pub max_steps: u32,
    /// Maximum view-axis separation accepted at a hit, in world units.
    pub thickness: f32,
    /// Ray length in world units.
    pub max_distance: f32,
    /// Surface roughness above which SSR contributes no light.
    pub roughness_cutoff: f32,
    /// Multiplier on reflected HDR radiance.
    pub intensity: f32,
}

impl Default for SsrSettings {
    fn default() -> Self {
        Self {
            max_steps: 64,
            thickness: 0.18,
            max_distance: 25.0,
            roughness_cutoff: 0.65,
            intensity: 1.0,
        }
    }
}

struct ViewEffect<S, const N: usize> {
    labels: [&'static str; N],
    settings: Vec<(RenderViewId, S)>,
    kernel: NativeKernel,
}

impl<S: Component + Copy, const N: usize> ViewEffect<S, N> {
    const fn new(labels: [&'static str; N], kernel: Kernel) -> Self {
        Self {
            labels,
            settings: Vec::new(),
            kernel: NativeKernel::new(kernel),
        }
    }

    fn view_scope(world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        PostProcessViewScope::Views(
            frame
                .views()
                .iter()
                .filter(|view| {
                    view.dimension() == ViewDimension::ThreeD
                        && world.get::<S>(view.camera_entity).is_some()
                })
                .map(|view| view.id)
                .collect(),
        )
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.settings.clear();
        self.settings
            .extend(frame.views().iter().filter_map(|view| {
                world
                    .get::<S>(view.camera_entity)
                    .map(|value| (view.id, *value))
            }));
    }

    fn view(&self, context: &RenderPassContext<'_>) -> Option<(RenderViewId, S, View3dMetadata)> {
        let id = context.active_view_id()?;
        let metadata = *context.view_3d_metadata(id)?;
        let (_, settings) = self.settings.iter().find(|entry| entry.0 == id)?;
        Some((id, *settings, metadata))
    }
}

// Each effect follows the same graph lifecycle. Its record method owns the effect-specific work.
macro_rules! camera_pass {
    ($(#[$doc:meta])* $name:ident, $settings:ident, $count:literal, $kernel:ident,
        $labels:pat, $inputs:expr $(, $plan:item)?) => {
        $(#[$doc])*
        pub struct $name(ViewEffect<$settings, $count>);

        impl $name {
            #[must_use]
            pub const fn new($labels: [&'static str; $count]) -> Self {
                Self(ViewEffect::new($inputs, Kernel::$kernel))
            }
        }

        impl PostProcessPass for $name {
            fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
                ViewEffect::<$settings, $count>::view_scope(world, frame)
            }

            fn required_view_transients(&self) -> &[&'static str] {
                &self.0.labels
            }

            $($plan)?

            fn begin_frame(&mut self) {
                self.0.kernel.begin_frame();
            }

            fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
                self.0.prepare(world, frame);
            }

            fn record(
                &mut self,
                context: &mut RenderPassContext<'_>,
                graph: GraphPass<'_>,
            ) -> Result<(), WgpuRenderError> {
                if let Some((id, settings, view)) = self.0.view(context) {
                    self.record_view(context, graph, id, settings, view)?;
                }
                Ok(())
            }

            fn clear_caches(&mut self) {
                self.0.kernel.clear();
            }
        }
    };
}

camera_pass!(
    /// Reprojects viewport-local HDR history before tone mapping. The labels are depth and velocity.
    TaaPass, TaaSettings, 2, Taa, [depth, velocity], [depth, velocity]
);

impl TaaPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: TaaSettings,
        view: View3dMetadata,
    ) -> Result<(), WgpuRenderError> {
        let viewport = view.viewport;
        let extent = Extent2d {
            width: viewport.physical_width,
            height: viewport.physical_height,
        };
        let descriptor = PooledTextureDescriptor::target(extent, SceneComposite::FORMAT);
        let scene = graph.read(0)?.target.view;
        let depth = graph.read(1)?.target.view;
        let velocity = graph.read(2)?.target.view;
        let (current, previous, valid) = {
            let pair = context.acquire_persistent_texture(
                id,
                "nara.taa.color",
                descriptor,
                view.temporal.history_reset,
            )?;
            (pair.current.clone(), pair.prev.cloned(), pair.history_valid)
        };
        let valid = valid && !view.temporal.history_reset;
        let [dx, dy] = view.jitter_pixels.to_array();
        let uniform = CameraUniform::new(
            view,
            [
                bounded(settings.blend_factor, 0.0, 0.99),
                bounded(settings.variance_gamma, 0.0, 4.0),
                bounded(settings.sharpen_strength, 0.0, 1.0),
                0.0,
            ],
            [dx, dy, u8::from(valid).into(), 0.0],
        );
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
        kernel.draw(
            context,
            false,
            (&current, [0, 0, extent.width, extent.height]),
            [scene, depth, velocity, previous.as_ref().unwrap_or(scene)],
        );
        kernel.draw(
            context,
            true,
            (graph.write(0)?.target.view, uniform.scissor()),
            [&current, depth, velocity, scene],
        );
        Ok(())
    }
}

const MIN_TILE_SIZE: u32 = 16;

camera_pass!(
    /// Gathers shutter-weighted motion before tone mapping. The labels are depth and velocity.
    MotionBlurPass, MotionBlurSettings, 2, MotionBlur, [depth, velocity], [depth, velocity],
    fn plan(
        &self,
        _world: &World,
        _frame: &RenderFramePacket,
        extent: Extent2d,
        _device: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let tiles = Extent2d { width: extent.width.div_ceil(MIN_TILE_SIZE), height: extent.height.div_ceil(MIN_TILE_SIZE) };
        Ok(Some(vec![PooledTextureDescriptor::target(tiles, wgpu::TextureFormat::Rg16Float)]))
    }
);

impl MotionBlurPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: MotionBlurSettings,
        view: View3dMetadata,
    ) -> Result<(), WgpuRenderError> {
        let shutter = bounded(settings.shutter_scale, 0.0, 4.0);
        let radius = bounded(settings.max_blur_px, 0.0, 64.0);
        if view.temporal.history_reset || shutter == 0.0 || radius < 0.5 {
            // The graph already seeded the view output from the input color.
            return Ok(());
        }
        let tile_size = (radius.ceil() as u32).max(MIN_TILE_SIZE);
        let uniform = CameraUniform::new(
            view,
            [
                shutter,
                radius,
                settings.sample_count.clamp(2, 32) as f32,
                bounded(settings.velocity_threshold, 0.0, 64.0),
            ],
            [tile_size as f32, 0.0, 0.0, 0.0],
        );
        let scene = graph.read(0)?.target.view;
        let depth = graph.read(1)?.target.view;
        let velocity = graph.read(2)?.target.view;
        let tiles = graph.write(1)?.target.view;
        let mut kernel = self.0.kernel.upload(context, &uniform)?;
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
            ),
            [scene, depth, velocity, scene],
        );
        kernel.draw(
            context,
            false,
            (graph.write(0)?.target.view, uniform.scissor()),
            [scene, depth, velocity, tiles],
        );
        Ok(())
    }
}

camera_pass!(
    /// Gathers near- and far-field HDR bokeh before tone mapping. The label is resolved depth.
    DepthOfFieldPass, DepthOfFieldSettings, 1, DepthOfField, [depth], [depth]
);

impl DepthOfFieldPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: DepthOfFieldSettings,
        view: View3dMetadata,
    ) -> Result<(), WgpuRenderError> {
        let radius = bounded(settings.max_blur_px, 0.0, 48.0);
        if radius < 0.5 {
            return Ok(());
        }
        let focal_length = bounded(settings.focal_length_mm, 1.0, 1000.0) * 0.001;
        let focus = bounded(settings.focus_distance, focal_length + 0.001, 1e8);
        let f_stop = bounded(settings.aperture_f_stop, 0.5, 128.0);
        // Convert the thin-lens circle's diameter in meters to a radius in physical pixels.
        let sensor = view.viewport.physical_width as f32 / (2.0 * 0.036);
        let scale = focal_length * focal_length * sensor / (f_stop * (focus - focal_length));
        let uniform = CameraUniform::new(view, [focus, scale, radius, 0.0], [0.0; 4]);
        let scene = graph.read(0)?.target.view;
        self.0.kernel.upload(context, &uniform)?.draw(
            context,
            false,
            (graph.write(0)?.target.view, uniform.scissor()),
            [scene, graph.read(1)?.target.view, scene, scene],
        );
        Ok(())
    }
}

camera_pass!(
    /// Adds PBR reflections before tone mapping. The labels are resolved depth and normals.
    SsrPass, SsrSettings, 2, Ssr, [depth, normal], [depth, normal]
);

impl SsrPass {
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: SsrSettings,
        view: View3dMetadata,
    ) -> Result<(), WgpuRenderError> {
        let cutoff = bounded(settings.roughness_cutoff, 0.0, 1.0);
        let intensity = bounded(settings.intensity, 0.0, 8.0);
        let distance = bounded(settings.max_distance, 0.0, 1e5);
        if cutoff == 0.0 || intensity == 0.0 || distance == 0.0 {
            return Ok(());
        }
        let uniform = CameraUniform::new(
            view,
            [
                settings.max_steps.clamp(1, 128) as f32,
                bounded(settings.thickness, 0.0001, distance.max(0.0001)),
                distance,
                cutoff,
            ],
            [intensity, 0.0, 0.0, 0.0],
        );
        let scene = graph.read(0)?.target.view;
        self.0.kernel.upload(context, &uniform)?.draw(
            context,
            false,
            (graph.write(0)?.target.view, uniform.scissor()),
            [
                scene,
                graph.read(1)?.target.view,
                graph.read(2)?.target.view,
                scene,
            ],
        );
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
