#[test]
fn loading_releases_the_slot_mutex_and_dropping_the_leader_allows_a_retry() {
    let slot = super::ImportSlot::default();
    let (leader, cached) = slot.begin();
    assert!(cached.is_none());
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Loading
    ));
    drop(leader);
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Failed
    ));
    let (_retry, cached) = slot.begin();
    assert!(cached.is_none());
}
