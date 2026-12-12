use nara_asset::{AssetSlotRevision, AssetVersion, Handle, tilemap::TileSetAsset};
use nara_core::AssetId;
use nara_ecs::Component;

/// The tileset request and validation status shared by presentation and physics.
#[derive(Component)]
pub struct TilemapAsset {
    pub id: AssetId,
    pub source_generation: u64,
    pub handle: Option<Handle<TileSetAsset>>,
    pub requested_version: Option<AssetVersion>,
    pub revision: Option<AssetSlotRevision>,
    pub valid: bool,
}

impl TilemapAsset {
    /// The resident tileset if the grid and its tile indices have passed validation.
    #[must_use]
    pub fn ready(&self) -> Option<(Handle<TileSetAsset>, &AssetSlotRevision)> {
        if !self.valid {
            return None;
        }
        Some((self.handle?, self.revision.as_ref()?))
    }
}
