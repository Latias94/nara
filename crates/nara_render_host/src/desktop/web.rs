use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use js_sys::{Function, Reflect};
use nara_window::winit::WinitMaintenanceWake;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use nara_render_core::gpu::{
    GpuContext, GpuDeviceRequirements, GpuEpoch, GpuSubmission, GpuWorkStatus, WgpuRenderError,
};

type DeviceReply = Rc<RefCell<Option<Result<GpuContext, WgpuRenderError>>>>;

#[derive(Default)]
pub(super) struct WebPresentation {
    device_reply: Option<DeviceReply>,
    pending_instance: Option<wgpu::Instance>,
    first_submission: Option<GpuSubmission>,
    ready: Cell<bool>,
}

impl WebPresentation {
    pub(super) fn request_device(
        &mut self,
        epoch: GpuEpoch,
        instance: wgpu::Instance,
        requirements: GpuDeviceRequirements,
        device_wake: Option<Arc<dyn Fn() + Send + Sync>>,
        wake: Option<WinitMaintenanceWake>,
    ) {
        if self.device_reply.is_some() {
            return;
        }
        self.report_progress("gpu", "Requesting WebGPU adapter…", 0, 0);
        let on_adapter = (!self.ready.get()).then_some(report_device_stage as fn());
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
                on_adapter,
            )
            .await;
            if let Some(reply) = reply.upgrade() {
                *reply.borrow_mut() = Some(result);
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

    pub(super) fn take_device(&mut self) -> Option<Result<GpuContext, WgpuRenderError>> {
        let result = self.device_reply.as_ref()?.borrow_mut().take()?;
        self.cancel_device_request();
        Some(result)
    }

    pub(super) fn cancel_device_request(&mut self) {
        self.device_reply = None;
        self.pending_instance = None;
    }

    pub(super) fn is_ready(&self) -> bool {
        self.ready.get()
    }

    pub(super) fn report_progress(&self, phase: &str, text: &str, done: usize, total: usize) {
        if !self.ready.get() {
            emit_progress(phase, text, done, total);
        }
    }

    pub(super) fn track_presented_submission(&mut self, submission: &GpuSubmission) {
        let _ = self.poll_ready();
        if self.ready.get() || self.first_submission.is_some() {
            return;
        }
        match submission.status() {
            GpuWorkStatus::Complete => self.notify_ready(),
            GpuWorkStatus::Pending => {
                self.first_submission = Some(submission.clone());
                self.report_progress("frame", "Rendering first frame…", 0, 0);
            }
            GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {}
        }
    }

    pub(super) fn poll_ready(&mut self) -> bool {
        if self.ready.get() {
            return false;
        }
        let Some(submission) = &self.first_submission else {
            return false;
        };
        match submission.status() {
            GpuWorkStatus::Pending => false,
            GpuWorkStatus::Complete => {
                self.first_submission = None;
                self.notify_ready();
                false
            }
            GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {
                self.first_submission = None;
                true
            }
        }
    }

    pub(super) fn notify_ready(&self) {
        if !self.ready.replace(true) {
            let _ = call_hook("__nara_on_ready", &JsValue::UNDEFINED);
        }
    }
}

fn report_device_stage() {
    emit_progress("gpu", "Creating WebGPU device…", 0, 0);
}

fn emit_progress(phase: &str, text: &str, done: usize, total: usize) {
    let Ok(hook) = Reflect::get(&js_sys::global(), &JsValue::from_str("__nara_on_progress")) else {
        return;
    };
    if let Some(hook) = hook.dyn_ref::<Function>() {
        let _ = hook.call4(
            &JsValue::UNDEFINED,
            &JsValue::from_str(phase),
            &JsValue::from_str(text),
            &JsValue::from_f64(done as f64),
            &JsValue::from_f64(total as f64),
        );
    }
}

fn call_hook(name: &str, value: &JsValue) -> Result<(), JsValue> {
    let hook = Reflect::get(&js_sys::global(), &JsValue::from_str(name))?;
    if let Some(hook) = hook.dyn_ref::<Function>() {
        hook.call1(&JsValue::UNDEFINED, value)?;
    }
    Ok(())
}
