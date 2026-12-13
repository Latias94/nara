use super::asset_api::{
    AssetId, AssetProductRef, AssetRecord, AssetSourceKind, AssetSourcePath, ImportedProductId,
};

pub(super) fn product(source: u128, selection: ImportedProductId) -> AssetProductRef {
    AssetProductRef::new(
        AssetId::try_from_uuid(uuid::Uuid::from_u128(source)).unwrap(),
        selection,
    )
}

pub(super) fn auxiliary() -> ImportedProductId {
    ImportedProductId::parse_subproduct("011a8cc0-343a-4b95-8adb-3aa6d81977ed").unwrap()
}

pub(super) fn source_record() -> AssetRecord {
    AssetRecord::new(
        product(1, ImportedProductId::PRIMARY).source_id(),
        AssetSourcePath::new("textures/player.png").unwrap(),
        AssetSourceKind::Image,
    )
}
