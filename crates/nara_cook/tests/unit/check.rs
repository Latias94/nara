use super::*;

#[test]
fn delivery_deduplicates_by_root_code_even_when_messages_change() {
    use crate::delivery::DeliveryError;
    let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let owner: nara_core::AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let error = DeliveryError::Dependency {
        chain: vec![
            nara_asset::AssetProductRef::primary(owner),
            nara_asset::AssetProductRef::primary(id),
        ],
        source: Box::new(DeliveryError::Asset {
            id,
            path: "assets/test.png".into(),
            message: "invalid image".into(),
        }),
    };
    let mut inventory = Diagnostic::from(error.root_error());
    inventory.message = "inventory rejected the header".into();
    let mut other = inventory.clone();
    other.code = "nara.import.other".into();
    let mut entries = vec![inventory];
    append_delivery_diagnostics(&mut entries, vec![Diagnostic::from(&error), other.clone()]);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].dependency_chain.len(), 2);
    assert_eq!(entries[1], other);
}
