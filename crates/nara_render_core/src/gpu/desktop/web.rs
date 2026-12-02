use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use js_sys::{Function, Reflect};
use nara_window::winit::WinitMaintenanceWake;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use super::{GpuContext, GpuDeviceRequirements, WgpuRenderError};

type DeviceReply = Rc<RefCell<Option<Result<GpuContext, WgpuRenderError>>>>;

#[derive(Default)]
pub(super) struct WebPresentation {
    wake: Option<WinitMaintenanceWake>,
    device_reply: Option<DeviceReply>,
    pending_instance: Option<wgpu::Instance>,
    queue_retired: Option<Arc<AtomicBool>>,
    ready: Cell<bool>,
}

impl WebPresentation {
    pub(super) fn set_maintenance_wake(&mut self, wake: WinitMaintenanceWake) {
        self.wake = Some(wake);
    }

    pub(super) fn request_device(
        &mut self,
        instance: wgpu::Instance,
        requirements: GpuDeviceRequirements,
    ) {
        if self.device_reply.is_some() {
            return;
        }
        let reply = DeviceReply::default();
        self.device_reply = Some(reply.clone());
        self.pending_instance = Some(instance.clone());
        let reply = Rc::downgrade(&reply);
        let wake = self.wake.clone();
        let device_wake = wake.clone().map(|wake| -> Arc<dyn Fn() + Send + Sync> {
            Arc::new(move || {
                let _ = wake.notify();
            })
        });
        spawn_local(async move {
            // Browser adapter selection is independent of the canvas. The driver keeps the
            // surface so it can retire it while the browser is still resolving this request.
            let result =
                GpuContext::request_with_device_wake(instance, None, requirements, device_wake)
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

    pub(super) fn is_queue_retired(&mut self, queue: &wgpu::Queue) -> bool {
        if let Some(retired) = &self.queue_retired {
            return retired.load(Ordering::Acquire);
        }
        let retired = Arc::new(AtomicBool::new(false));
        self.queue_retired = Some(retired.clone());
        queue.on_submitted_work_done(move || retired.store(true, Ordering::Release));
        false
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
