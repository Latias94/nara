//! Headless, GPU- and window-free rendering authoring components and schema registrars.
//!
//! `nara_render_data` sits strictly above `nara_core`, `nara_ecs`, `nara_asset`, `nara_reflect`,
//! and `nara_scene` (one-way `nara_render_data -> nara_scene`) and strictly free of `wgpu`,
//! `winit`, and native audio/input device crates. Both GPU renderers (`nara_render_2d`,
//! `nara_render_3d`, `nara_ui`) and headless tooling (`nara_project`) share exact Rust component
//! identities from this crate.

mod layers;

pub use layers::RenderLayers;
pub use nara_core::RenderLayerMask;

/// Returns built-in render-data component schemas owned by this crate.
///
/// Populated incrementally as built-in 2D/3D/UI render authoring components converge onto
/// direct `#[derive(Schema)]` types in this crate.
pub fn builtin_render_data_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    Ok(Vec::new())
}
