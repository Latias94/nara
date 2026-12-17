//! Let the browser host check WebGPU and install callbacks before starting the app.
macro_rules! web_entry {
    ($run:expr) => {
        fn main() {}

        mod wasm_exports {
            use super::*;
            use nara::asset::web::wasm_bindgen;

            #[wasm_bindgen::prelude::wasm_bindgen(start)]
            pub fn nara_wasm_init() {}

            #[wasm_bindgen::prelude::wasm_bindgen]
            pub fn nara_example_start() -> Result<(), wasm_bindgen::JsValue> {
                ($run).map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
            }
        }
    };
}

pub(crate) use web_entry;
