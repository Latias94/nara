include!("../../fixtures/font_collection.rs");
use super::*;
use nara_asset_formats::font::{FontContainer, FontFaceError};

#[test]
fn all_directories_are_checked_before_cache_admission() {
    use nara_asset::{AssetProductRef, NpakEntryKind};
    let id = AssetProductRef::primary("0193a100-1111-7000-8000-000000000701".parse().unwrap());
    let mut bytes = collection();
    let decode = |bytes: &[u8]| {
        crate::delivery::product_validation::decode(id, NpakEntryKind::Font, bytes, &[]).is_ok()
    };
    let meta = nara_asset::AssetMeta::from_ron(format!(
        r#"(id:"{}", importer:"{}", settings:())"#,
        id.source_id(),
        nara_asset::FONT_IMPORTER
    ))
    .unwrap();
    let ctx = nara_asset::ImportContext::new(&meta, "desktop");
    let registry = crate::delivery::default_importers().unwrap();
    assert!(registry.import(&bytes, &ctx).is_ok());
    assert!(decode(&bytes));
    bytes[16..20].fill(0xff);
    assert!(FontFace::validate_bytes(&bytes, 0).is_ok());
    assert_eq!(
        FontContainer::validate_bytes(&bytes),
        Err(FontFaceError::Malformed)
    );
    assert!(FontContainer::from_bytes(bytes.clone()).is_err());
    assert!(registry.import(&bytes, &ctx).is_err());
    assert!(!decode(&bytes));
}
