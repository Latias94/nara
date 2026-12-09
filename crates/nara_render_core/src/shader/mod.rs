//! Build-time stock shaders and optional WESL authoring.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod import;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod native_pipeline_job;
#[cfg(feature = "material")]
mod post_process;
#[cfg(feature = "runtime")]
mod reload;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub use nara_shader_build::uniformity;
#[cfg(feature = "shader-wesl")]
mod wesl;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub mod wgsl;

#[cfg(any(feature = "material", feature = "shader-wesl"))]
const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

#[cfg(all(
    feature = "authoring",
    feature = "material-3d",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::register_material_3d_wesl_importer;
#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::{lower_project_wesl, register_post_process_wesl_importer};
#[doc(hidden)]
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub use self::native_pipeline_job::NativePipelineJob;
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(feature = "material")]
pub use self::post_process::{
    PostProcessShaderAsset, PostProcessShaderError, validate_post_process_wgsl,
};
#[cfg(feature = "runtime")]
pub use self::reload::ShaderAssetFailure;
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, lower_wesl_modules,
    validate_shader_wgsl, wesl_library_fingerprint,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::{compile_post_process_wesl, compile_post_process_wesl_modules};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

#[cfg(test)]
mod tests {
    use super::builtin;

    #[test]
    fn builtin_shaders_keep_float_literals_within_strict_wgsl_f32_range() {
        for &(name, wgsl) in builtin::ALL_BUILTINS {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[cfg(any(feature = "material", feature = "shader-wesl"))]
    #[test]
    fn baseline_wgsl_validation_reports_the_operation_and_fix() {
        use super::wgsl::{parse_wgsl, validate_wgsl};

        let source = "
            @group(0) @binding(0) var image: texture_2d<f32>;
            @group(0) @binding(1) var image_sampler: sampler;
            @fragment fn main(@location(0) uv: vec2f) -> @location(0) vec4f {
                if uv.x > 0.0 { return textureSample(image, image_sampler, uv); }
                return vec4f(0.0);
            }
        ";
        let error = validate_wgsl(&parse_wgsl(source).unwrap(), source).unwrap_err();
        assert!(
            error.contains("requires uniform fragment control flow"),
            "{error}"
        );
        assert!(
            error.contains("textureSampleLevel or textureSampleGrad"),
            "{error}"
        );
        assert!(error.contains("WGSL line"), "{error}");
    }

    #[cfg(feature = "shader-wesl")]
    #[test]
    fn assembled_wesl_reports_the_exact_imported_operation_line() {
        use super::wesl::{WeslSource, lower_wesl};

        let entry = WeslSource::new(
            "fx/surface.3d.wesl",
            "import super::details::shade;\nfn hook(uv: vec2f) -> f32 { return shade(uv); }",
        );
        let lowered = lower_wesl(entry, |path, _| {
            assert_eq!(path, "fx/details.wesl");
            Ok("// Imported helper.\nfn shade(uv: vec2f) -> f32 {\n    let dx = dpdx(uv.x);\n    @if(DISABLED) let unused = dpdx(uv.y);\n\n    if uv.x > 0.0 {\n        return dx + dpdx(uv.y);\n    }\n    return dx;\n}".into())
        })
        .unwrap();
        let prefix =
            "@fragment fn main(@location(0) uv: vec2f) -> @location(0) f32 { return hook(uv); }\n";
        let source = format!("{prefix}{}", lowered.wgsl());
        let module = lowered.parse_assembled(&source, prefix.len()).unwrap();
        let error = lowered
            .validate_assembled(&module, &source, prefix.len())
            .unwrap_err();
        assert!(error.contains("fx/details.wesl:7:21"), "{error}");
        assert!(
            error.contains("dpdx requires uniform fragment control flow"),
            "{error}"
        );
    }
}
