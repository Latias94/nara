use fret_render::{ColorTransfer, UiSurface};
use fret_wgpu::{PassTargetKey, UiPassState, WgpuUiRenderer, ortho_projection};
use nara::{
    ecs::DetectChangesMut,
    prelude::{RenderTarget, World},
    render_core::{RenderFramePacket, RenderFrameTarget},
    render_wgpu::{RenderPass, RenderPassContext, RenderPresentationHook, WgpuRenderError, wgpu},
    window::{Window, WindowId, WindowImeState},
};

use crate::{PresentedFrame, SharedUi};

/// Native handle growth attributable to Fret recording, plus its separate upload counts.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FretFrameWork {
    pub(crate) new_buffers: isize,
    pub(crate) new_textures: isize,
    pub(crate) instance_upload_bytes: u64,
    pub(crate) atlas_upload_bytes: u64,
    pub(crate) draw_calls: u32,
}

impl FretFrameWork {
    pub(crate) fn is_steady(self) -> bool {
        self.new_buffers == 0
            && self.new_textures == 0
            && self.instance_upload_bytes == 0
            && self.atlas_upload_bytes == 0
    }
}

pub(crate) struct Overlay {
    ui: SharedUi,
    target: RenderTarget,
    gpu: Option<OverlayGpu>,
    recorded: Option<(PresentedFrame, WindowImeState)>,
    presented_window: Option<WindowId>,
    touched_layout: bool,
}

struct OverlayGpu {
    device: wgpu::Device,
    renderer: WgpuUiRenderer,
    state: UiPassState,
    prepared: Option<(u64, PassTargetKey, UiSurface)>,
}

impl OverlayGpu {
    fn new(device: &wgpu::Device) -> Self {
        let renderer = WgpuUiRenderer::new(device);
        let state = renderer.create_pass_state();
        Self {
            device: device.clone(),
            renderer,
            state,
            prepared: None,
        }
    }
}

impl Overlay {
    pub(crate) fn new(ui: SharedUi, target: RenderTarget) -> Self {
        Self {
            ui,
            target,
            gpu: None,
            recorded: None,
            presented_window: None,
            touched_layout: false,
        }
    }
}

impl RenderPass for Overlay {
    fn begin_frame(&mut self) {
        self.recorded = None;
        self.touched_layout = false;
    }

    fn abort_frame(&mut self) {
        self.recorded = None;
        if self.touched_layout {
            self.ui.borrow_mut().presented = None;
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let target = context.frame.target();
        if target.logical_id() != self.target {
            return Ok(());
        }
        let extent = context.target.extent;
        let scale = match target {
            RenderFrameTarget::Window(window) => window.resolution.scale_factor as f32,
            RenderFrameTarget::Image(_) => 1.0,
        };
        if !scale.is_finite() || scale <= 0.0 {
            return Err(WgpuRenderError::InvalidTarget(
                "Fret HUD requires a positive scale factor",
            ));
        }
        let (width, height) = (extent.width as f32 / scale, extent.height as f32 / scale);
        let surface = UiSurface::ScreenOverlay {
            width,
            height,
            scale_factor: scale,
        };

        self.touched_layout = true;
        let mut ui = self.ui.borrow_mut();
        ui.hud
            .prepare(surface)
            .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
        let before = native_counts(context.device);
        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *context.device)
        {
            self.gpu = None;
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| OverlayGpu::new(context.device));
        let format = context.target.format;
        let transfer = match format {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                ColorTransfer::Srgb
            }
            _ => ColorTransfer::Linear,
        };
        gpu.state.set_target_encoding(transfer);
        let target_key = PassTargetKey {
            color_format: format,
            depth_format: None,
            sample_count: 1,
        };
        let prepared = (ui.hud.revision(), target_key, surface);
        let (instance_upload_bytes, atlas_upload_bytes) = if gpu.prepared == Some(prepared) {
            (0, 0)
        } else {
            gpu.prepared = None;
            let stats = gpu
                .renderer
                .prepare_with_fonts(
                    &mut gpu.state,
                    context.queue,
                    ui.hud.draw_list(),
                    target_key,
                    surface,
                    |font| ui.hud.font(font),
                )
                .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
            gpu.prepared = Some(prepared);
            (stats.instance_upload_bytes, stats.atlas_upload_bytes)
        };
        {
            let mut pass = context.begin_color_pass("fret.hud", wgpu::LoadOp::Load);
            gpu.renderer
                .render(&gpu.state, &mut pass, ortho_projection(width, height));
        }
        let after = native_counts(context.device);
        let work = FretFrameWork {
            new_buffers: (after.0 - before.0).max(0),
            new_textures: (after.1 - before.1).max(0),
            instance_upload_bytes,
            atlas_upload_bytes,
            draw_calls: gpu.state.last_stats().draw_calls,
        };
        ui.last_work = work;
        if let RenderFrameTarget::Window(window) = target {
            let presented = PresentedFrame {
                window: window.id,
                frame_index: context.frame.frame_index(),
                work,
            };
            self.recorded = Some((presented, ui.hud.ime_state()));
        }
        Ok(())
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.gpu = None;
        self.abort_frame();
    }
}

impl RenderPresentationHook for Overlay {
    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        if let RenderFrameTarget::Window(window) = frame.target()
            && let Some((recorded, ime)) = self.recorded
            && recorded.window == window.id
            && recorded.frame_index == frame.frame_index()
        {
            self.recorded = None;
            self.presented_window = Some(window.id);
            self.ui.borrow_mut().presented = Some(recorded);
            set_window_ime(world, window.id, ime);
        }
        Ok(())
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        if self
            .recorded
            .is_some_and(|(frame, _)| frame.window == window)
        {
            self.recorded = None;
        }
        if self.presented_window == Some(window) {
            self.presented_window = None;
            self.ui.borrow_mut().presented = None;
            set_window_ime(world, window, WindowImeState::default());
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.recorded = None;
        if let Some(window) = self.presented_window {
            self.on_surface_invalidated(world, window);
        }
    }

    fn sync_window_input(&mut self, world: &mut World) {
        let presented = self.ui.borrow().presented.is_some();
        if let Some(window) = self.presented_window.filter(|_| !presented) {
            self.on_surface_invalidated(world, window);
        }
    }
}

fn set_window_ime(world: &mut World, id: WindowId, ime: WindowImeState) {
    if let Some((_, mut current)) = world
        .query::<(&Window, &mut WindowImeState)>()
        .iter_mut(world)
        .find(|(window, _)| window.id == id)
    {
        current.set_if_neq(ime);
    }
}

fn native_counts(device: &wgpu::Device) -> (isize, isize) {
    let counters = device.get_internal_counters().hal;
    (counters.buffers.read(), counters.textures.read())
}
