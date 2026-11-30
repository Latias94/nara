#![cfg(feature = "shader-wesl")]

use nara::render_core::shader::{WeslSource, compile_wesl};

#[test]
fn the_shader_feature_exposes_the_virtual_compiler() {
    let source = WeslSource::new(
        "standalone.wesl",
        "@fragment fn shade() -> @location(0) vec4f { return vec4f(1.0); }",
    );
    assert!(compile_wesl(source, |_, _| unreachable!()).is_ok());
}
