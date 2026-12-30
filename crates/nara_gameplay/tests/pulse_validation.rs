#![cfg(feature = "cooked")]

use nara_gameplay::{fixture::sample_catalog_spec, *};

fn overlapping_windows(n: u32) -> GameplayCatalogSpec {
    let mut spec = sample_catalog_spec();
    let ability = &mut spec.abilities[0];
    let template = ability.windows.remove(0);
    ability.windows = (2..n + 2)
        .map(|ordinal| ActionWindow {
            id: WindowId(format!("hit-{ordinal}")),
            ordinal,
            ..template.clone()
        })
        .collect();
    spec
}

#[test]
fn equal_damage_skips_pair_work_but_a_shared_pulse_still_rejects_conflicts() {
    let mut spec = overlapping_windows(8192);
    encode_cooked(&spec).unwrap();
    let last = spec.abilities[0].windows.last_mut().unwrap();
    let WindowKind::Hitbox(hit) = &mut last.kind else {
        unreachable!()
    };
    hit.damage.amount = GameplayValue::ONE;
    assert!(matches!(
        encode_cooked(&spec),
        Err(GameplayError::InvalidCatalog { reason, .. })
            if reason == "conflicting damage for a shared hit pulse"
    ));
}

#[test]
fn different_pulse_numbers_can_overlap_within_the_comparison_budget() {
    let mut spec = overlapping_windows(1026);
    // The first cohort is already on pulse 1 when the second starts pulse 0.
    for window in &mut spec.abilities[0].windows[513..] {
        window.start = ActionTick(3);
        let WindowKind::Hitbox(hit) = &mut window.kind else {
            unreachable!()
        };
        hit.damage.amount = GameplayValue::ONE;
    }
    assert!(matches!(
        encode_cooked(&spec),
        Err(GameplayError::LimitExceeded {
            budget: "hit pulse comparisons",
            ..
        })
    ));
    spec.abilities[0].windows.truncate(514);
    encode_cooked(&spec).unwrap();
}
