use super::*;

#[test]
fn same_generation_identifies_only_the_resident_slot() {
    let mut assets = Assets::default();
    let handle = Handle::new(AssetHandleId::from_raw(1));
    let other = Handle::new(AssetHandleId::from_raw(2));
    let missing = assets.slot_revision(handle);
    assert!(!missing.same_generation(&assets.slot_revision(handle)));
    assert!(!missing.was_modified());

    assets.insert(handle, 10);
    let first = assets.slot_revision(handle);
    assert!(!first.was_modified());
    assets.insert(handle, 20);
    let replacement = assets.slot_revision(handle);
    assert_ne!(first, replacement);
    assert!(first.same_generation(&replacement));
    assert!(replacement.same_generation(&first));
    assert!(replacement.was_modified());

    assets.insert(other, 20);
    assert!(!first.same_generation(&assets.slot_revision(other)));
    let mut another_store = Assets::default();
    another_store.insert(handle, 20);
    assert!(!first.same_generation(&another_store.slot_revision(handle)));

    assets.remove(handle);
    assert!(!first.same_generation(&assets.slot_revision(handle)));
    assert!(!missing.same_generation(&assets.slot_revision(handle)));
    assets.insert(handle, 30);
    assert!(!first.same_generation(&assets.slot_revision(handle)));
    assert!(!assets.slot_revision(handle).was_modified());
}
