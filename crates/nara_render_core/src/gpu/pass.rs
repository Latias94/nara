mod context;
mod registry;
mod resources;
mod traits;
mod view_3d_metadata;

pub use context::{RenderPassContext, begin_color_pass};
pub use registry::RenderPassRegistry;
pub(super) use resources::create_sampled_texture;
pub use resources::{
    GpuFrameResources, PersistentTextureKey, PersistentTexturePair, ViewTemporalCamera,
    ViewTemporalContext, sampler_layout_entry, texture_layout_entry,
};
pub use traits::{RenderPass, RenderPresentationHook, RenderViewPass};
pub use view_3d_metadata::View3dMetadata;
