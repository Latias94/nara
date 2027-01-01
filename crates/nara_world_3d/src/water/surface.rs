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
/// Use camera_relative for precise positions relative to the raster origin.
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
    #[error(transparent)]
    Hook(#[from] WaterSurfaceHookError),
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
        let authored = &shader.source.as_bytes()[base()?.len()..];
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

/// Failure to locate the identity function in the lowered water module.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WaterSurfaceHookError {
    #[error("missing water_surface function")]
    Missing,
    #[error("multiple water_surface functions")]
    Duplicate,
    #[error("malformed water shader base")]
    Malformed,
}

// Lowered WGSL has no strings. Ignore line comments and nested block comments
// before matching identifiers or balancing braces. Preserve the original bytes
// outside the declaration because they participate in the cooked digest.
fn remove_identity(source: &str) -> Result<String, WaterSurfaceHookError> {
    use WaterSurfaceHookError::*;
    let mut chars = source.char_indices().peekable();
    let mut depth = 0usize;
    let mut comments = 0usize;
    let mut declaration = None;
    let mut start = None;
    let mut range = None;
    while let Some((i, ch)) = chars.next() {
        if ch == '/' && chars.next_if(|(_, c)| *c == '*').is_some() {
            comments += 1;
            continue;
        }
        if comments != 0 {
            if ch == '*' && chars.next_if(|(_, c)| *c == '/').is_some() {
                comments -= 1;
            }
            continue;
        }
        if ch == '/' && chars.next_if(|(_, c)| *c == '/').is_some() {
            chars
                .by_ref()
                .take_while(|(_, c)| *c != '\n')
                .for_each(drop);
            continue;
        }
        if ch.is_whitespace() {
            continue;
        }
        if ch == '{' {
            depth += 1;
            continue;
        }
        if ch == '}' {
            depth = depth.checked_sub(1).ok_or(Malformed)?;
            if depth == 0
                && let Some(first) = start.take()
            {
                range = Some(first..i + 1);
            }
            continue;
        }
        if depth != 0 {
            continue;
        }
        if ch == '_' || ch.is_alphabetic() {
            while chars
                .next_if(|(_, c)| *c == '_' || c.is_alphanumeric())
                .is_some()
            {}
            let end = chars.peek().map_or(source.len(), |(offset, _)| *offset);
            let token = &source[i..end];
            if let Some(first) = declaration.take()
                && token == "water_surface"
            {
                if range.is_some() || start.is_some() {
                    return Err(Duplicate);
                }
                start = Some(first);
            }
            if token == "fn" {
                if start.is_some() {
                    return Err(Malformed);
                }
                declaration = Some(i);
            }
        } else {
            declaration = None;
        }
    }
    if depth != 0 || comments != 0 || start.is_some() {
        return Err(Malformed);
    }
    let range = range.ok_or(Missing)?;
    Ok(format!(
        "{}{}\n",
        &source[..range.start],
        &source[range.end..]
    ))
}
fn base() -> Result<&'static str, WaterSurfaceError> {
    static BASE: std::sync::LazyLock<Result<String, WaterSurfaceHookError>> =
        std::sync::LazyLock::new(|| remove_identity(WATER_CUSTOM()));
    BASE.as_deref().map_err(|error| (*error).into())
}
#[test]
fn identity_removal_handles_nested_blocks_and_fails_closed() {
    use WaterSurfaceHookError::*;
    assert_eq!(
        remove_identity("fn  water_surface () { if true {return;} }fn next(){}").unwrap(),
        "fn next(){}\n"
    );
    assert_eq!(
        remove_identity("fn /* { /* } */ */ water_surface() { // }\n } ").unwrap(),
        " \n"
    );
    for (bad, error) in [
        ("", Missing),
        ("fn water_surface() {", Malformed),
        ("other_fn water_surface() {}", Missing),
        ("fn water_surface(){}fn water_surface(){}", Duplicate),
        ("// fn water_surface(){}", Missing),
        ("/*", Malformed),
    ] {
        assert_eq!(remove_identity(bad), Err(error));
    }
}

impl Shader {
    pub(super) fn source(&self) -> &str {
        &self.source
    }

    fn decode(bytes: &[u8]) -> Result<Self, WaterSurfaceError> {
        let (digest, declarations) = bytes
            .strip_prefix(b"NWS1")
            .and_then(|bytes| bytes.split_first_chunk::<32>())
            .ok_or(WaterSurfaceError::Cooked)?;
        if declarations.len() > MAX_SHADER_SOURCE_BYTES.saturating_sub(base()?.len()) {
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
        if authored.len() > MAX_SHADER_SOURCE_BYTES.saturating_sub(base()?.len()) {
            return Err(WaterSurfaceError::TooLarge);
        }
        let source = format!("{}{authored}", base()?);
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
            std::sync::LazyLock::new(|| words(base().unwrap_or_default()).collect());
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
        let base_len = base()?.len();
        let module = wgsl::parse_wgsl(source).map_err(WaterSurfaceError::Invalid)?;
        if module.entry_points.len() != 2
            || !module.overrides.is_empty()
            || module.global_variables.iter().any(|(handle, _)| {
                module
                    .global_variables
                    .get_span(handle)
                    .to_range()
                    .is_none_or(|range| range.start >= base_len)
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
        let mut shared = counts(stock);
        shared.retain(|(name, _)| !name.ends_with("/fs_reactive"));
        assert_eq!(shared, counts(hook.source()));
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
