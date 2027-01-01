mod context;
mod fields;
mod registry;
pub(in crate::gpu) mod resources;
mod traits;
mod view_frame_context_3d;
mod view_history;
mod view_resources;
pub use view_resources::{ViewResourceMap, ViewTarget};

pub use super::device::{GpuCapabilitiesSummary, GpuFeatureTier};
pub use super::producer::{
    ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
    PersistentImageProducer,
};
pub use context::{RenderPassContext, begin_color_pass};
pub(in crate::gpu) use fields::FieldTextureBinding;
pub use fields::SubmissionFieldTexture;
pub use registry::RenderPassRegistry;
pub(super) use resources::create_sampled_texture;
pub use resources::{
    GpuFrameResources, PersistentTextureKey, PersistentTexturePair, ViewTemporalCamera,
    ViewTemporalContext, ViewTemporalCuts, sampler_layout_entry, texture_layout_entry,
};
pub use traits::{
    MIN_GLYPH_ATLAS_BYTES, RenderPass, RenderPresentationHook, RenderViewPass, TargetPresentation,
    TargetPresentations,
};
pub use view_frame_context_3d::{ViewFrameContext3d, ViewFrameInputs3d};
pub use view_history::ViewHistory;

pub(super) use resources::HistoryGroup;
