use super::*;

#[test]
fn counter_rotates_generation_instead_of_reusing_an_exhausted_identity() {
    let store = Arc::new(());
    let mut counter = RevisionCounter {
        generation: Arc::new(()),
        revision: u64::MAX,
    };
    let exhausted = RevisionIdentity::capture(&store, Some(&counter));

    counter.advance();

    assert!(RevisionIdentity::capture(&store, Some(&counter)) != exhausted);
}
