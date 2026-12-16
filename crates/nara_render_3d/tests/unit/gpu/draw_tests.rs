use super::binding_changed;

#[test]
fn batch_state_binds_only_transitions_and_distinguishes_an_explicit_clear() {
    let mut pipeline = None;
    let mut group = None;
    let mut counts = [0; 2];
    for (p, g) in [
        (1, None),
        (1, None),
        (1, Some(2)),
        (3, Some(2)),
        (3, None),
        (3, Some(2)),
    ] {
        counts[0] += usize::from(binding_changed(&mut pipeline, p));
        counts[1] += usize::from(binding_changed(&mut group, g));
    }
    assert_eq!(counts, [2, 4]);
    assert!(binding_changed(&mut None, 3));
}
