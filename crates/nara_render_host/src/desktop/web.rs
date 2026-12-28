use std::{cell::RefCell, rc::Rc, sync::Arc};

use super::{StartupPhase, StartupProgress, StartupTimeline};
use js_sys::{Function, Reflect};
use nara_window::winit::WinitMaintenanceWake;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use nara_render_core::gpu::{GpuContext, GpuDeviceRequirements, GpuEpoch, WgpuRenderError};

type DeviceReply = Rc<RefCell<Option<(GpuEpoch, Result<GpuContext, WgpuRenderError>)>>>;

#[derive(Default)]
pub(super) struct WebPresentation {
    device_reply: Option<DeviceReply>,
    pending_instance: Option<wgpu::Instance>,
}

impl WebPresentation {
    pub(super) fn request_device(
        &mut self,
        epoch: GpuEpoch,
        instance: wgpu::Instance,
        requirements: GpuDeviceRequirements,
        device_wake: Option<Arc<dyn Fn() + Send + Sync>>,
        wake: Option<WinitMaintenanceWake>,
        startup: StartupTimeline,
    ) {
        if self.device_reply.is_some() {
            return;
        }
        let reply = DeviceReply::default();
        self.device_reply = Some(reply.clone());
        self.pending_instance = Some(instance.clone());
        let reply = Rc::downgrade(&reply);
        spawn_local(async move {
            // Browser adapter selection is independent of the canvas. The driver keeps the
            // surface so it can retire it while the browser is still resolving this request.
            let result = GpuContext::request_for_epoch(
                epoch,
                instance,
                None,
                requirements,
                device_wake,
                Some(&|| startup.enter(StartupPhase::DeviceRequest)),
            )
            .await;
            if let Some(reply) = reply.upgrade() {
                *reply.borrow_mut() = Some((epoch, result));
                if let Some(wake) = wake {
                    let _ = wake.notify();
                }
            }
        });
    }

    pub(super) fn is_device_pending(&self) -> bool {
        self.device_reply
            .as_ref()
            .is_some_and(|reply| reply.borrow().is_none())
    }

    pub(super) fn pending_instance(&self) -> Option<&wgpu::Instance> {
        self.pending_instance.as_ref()
    }

    pub(super) fn take_device(
        &mut self,
    ) -> Option<(GpuEpoch, Result<GpuContext, WgpuRenderError>)> {
        let result = self.device_reply.as_ref()?.borrow_mut().take()?;
        self.cancel_device_request();
        Some(result)
    }

    pub(super) fn cancel_device_request(&mut self) {
        self.device_reply = None;
        self.pending_instance = None;
    }
}

pub(super) fn notify_ready() {
    let _ = call_hook("__nara_on_ready", &JsValue::UNDEFINED);
}

pub(super) fn emit_progress(progress: StartupProgress) {
    let global = js_sys::global();
    let hook = Reflect::get(&global, &JsValue::from_str("__nara_on_startup_progress"))
        .ok()
        .and_then(|hook| hook.dyn_into::<Function>().ok());
    let Some(hook) = hook else {
        // Older export templates accept only positional status messages.
        let Ok(hook) = Reflect::get(&global, &JsValue::from_str("__nara_on_progress")) else {
            return;
        };
        let Some(hook) = hook.dyn_ref::<Function>() else {
            return;
        };
        let (category, label) = match progress.phase {
            StartupPhase::AppSetup => ("init", "Setting up application…"),
            StartupPhase::SceneBuild => ("init", "Building scene…"),
            StartupPhase::AdapterRequest => ("gpu", "Requesting WebGPU adapter…"),
            StartupPhase::DeviceRequest => ("gpu", "Creating WebGPU device…"),
            StartupPhase::ResourceUpload => ("gpu", "Preparing and uploading GPU resources…"),
            StartupPhase::PipelinePrewarm => ("shaders", "Warming up pipelines…"),
            StartupPhase::FirstFrame => ("frame", "Rendering first frame…"),
            _ => return,
        };
        let text = progress.total.map_or_else(
            || label.to_owned(),
            |total| format!("{label} {} / {total}", progress.completed),
        );
        let _ = hook.call4(
            &JsValue::UNDEFINED,
            &category.into(),
            &text.into(),
            &JsValue::from_f64(progress.completed as f64),
            &JsValue::from_f64(progress.total.unwrap_or_default() as f64),
        );
        return;
    };
    let value = js_sys::Object::new();
    let phase = format!("{:?}", progress.phase);
    for (key, field) in [
        ("phase", JsValue::from_str(&phase)),
        ("completed", JsValue::from_f64(progress.completed as f64)),
        (
            "total",
            progress
                .total
                .map_or(JsValue::NULL, |total| JsValue::from_f64(total as f64)),
        ),
        ("elapsed_ms", JsValue::from_f64(progress.elapsed_ms as f64)),
    ] {
        let _ = Reflect::set(&value, &JsValue::from_str(key), &field);
    }
    let _ = hook.call1(&JsValue::UNDEFINED, &value);
}

fn call_hook(name: &str, value: &JsValue) -> Result<(), JsValue> {
    let hook = Reflect::get(&js_sys::global(), &JsValue::from_str(name))?;
    if let Some(hook) = hook.dyn_ref::<Function>() {
        hook.call1(&JsValue::UNDEFINED, value)?;
    }
    Ok(())
}
