use super::*;

#[test]
fn copyable_revisions_distinguish_stores_generations_and_edits() {
    fn copy<T: Copy>(value: T) -> T {
        value
    }

    let handle = Handle::new(AssetHandleId::from_raw(1));
    let mut assets = Assets::default();
    let mut other = Assets::default();
    assert_ne!(assets.slot_revision(handle), other.slot_revision(handle));
    assets.insert(handle, 10);
    other.insert(handle, 10);
    let initial = assets.slot_revision(handle);
    assert_eq!(copy(initial), initial);
    assert_ne!(initial, other.slot_revision(handle));

    *assets.get_mut(handle).unwrap() = 20;
    let modified = assets.slot_revision(handle);
    assert_ne!(modified, initial);
    assert!(modified.same_generation(&initial));

    assets.remove(handle);
    assets.insert(handle, 10);
    let reinserted = assets.slot_revision(handle);
    assert_ne!(reinserted, initial);
    assert!(!reinserted.same_generation(&initial));
}

#[test]
fn mutable_iteration_updates_only_the_yielded_slot() {
    let first = Handle::new(AssetHandleId::from_raw(1));
    let second = Handle::new(AssetHandleId::from_raw(2));
    let mut assets = Assets::default();
    assert!(first < second);
    assert_eq!(first.to_string(), "1");
    assert!(!assets.contains(first));
    assets.insert(first, 10);
    assets.insert(second, 10);
    assert!(assets.contains(first));
    let first_revision = assets.slot_revision(first);
    let second_revision = assets.slot_revision(second);
    let store_revision = assets.store_revision();

    let (changed, value) = assets.iter_mut().next().unwrap();
    *value = 20;
    assert_eq!(assets.get(changed), Some(&20));
    assert_eq!(assets.values().copied().sum::<i32>(), 30);
    assert_ne!(assets.store_revision(), store_revision);
    assert_eq!(
        assets.slot_revision(first) != first_revision,
        changed == first
    );
    assert_eq!(
        assets.slot_revision(second) != second_revision,
        changed == second
    );
}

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

#[test]
fn vacant_revisions_advance_only_for_the_edited_handle() {
    let mut assets = Assets::default();
    let [handle, other] = [(); 2].map(|_| allocate_anonymous_handle::<u8>().unwrap());
    let unchanged = assets.slot_revision(other);
    let mut previous = assets.slot_revision(handle);
    for value in 0..5 {
        assets.insert(handle, value);
        assert_eq!(assets.remove(handle), Some(value));
        let current = assets.slot_revision(handle);
        assert!(!current.is_resident());
        assert_ne!(current, previous);
        assert_eq!(assets.slot_revision(other), unchanged);
        previous = current;
    }
}
