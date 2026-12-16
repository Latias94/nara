use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use js_sys::{Function, Reflect};
use nara_window::winit::WinitMaintenanceWake;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use super::{GpuContext, GpuDeviceRequirements, WgpuRenderError};
use crate::gpu::{GpuEpoch, GpuSubmission, GpuWorkStatus};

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
        let reply = DeviceReply::default();
        self.device_reply = Some(reply.clone());
        self.pending_instance = Some(instance.clone());
        let reply = Rc::downgrade(&reply);
        spawn_local(async move {
            // Browser adapter selection is independent of the canvas. The driver keeps the
            // surface so it can retire it while the browser is still resolving this request.
            let result =
                GpuContext::request_for_epoch(epoch, instance, None, requirements, device_wake)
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

    pub(super) fn track_presented_submission(&mut self, submission: &GpuSubmission) {
        if self.ready.get() || self.first_submission.is_some() {
            return;
        }
        if submission.status() == GpuWorkStatus::Complete {
            self.notify_ready();
        } else {
            self.first_submission = Some(submission.clone());
        }
    }

    pub(super) fn poll_ready(&mut self) {
        if self.ready.get() {
            return;
        }
        let Some(submission) = &self.first_submission else {
            return;
        };
        match submission.status() {
            GpuWorkStatus::Pending => {}
            GpuWorkStatus::Complete => {
                self.first_submission = None;
                self.notify_ready();
            }
            GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {
                self.first_submission = None;
            }
        }
    }

    pub(super) fn notify_ready(&self) {
        if !self.ready.replace(true) {
            let _ = call_hook("__nara_on_ready", &JsValue::UNDEFINED);
        }
    }
}

fn call_hook(name: &str, value: &JsValue) -> Result<(), JsValue> {
    let hook = Reflect::get(&js_sys::global(), &JsValue::from_str(name))?;
    if let Some(hook) = hook.dyn_ref::<Function>() {
        hook.call1(&JsValue::UNDEFINED, value)?;
    }
    Ok(())
}
