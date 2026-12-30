use std::{cell::RefCell, collections::BTreeMap};

use js_sys::{Function, Object, Promise, Reflect, Uint8Array, futures::spawn_local};
use wasm_bindgen::{JsCast, JsValue};

use crate::{
    AssetLoadError,
    cooked::{AssetBuildManifest, MAX_ASSET_BUILD_MANIFEST_BYTES},
};

use super::{
    SegmentBudgetConfig, SegmentError, SegmentGet, SegmentHttpResponse, SegmentSink,
    SegmentTransport, SegmentedAssetBackend,
};

thread_local! {
    static ACTIVE: RefCell<(u64, BTreeMap<u64, JsValue>)> = const { RefCell::new((0, BTreeMap::new())) };
}

struct Abort(u64);

impl Drop for Abort {
    fn drop(&mut self) {
        let stream = ACTIVE.with(|active| active.borrow_mut().1.remove(&self.0));
        if let Some(stream) = stream {
            let _ = method(&stream, "cancel")
                .and_then(|cancel| cancel.call0(&stream).map_err(js_error));
        }
    }
}

struct BrowserGet;

impl SegmentTransport for BrowserGet {
    fn get(
        &self,
        request: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        let boot = bootstrap()?.ok_or_else(|| bad("missing web bootstrap"))?;
        let stream = method(&boot, "openSegment")?
            .call3(
                &boot,
                &JsValue::from_str(&request.relative_url),
                &JsValue::from(request.max_chunk_bytes as u32),
                &JsValue::from_f64(request.byte_len as f64),
            )
            .map_err(js_error)?;
        let id = ACTIVE.with(|active| {
            let mut active = active.borrow_mut();
            let id = active.0;
            active.0 = active.0.wrapping_add(1);
            active.1.insert(id, stream.clone());
            id
        });
        let abort = Abort(id);
        let next = method(&stream, "next")?;
        let ready = property(&stream, "ready")?
            .dyn_into::<Promise>()
            .map_err(|_| bad("missing HTTP response"))?;
        spawn_local(async move {
            let result = async {
                let range = ready.await.map_err(js_error)?;
                let response = if range.is_null() {
                    SegmentHttpResponse::Full
                } else if range.as_f64() == Some(request.byte_len as f64) {
                    SegmentHttpResponse::Partial {
                        start: 0,
                        end_inclusive: request.byte_len - 1,
                        total: request.byte_len,
                    }
                } else {
                    return Err(SegmentError::HttpResponse);
                };
                sink.response(response)?;
                loop {
                    let promise = next
                        .call0(&stream)
                        .map_err(js_error)?
                        .dyn_into::<Promise>()
                        .map_err(|_| bad("invalid segment stream"))?;
                    let chunk = promise.await.map_err(js_error)?;
                    if chunk.is_null() {
                        return Ok(());
                    }
                    let bytes = chunk
                        .dyn_into::<Uint8Array>()
                        .map_err(|_| bad("invalid segment chunk"))?;
                    sink.copy_chunk(bytes.length() as usize, |target| bytes.copy_to(target))?;
                }
            }
            .await;
            sink.complete_cooperatively(result, yield_browser_turn)
                .await;
        });
        Ok(Box::new(abort))
    }
}

// A timer returns control to the browser task queue, including rendering and input.
async fn yield_browser_turn() -> Result<(), SegmentError> {
    let global = js_sys::global();
    let timer = method(&global, "setTimeout")?;
    Promise::new(&mut |resolve, reject| {
        if let Err(error) = timer.call2(&global, &resolve, &JsValue::from(0)) {
            let _ = reject.call1(&JsValue::UNDEFINED, &error);
        }
    })
    .await
    .map_err(js_error)?;
    Ok(())
}

pub(super) fn browser_backend(
    config: SegmentBudgetConfig,
) -> Result<SegmentedAssetBackend, AssetLoadError> {
    let manifest = take_manifest()?.ok_or_else(|| bad("missing asset build manifest"))?;
    Ok(SegmentedAssetBackend::new(manifest, BrowserGet, config))
}

fn take_manifest() -> Result<Option<AssetBuildManifest>, SegmentError> {
    let Some(boot) = bootstrap()? else {
        return Ok(None);
    };
    let key = JsValue::from_str("manifest");
    let value = Reflect::get(&boot, &key).map_err(js_error)?;
    if value.is_undefined() {
        return Ok(None);
    }
    let bytes = value
        .dyn_into::<Uint8Array>()
        .map_err(|_| bad("invalid asset build manifest"))?;
    if bytes.length() as usize > MAX_ASSET_BUILD_MANIFEST_BYTES {
        return Err(bad("asset build manifest exceeds its byte limit"));
    }
    if !Reflect::delete_property(&boot, &key).map_err(js_error)? {
        return Err(bad("could not release the asset manifest preload"));
    }
    AssetBuildManifest::decode(&bytes.to_vec())
        .map(Some)
        .map_err(|error| match error {
            crate::cooked::AssetBuildManifestError::BuildId => SegmentError::BuildMismatch,
            error => SegmentError::Transport(error.to_string()),
        })
}

fn bootstrap() -> Result<Option<Object>, SegmentError> {
    let boot = property(&js_sys::global(), "__nara_boot")?;
    if boot.is_null() || boot.is_undefined() {
        return Ok(None);
    }
    boot.dyn_into::<Object>()
        .map(Some)
        .map_err(|_| bad("invalid web bootstrap"))
}

fn property(object: &JsValue, key: &str) -> Result<JsValue, SegmentError> {
    Reflect::get(object, &JsValue::from_str(key)).map_err(js_error)
}

fn method(object: &JsValue, key: &str) -> Result<Function, SegmentError> {
    property(object, key)?
        .dyn_into()
        .map_err(|_| bad("missing web stream method"))
}

fn js_error(error: JsValue) -> SegmentError {
    let message = error
        .as_string()
        .or_else(|| property(&error, "message").ok()?.as_string())
        .unwrap_or_else(|| "browser asset request failed".into());
    SegmentError::Transport(message)
}

fn bad(message: &str) -> SegmentError {
    SegmentError::Transport(message.into())
}
