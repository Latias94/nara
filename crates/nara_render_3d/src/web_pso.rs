use js_sys::{Function, Promise, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};

use nara_pbr_shader::{MAX_PSO_MANIFEST_COOKED_BYTES, PsoManifest};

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
