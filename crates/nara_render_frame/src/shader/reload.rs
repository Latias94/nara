use nara_asset::AssetStates;
use nara_asset_core::{Asset, AssetHandleId, AssetVersion, Assets, Handle, LoadState};
use nara_ecs::World;

/// A shader import or decode failure for a runtime asset handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShaderAssetFailure<'a> {
    pub handle: AssetHandleId,
    /// The published asset version still available for drawing, if any.
    pub usable_version: Option<AssetVersion>,
    pub message: &'a str,
}

impl<'a> ShaderAssetFailure<'a> {
    /// Reads the current failure, including the diagnostic from the project shader importer.
    #[must_use]
    pub fn for_handle<T: Asset>(world: &'a World, handle: Handle<T>) -> Option<Self> {
        let states = world.get_resource::<AssetStates>()?;
        let state = states.state(handle.id())?;
        let LoadState::Failed { message } = state.load_state() else {
            return None;
        };
        let resident = world
            .get_resource::<Assets<T>>()
            .filter(|assets| assets.get(handle).is_some())
            .map(|assets| assets.slot_revision(handle));
        if resident.as_ref() != states.published_slot_revision(handle.id()) {
            return None;
        }
        Some(Self {
            handle: handle.id(),
            usable_version: state.usable_version(),
            message,
        })
    }
}
