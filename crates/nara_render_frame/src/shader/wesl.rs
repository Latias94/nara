use std::sync::LazyLock;

use nara_core::vfs::VfsPath;
use nara_shader_build::wesl::{
    library_fingerprint, lower, validate_lowered_wesl, wesl_file_reader,
};

pub use nara_shader_build::wesl::{LoweredWesl, WeslError, WeslSource, validate_shader_wgsl};

use nara_render_shaders::PUBLIC_HELPERS as NARA_MODULES;

fn valid_path(path: &str) -> bool {
    VfsPath::new(path).is_ok()
}

/// Returns the content fingerprint of the embedded `nara::` modules for Cook cache keys.
pub fn wesl_library_fingerprint() -> blake3::Hash {
    static FINGERPRINT: LazyLock<blake3::Hash> =
        LazyLock::new(|| library_fingerprint(NARA_MODULES));
    *FINGERPRINT
}

/// Returns the Cook fingerprint including the renderer's public WESL modules.
pub fn wesl_library_fingerprint_with(modules: &[(&str, &str)]) -> blake3::Hash {
    let mut modules: Vec<_> = NARA_MODULES.iter().chain(modules).copied().collect();
    modules.sort_unstable_by_key(|(path, _)| *path);
    library_fingerprint(&modules)
}

/// Translates a shader or hook with the public `nara::` library and `.wesl` imports.
pub fn lower_wesl(
    source: WeslSource<'_>,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<LoweredWesl, WeslError> {
    lower_wesl_modules(source, wesl_file_reader(read_import))
}

/// Resolves extension-free project module stems and tracks the returned display filenames.
pub fn lower_wesl_modules(
    source: WeslSource<'_>,
    read_module: impl FnMut(&str, usize) -> Result<(String, String), String>,
) -> Result<LoweredWesl, WeslError> {
    lower(source, NARA_MODULES, valid_path, read_module, false)
}

/// Translates WESL and validates the complete, portable WGSL module with Naga.
pub fn compile_wesl(
    source: WeslSource<'_>,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<String, WeslError> {
    let lowered = lower(
        source,
        NARA_MODULES,
        valid_path,
        wesl_file_reader(read_import),
        true,
    )?;
    validate_lowered_wesl(&lowered)?;
    Ok(lowered.into_wgsl())
}

/// Translates a fullscreen WESL effect and validates its post-process interface.
#[cfg(feature = "material")]
pub fn compile_post_process_wesl(
    source: WeslSource<'_>,
    read_import: impl FnMut(&str, usize) -> Result<String, String>,
) -> Result<String, WeslError> {
    compile_post_process_wesl_modules(source, wesl_file_reader(read_import))
}

/// Translates a fullscreen WESL effect using extension-aware project module resolution.
#[cfg(feature = "material")]
pub fn compile_post_process_wesl_modules(
    source: WeslSource<'_>,
    read_module: impl FnMut(&str, usize) -> Result<(String, String), String>,
) -> Result<String, WeslError> {
    let lowered = lower(source, NARA_MODULES, valid_path, read_module, true)?;
    let wgsl = lowered.wgsl();
    let module = lowered.parse_assembled(wgsl, 0).map_err(WeslError::Wgsl)?;
    let info = lowered
        .validate_assembled(&module, wgsl, 0)
        .map_err(WeslError::Wgsl)?;
    super::post_process::validate_abi(&module, &info).map_err(|error| {
        WeslError::PostProcessAbi {
            path: source.path().to_owned(),
            message: error.diagnostic(wgsl, |offset| lowered.location(offset, 0)),
        }
    })?;
    Ok(lowered.into_wgsl())
}
