mod budget;
mod material;
mod zones;
pub use budget::*;
pub use material::*;
pub use zones::*;
#[derive(Default, nara_ecs::Resource)]
pub(crate) struct AcousticCache {
    pub high: std::collections::HashMap<nara_ecs::Entity, f32>,
    #[cfg(feature = "occlusion-3d")]
    pub failures: u64,
}
