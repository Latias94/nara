//! Per-view layer and entity filters for 3D draws.

pub use nara_render_data::{FrozenVisibility, ViewVisibility};

/// Capture picking geometry only after all cameras have prepared their draws.
/// A camera hidden by a later clear can still contribute LOD and shadow data.
#[cfg(feature = "wgpu")]
pub fn presented_meshes(
    frame: &nara_render_core::RenderFramePacket,
    mut draws: nara_render_core::ViewDraws,
) -> nara_render_core::TargetMeshes {
    let visible = frame.composited_views();
    draws.retain(|id, _| visible.iter().any(|view| view.id == *id));
    let registration = frame.image_registration().cloned();
    let epoch = frame.presentation_epoch().cloned();
    nara_render_core::TargetMeshes::new(
        frame.presentation_stamp(),
        frame.world_origin_offset(),
        draws,
        move || {
            epoch.as_ref().is_none_or(|epoch| epoch.is_live())
                && registration.as_ref().is_none_or(|image| image.is_live())
        },
    )
}
