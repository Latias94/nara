use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use js_sys::{Function, Reflect};
#[cfg(feature = "material-3d")]
use js_sys::{Promise, Uint8Array};
use nara_window::winit::WinitMaintenanceWake;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use super::{GpuContext, GpuDeviceRequirements, WgpuRenderError};
use crate::gpu::GpuEpoch;
#[cfg(feature = "material-3d")]
use crate::material::{MAX_PSO_MANIFEST_COOKED_BYTES, PsoManifest};

#[cfg(feature = "material-3d")]
/// Reads the optional cooked pipeline inventory from the segmented web boot assets.
pub async fn load_web_pso_manifest() -> Result<Option<PsoManifest>, JsValue> {
    let boot = Reflect::get(&js_sys::global(), &JsValue::from_str("__nara_boot"))?;
    if boot.is_null() || boot.is_undefined() {
        return Ok(None);
    }
    let loader = Reflect::get(&boot, &JsValue::from_str("loadPsoManifest"))?;
    let Some(loader) = loader.dyn_ref::<Function>() else {
        return Ok(None);
    };
    let bytes = loader
        .call1(&boot, &JsValue::from(MAX_PSO_MANIFEST_COOKED_BYTES as u32))?
        .dyn_into::<Promise>()?
        .await?;
    if bytes.is_null() {
        return Ok(None);
    }
    let bytes = bytes.dyn_into::<Uint8Array>()?;
    if bytes.length() as usize > MAX_PSO_MANIFEST_COOKED_BYTES {
        return Err(JsValue::from_str("PSO manifest exceeds its byte limit"));
    }
    PsoManifest::from_cooked(&bytes.to_vec())
        .map(Some)
        .map_err(|error| JsValue::from_str(&error.to_string()))
}

type DeviceReply = Rc<RefCell<Option<Result<GpuContext, WgpuRenderError>>>>;

#[derive(Default)]
pub(super) struct WebPresentation {
    device_reply: Option<DeviceReply>,
    pending_instance: Option<wgpu::Instance>,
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
