use std::error::Error;

use nara::{
    asset::web::{wasm_bindgen, wasm_bindgen_futures},
    prelude::*,
    render_core::{ExtractedViews, RenderFrameBuilder},
    render_wgpu::{
        GpuContext, GpuDeviceRequirements, GpuSubmission, GpuWorkStatus, RenderTargetView,
        Renderer, wgpu,
    },
    window::PrimaryWindowId,
};
use wasm_bindgen::JsCast;

use super::web::CAMERA_CUT_FRAME;

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export function next_animation_frame() {
    return new Promise(resolve => requestAnimationFrame(resolve));
}
export function notify_ready() { globalThis.__nara_on_ready?.(); }
export function notify_error(message) { globalThis.__nara_on_error?.(new Error(message)); }
"#)]
extern "C" {
    fn next_animation_frame() -> js_sys::Promise;
    fn notify_ready();
    fn notify_error(message: &str);
}

pub(super) async fn start(mut app: App) -> Result<(), Box<dyn Error>> {
    let browser = web_sys::window().ok_or("missing browser window")?;
    let canvas = browser
        .document()
        .and_then(|document| document.get_element_by_id("nara-canvas"))
        .and_then(|element| element.dyn_into::<web_sys::HtmlCanvasElement>().ok())
        .ok_or("missing Nara canvas")?;
    let scale = browser.device_pixel_ratio();
    let width = (f64::from(canvas.client_width()) * scale).round() as u32;
    let height = (f64::from(canvas.client_height()) * scale).round() as u32;
    let extent = Extent2d::new(width, height).ok_or("empty browser canvas")?;
    canvas.set_width(width);
    canvas.set_height(height);

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::BROWSER_WEBGPU,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let surface = instance.create_surface(wgpu::SurfaceTarget::Canvas(canvas))?;
    let requirements = app.world().resource::<GpuDeviceRequirements>().clone();
    let gpu = GpuContext::request_async_with_requirements(instance, None, requirements).await?;
    let mut config = surface
        .get_default_config(gpu.adapter(), width, height)
        .ok_or("no compatible WebGPU canvas configuration")?;
    let format = config.format.add_srgb_suffix();
    if format != config.format {
        config.view_formats.push(format);
    }
    surface.configure(gpu.device(), &config);

    let window = Window::new(
        "Coastal WebGPU Qualification",
        WindowResolution::new(width, height).with_scale_factor(scale),
    );
    app.insert_resource(PrimaryWindowId(window.id))?;
    app.world_mut()?.spawn((window.clone(), PrimaryWindow));
    let mut renderer = Renderer::new(gpu);
    renderer.adopt_passes(app.world_mut()?)?;
    let runtime = RuntimeInstance::start(app)?;
    let host = CanvasHost {
        runtime,
        renderer,
        surface,
        window,
        format,
        extent,
    };
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(error) = host.run().await {
            notify_error(&error.to_string());
        }
    });
    Ok(())
}

struct CanvasHost {
    runtime: RuntimeInstance,
    renderer: Renderer,
    surface: wgpu::Surface<'static>,
    window: Window,
    format: wgpu::TextureFormat,
    extent: Extent2d,
}

impl CanvasHost {
    async fn run(mut self) -> Result<(), Box<dyn Error>> {
        const IN_FLIGHT_LIMIT: usize = 2;
        let mut pending: Vec<GpuSubmission> = Vec::with_capacity(IN_FLIGHT_LIMIT);
        let mut frame = 0;
        loop {
            next_animation_frame()
                .await
                .map_err(|error| format!("requestAnimationFrame: {error:?}"))?;
            // Submit a pair within one animation callback at the cut and again in steady state.
            // Each frame drives extraction and uses the renderer's ordinary asynchronous completion.
            let count = if frame == CAMERA_CUT_FRAME - 1 || frame == 49 {
                2
            } else {
                1
            };
            self.renderer.check_errors()?;
            pending.retain(|ticket| ticket.status() == GpuWorkStatus::Pending);
            if pending.len() + count > IN_FLIGHT_LIMIT {
                continue;
            }
            for _ in 0..count {
                pending.push(self.render(frame)?);
                if frame == 0 {
                    notify_ready();
                }
                frame += 1;
            }
        }
    }

    fn render(&mut self, frame: u32) -> Result<GpuSubmission, Box<dyn Error>> {
        self.runtime.drive(FixedTime::DEFAULT_TIMESTEP)?;
        let world = self.runtime.world();
        let views = world.resource::<ExtractedViews>();
        let mut builder =
            RenderFrameBuilder::new(self.runtime.generation().into(), u64::from(frame), views);
        builder.primary_window(Some(self.window.id));
        builder.add_window(&self.window, false);
        let frame = builder.build()?;
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture)
            | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
            _ => return Err("could not acquire the WebGPU canvas texture".into()),
        };
        let view = texture.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.format),
            ..Default::default()
        });
        let output = self.renderer.render_frame(
            world,
            &frame,
            &[(
                self.window.id,
                RenderTargetView {
                    view: &view,
                    format: self.format,
                    extent: self.extent,
                },
            )],
        )?;
        self.renderer.context().queue().present(texture);
        Ok(output.report.ticket)
    }
}
