use std::sync::Arc;

use nara_asset::source::content_digest;
use nara_core::Vec4;
use nara_ecs::Component;
use nara_render_core::shader::MAX_SHADER_SOURCE_BYTES;
#[cfg(any(test, feature = "shader-reflect"))]
use nara_render_core::shader::wgsl;

use crate::shader::builtin::WATER_CUSTOM;

/// Per-body controls, defaulting to zero. Changing these reuses the same pipeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Component)]
pub struct WaterSurfaceParams3d {
    pub custom_params: Vec4,
}

/// Attach alongside a Water3d or River3d. Author the following function in WESL
/// and load it with `from_wesl` (shader-wesl) or supply lowered WGSL with
/// `from_wgsl` (shader-reflect). During authoring, store the result of
/// [Self::encode_cooked] and ship those bytes to [Self::from_cooked].
/// Both paths select stock water on failure and expose [Self::diagnostic].
///
/// ```wgsl
/// fn water_surface(input: WaterSurfaceInput) -> vec3f {
///     return mix(input.base_color, input.custom_params.rgb, input.custom_params.w);
/// }
/// ```
///
/// world_pos is absolute (f32), normal and view_dir are world-space unit vectors.
/// water_depth is perpendicular contact depth (1000 for open water), foam_mask
/// combines shore, crest and wake coverage, and fresnel is scalar reflectance.
/// refraction_rgb, reflection_rgb and base_color use the same exposed linear RGB
/// space. Return a replacement for the fully lit base_color before front fog,
/// bank and horizon blending. time follows the water clock in seconds modulo
/// 2048. The hook may use pure helpers and custom_params, preserving stock
/// bindings, displacement, depth, exclusion coverage and CPU simulation.
#[derive(Component, Clone)]
pub struct WaterSurfaceHook(Result<Shader, WaterSurfaceError>);

#[derive(Clone, Debug, thiserror::Error)]
pub enum WaterSurfaceError {
    #[error("water surface source exceeds the shader size limit")]
    TooLarge,
    #[error("invalid cooked water shader or incompatible water shader base")]
    Cooked,
    #[error("water surface must preserve the stock interface and fragment coverage")]
    Interface,
    #[error("invalid water surface shader: {0}")]
    Invalid(String),
}

impl WaterSurfaceHook {
    /// Decode a validated product without a runtime shader compiler. Its digest
    /// covers the entire assembled shader, including the engine's water ABI.
    #[must_use]
    pub fn from_cooked(bytes: &[u8]) -> Self {
        Self(Shader::decode(bytes))
    }

    /// Store only the authored declarations and the digest of the complete shader.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, WaterSurfaceError> {
        let shader = self.0.as_ref().map_err(Clone::clone)?;
        let authored = &shader.source.as_bytes()[BASE.len()..];
        let mut bytes = Vec::with_capacity(36 + authored.len());
        bytes.extend_from_slice(b"NWS1");
        bytes.extend_from_slice(&shader.digest);
        bytes.extend_from_slice(authored);
        Ok(bytes)
    }

    /// Validate raw declarations against the built-in water surface ABI.
    #[cfg(any(test, feature = "shader-reflect"))]
    #[must_use]
    pub fn from_wgsl(source: &str) -> Self {
        Self(Shader::compile(source))
    }

    /// Lower an authoring module using the renderer's import resolver.
    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(
        source: nara_render_core::shader::WeslSource<'_>,
        read_import: impl FnMut(&str, usize) -> Result<String, String>,
    ) -> Self {
        match nara_render_core::shader::lower_wesl(source, read_import) {
            Ok(module) if module.has_module_directives() => Self(Err(WaterSurfaceError::Interface)),
            Ok(module) => Self::from_wgsl(module.wgsl()),
            Err(error) => Self(Err(WaterSurfaceError::Invalid(error.to_string()))),
        }
    }

    pub fn diagnostic(&self) -> Option<&WaterSurfaceError> {
        self.0.as_ref().err()
    }

    pub(super) fn shader(&self) -> Option<&Shader> {
        self.0.as_ref().ok()
    }
}

#[derive(Clone)]
pub(super) struct Shader {
    pub(super) digest: [u8; 32],
    source: Arc<str>,
}

// Water imports overlapping PBR modules. Keep WESL dead declaration stripping
// enabled and remove the single identity stub from the lowered variant.
static BASE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let (prefix, stub) = WATER_CUSTOM()
        .split_once("fn water_surface(")
        .expect("water hook");
    let (_, suffix) = stub.split_once('}').expect("identity hook body");
    format!("{prefix}{suffix}\n")
});

impl Shader {
    pub(super) fn source(&self) -> &str {
        &self.source
    }

    fn decode(bytes: &[u8]) -> Result<Self, WaterSurfaceError> {
        let (digest, declarations) = bytes
            .strip_prefix(b"NWS1")
            .and_then(|bytes| bytes.split_first_chunk::<32>())
            .ok_or(WaterSurfaceError::Cooked)?;
        if declarations.len() > MAX_SHADER_SOURCE_BYTES.saturating_sub(BASE.len()) {
            return Err(WaterSurfaceError::TooLarge);
        }
        let authored = std::str::from_utf8(declarations).map_err(|_| WaterSurfaceError::Cooked)?;
        let shader = Self::assemble(authored)?;
        if shader.digest != *digest {
            return Err(WaterSurfaceError::Cooked);
        }
        #[cfg(any(test, feature = "shader-reflect"))]
        shader.validate(authored)?;
        Ok(shader)
    }

    fn assemble(authored: &str) -> Result<Self, WaterSurfaceError> {
        if authored.len() > MAX_SHADER_SOURCE_BYTES.saturating_sub(BASE.len()) {
            return Err(WaterSurfaceError::TooLarge);
        }
        let source = format!("{}{authored}", BASE.as_str());
        Ok(Self {
            digest: content_digest(source.as_bytes()),
            source: source.into(),
        })
    }

    #[cfg(any(test, feature = "shader-reflect"))]
    fn compile(authored: &str) -> Result<Self, WaterSurfaceError> {
        let shader = Self::assemble(authored)?;
        shader.validate(authored)?;
        Ok(shader)
    }

    #[cfg(any(test, feature = "shader-reflect"))]
    fn validate(&self, authored: &str) -> Result<(), WaterSurfaceError> {
        // Prevent helpers from shadowing names used by the lowered stock shader.
        fn words(source: &str) -> impl Iterator<Item = &str> {
            source
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|s| !s.is_empty())
        }
        static RESERVED: std::sync::LazyLock<std::collections::HashSet<&str>> =
            std::sync::LazyLock::new(|| words(BASE.as_str()).collect());
        let declarations = wgsl::minify_wgsl(authored);
        let mut tokens = words(&declarations);
        while let Some(token) = tokens.next() {
            if matches!(token, "discard" | "override")
                || (matches!(token, "fn" | "const" | "struct" | "alias")
                    && tokens
                        .next()
                        .is_some_and(|name| name != "water_surface" && RESERVED.contains(name)))
            {
                return Err(WaterSurfaceError::Interface);
            }
        }
        let source = self.source();
        let module = wgsl::parse_wgsl(source).map_err(WaterSurfaceError::Invalid)?;
        if module.entry_points.len() != 2
            || !module.overrides.is_empty()
            || module.global_variables.iter().any(|(handle, _)| {
                module
                    .global_variables
                    .get_span(handle)
                    .to_range()
                    .is_none_or(|range| range.start >= BASE.len())
            })
        {
            return Err(WaterSurfaceError::Interface);
        }
        let info = wgsl::validate_wgsl(&module, source).map_err(WaterSurfaceError::Invalid)?;
        let (hook, _) = module
            .functions
            .iter()
            .find(|(_, function)| function.name.as_deref() == Some("water_surface"))
            .ok_or(WaterSurfaceError::Interface)?;
        if info[hook].may_kill
            || module
                .global_variables
                .iter()
                .any(|(global, _)| !info[hook][global].is_empty())
        {
            return Err(WaterSurfaceError::Interface);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINT: &str = "fn water_surface(input: WaterSurfaceInput) -> vec3f {
        return input.base_color + input.custom_params.xyz * input.foam_mask;
    }";

    #[test]
    fn webgpu_core_water_surface_hook() {
        use nara_pbr_shader::binding_budget::assert_webgpu_core;
        let stock = crate::shader::builtin::WATER_3D();
        assert!(!stock.contains("water_surface"));
        let hook = Shader::compile(TINT).unwrap();
        let counts = |source| assert_webgpu_core("water", source, false);
        assert_eq!(counts(stock), counts(hook.source()));
    }

    #[test]
    fn cooked_hook_round_trip_and_corruption() {
        let mut bytes = WaterSurfaceHook::from_wgsl(TINT).encode_cooked().unwrap();
        let loaded = WaterSurfaceHook::from_cooked(&bytes);
        assert_eq!(loaded.encode_cooked().unwrap(), bytes);
        bytes[5] ^= 1;
        assert!(matches!(
            WaterSurfaceHook::from_cooked(&bytes).diagnostic(),
            Some(WaterSurfaceError::Cooked)
        ));
    }

    #[test]
    fn invalid_hooks_select_stock_with_diagnostics() {
        for source in [
            "invalid",
            "fn water_surface(input: WaterSurfaceInput) -> f32 { return input.time; }",
            "fn water_surface(input: WaterSurfaceInput) -> vec3f { discard; }",
            "fn water_surface(input: WaterSurfaceInput) -> vec3f { return surface.foam.rgb; }",
            &format!("@group(0) @binding(15) var extra: sampler; {TINT}"),
        ] {
            let hook = WaterSurfaceHook::from_wgsl(source);
            assert!(
                hook.shader().is_none() && hook.diagnostic().is_some(),
                "{source}"
            );
        }
    }

    #[cfg(feature = "shader-wesl")]
    #[test]
    fn wesl_hook_lowering_resolves_features() {
        let source = format!("@if(TINT) {TINT}");
        let hook = WaterSurfaceHook::from_wesl(
            nara_render_core::shader::WeslSource::new("water.wesl", &source)
                .with_features(&[("TINT", true)]),
            |path, _| Err(path.to_string()),
        );
        assert!(hook.shader().is_some(), "{:?}", hook.diagnostic());
    }
}
