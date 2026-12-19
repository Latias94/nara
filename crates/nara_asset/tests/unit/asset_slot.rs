use super::*;

#[test]
fn asset_slot_conversions_keep_the_three_storage_kinds_distinct() {
    let id: AssetId = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let product = AssetSlot::<u32>::from(id);
    assert_eq!(product.product_ref(), Some(AssetProductRef::primary(id)));
    assert_eq!(product.handle_ref(), None);
    assert!(!product.is_inline());

    let handle = Handle::new(crate::AssetHandleId::from_raw(1));
    let resident = AssetSlot::<u32>::from(handle);
    assert_eq!(resident.handle_ref(), Some(handle));
    assert!(!resident.is_inline());

    let inline = AssetSlot::<u32>::inline(5);
    assert_eq!(inline.handle_ref(), None);
    assert!(inline.is_inline());
}
