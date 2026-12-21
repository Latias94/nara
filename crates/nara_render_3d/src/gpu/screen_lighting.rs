use nara_render_core::gpu::{ViewPassResources, WgpuRenderError};

use super::schedule::texture;
use crate::{Render3dShared, RenderFeature3dView};

pub use nara_render_3d_passes::screen_lighting::{ScreenLightingFallbacks, contact_shadow_layout};

pub(super) fn indirect_key(
    graph: ViewPassResources<'_>,
) -> Option<nara_render_core::gpu::GraphResourceKey> {
    [Render3dShared::SCREEN_INDIRECT, texture::GTAO]
        .into_iter()
        .find(|&key| graph.has_read(key))
}

pub(super) fn feature_inputs<'a>(
    view: &mut RenderFeature3dView<'a>,
    graph: ViewPassResources<'a>,
) -> Result<(), WgpuRenderError> {
    if let Some(key) = indirect_key(graph) {
        let indirect = graph.read(key)?;
        view.screen_indirect_ao = Some(indirect.target.view);
        view.screen_indirect_ao_residency = indirect.allocation_id;
    }
    if graph.has_read(Render3dShared::CONTACT_SHADOWS) {
        let contact = graph.read(Render3dShared::CONTACT_SHADOWS)?;
        view.contact_shadows = Some(contact.target.view);
        view.contact_shadows_residency = contact.allocation_id;
    }
    Ok(())
}
