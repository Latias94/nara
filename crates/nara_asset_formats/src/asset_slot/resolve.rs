use nara_asset_core::{Asset, AssetHandleId, AssetServer, AssetState, Assets, LoadState};

use super::{AssetResolution, AssetResolutionState, AssetSlot};

/// Reads a slot against the current identity index and publication state.
pub fn resolve_slot<'a, 'state, T: Asset>(
    slot: Option<&'a AssetSlot<T>>,
    server: Option<&AssetServer>,
    publication: impl FnOnce(AssetHandleId) -> Option<&'state AssetState>,
    assets: Option<&'a Assets<T>>,
) -> AssetResolution<'a, T> {
    use AssetResolutionState::{Absent, Failed, Pending, Ready, Stale};

    let handle = match slot {
        None => {
            return AssetResolution {
                state: Absent,
                value: None,
                handle: None,
            };
        }
        Some(AssetSlot::Inline(value)) => {
            return AssetResolution {
                state: Ready,
                value: Some(value),
                handle: None,
            };
        }
        Some(AssetSlot::Handle(handle)) => Some(*handle),
        Some(AssetSlot::Product(reference)) => {
            server.and_then(|server| server.get_product_handle(*reference))
        }
    };
    let status = handle.and_then(|handle| publication(handle.id()));
    let value = handle.and_then(|handle| {
        let assets = assets?;
        let published = status.is_none_or(|state| {
            state
                .published_value_for::<T>(Some(assets.slot_revision(handle)))
                .is_some()
        });
        published.then(|| assets.get(handle)).flatten()
    });
    let state = match (status.map(|state| state.load_state()), value.is_some()) {
        (
            Some(LoadState::Failed { .. } | LoadState::Loading | LoadState::NotResident { .. }),
            true,
        ) => Stale,
        (Some(LoadState::Failed { .. }), false) => Failed,
        (_, true) => Ready,
        (Some(LoadState::Loading | LoadState::NotResident { .. }), false) => Pending,
        (None | Some(LoadState::Loaded | LoadState::Removed), false)
            if matches!(slot, Some(AssetSlot::Product(_)))
                || handle.is_some_and(|handle| {
                    server.is_some_and(|server| server.product(handle.id()).is_some())
                }) =>
        {
            Pending
        }
        _ => Absent,
    };
    AssetResolution {
        state,
        value,
        handle,
    }
}
