#![forbid(unsafe_code)]
use nara_gameplay::{fixture::*, *};

#[test]
fn preorder_materializes_only_segment_ancestors_and_reserves_zero() {
    let tags = tags::materialize_tags(&[
        "a_".into(),
        "a0.leaf".into(),
        "a.1.b".into(),
        "a.1".into(),
        "a.1.b".into(),
    ])
    .unwrap();
    assert_eq!(
        tags.iter()
            .map(|t| (t.path.as_str(), t.parent, t.subtree_end_exclusive))
            .collect::<Vec<_>>(),
        vec![
            ("a", None, 4),
            ("a.1", Some(TagId(1)), 4),
            ("a.1.b", Some(TagId(2)), 4),
            ("a0", None, 6),
            ("a0.leaf", Some(TagId(4)), 6),
            ("a_", None, 7)
        ]
    );
    for path in ["", ".a", "a.", "a..b", "a-b", "A", "é"] {
        assert!(tags::materialize_tags(&[path.into()]).is_err());
    }
    assert!(tags::materialize_tags(&["a".repeat(128)]).is_ok());
    assert!(tags::materialize_tags(&["a".repeat(129)]).is_err());
    assert!(tags::materialize_tags(&[vec!["x"; 17].join(".")]).is_err());
}

#[test]
fn expanded_count_and_exclusive_end_cross_the_u16_boundary() {
    let mut paths: Vec<_> = (0..65534).map(|i| format!("root.t{i}")).collect();
    let table = tags::materialize_tags(&paths).unwrap();
    assert_eq!(table[0].subtree_end_exclusive, 65536);
    assert_eq!(table.last().unwrap().id, TagId(65535));
    paths.push("root.extra".into());
    assert!(matches!(
        tags::materialize_tags(&paths),
        Err(GameplayError::LimitExceeded { actual: 65536, .. })
    ));
}

#[test]
fn grants_keep_source_multiplicity_and_validate_even_unreachable_queries() {
    use TagQuery::*;
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let tags = &mut state.actors.values_mut().next().unwrap().tags;
    let source = TagSource::External(7);
    for s in [source, source, TagSource::External(8)] {
        tags::grant(&catalog, tags, TagId(2), s).unwrap();
    }
    assert_eq!(tags.inherited_counts, [(TagId(1), 3), (TagId(2), 3)].into());
    for _ in 0..2 {
        tags::revoke(&catalog, tags, TagId(2), source).unwrap();
    }
    let before = tags.clone();
    assert!(tags::revoke(&catalog, tags, TagId(2), source).is_err());
    assert_eq!(*tags, before);
    assert!(
        tags::matches_query(
            tags,
            &All(vec![
                Has(TagId(1)),
                Exact(TagId(2)),
                None(vec![Exact(TagId(1))]),
                All(vec![]),
                None(vec![])
            ])
        )
        .unwrap()
    );
    assert!(!tags::matches_query(tags, &Any(vec![])).unwrap());
    assert!(tags::matches_query(tags, &Any(vec![Has(TagId(1)), Has(TagId(0))])).is_err());
    let deep = (0..16).fold(Has(TagId(1)), |q, _| All(vec![q]));
    for q in [deep, Any(vec![Has(TagId(1)); 256])] {
        assert!(matches!(
            tags::matches_query(tags, &q),
            Err(GameplayError::LimitExceeded { .. })
        ));
    }
    tags.inherited_counts.insert(TagId(1), u32::MAX);
    let before = tags.clone();
    assert_eq!(
        tags::grant(&catalog, tags, TagId(2), source),
        Err(GameplayError::Overflow)
    );
    assert_eq!(*tags, before);
}

#[test]
fn canonical_four_phase_evaluation_is_order_independent_and_checked() {
    use ModifierOp::*;
    let state = sample_gameplay_state();
    let keys: Vec<_> = state.actors.keys().copied().collect();
    let v = GameplayValue::from_raw;
    let spec = AttributeSpec {
        id: "x".into(),
        min: v(i64::MIN),
        max: v(i64::MAX),
        default_base: v(0),
    };
    let m = |op, value, priority, source, ordinal| AppliedModifier {
        modifier: AttributeModifier {
            attribute_id: "x".into(),
            op,
            value: v(value),
            priority,
        },
        source_actor: keys[source],
        effect_instance_id: EffectInstanceId(1),
        ordinal,
    };
    let eval = |base, mods: &[AppliedModifier]| attributes::evaluate(&spec, v(base), mods);
    assert_eq!(
        eval(i64::MAX, &[m(Add, 1, 1, 0, 0), m(Add, -1, 0, 0, 1)]),
        Ok(v(i64::MAX))
    );
    assert_eq!(
        eval(i64::MAX, &[m(Add, 1, 1, 0, 0)]),
        Err(GameplayError::Overflow)
    );
    let mut mods = vec![m(Multiply, 131072, 0, 0, 0), m(Multiply, 32768, 1, 1, 1)];
    assert_eq!(eval(-3, &mods), Ok(v(-2)));
    mods.extend([
        m(Override, 70, 1, 1, 0),
        m(Override, 20, 1, 0, 0),
        m(Override, 10, 0, 0, 0),
    ]);
    assert_eq!(eval(3, &mods), Ok(v(20)));
    mods.extend([
        m(Min, 30, 0, 0, 0),
        m(Min, 25, 0, 0, 1),
        m(Max, 40, 0, 1, 0),
    ]);
    mods.reverse();
    assert_eq!(eval(3, &mods), Ok(v(30)));
    mods.push(m(Max, 29, 0, 0, 3));
    assert_eq!(eval(3, &mods), Err(GameplayError::InvalidRange));
}

#[test]
fn late_command_failure_and_unified_budget_leave_the_branch_untouched() {
    let catalog = sample_catalog_asset();
    let mut state = sample_gameplay_state();
    let actor = *state.actors.keys().next().unwrap();
    let before = state.clone();
    let effect = |name: &str| GameplayCommand::ApplyEffect {
        source: actor,
        target: actor,
        effect_id: name.into(),
    };
    let mut input = GameplayTickInput {
        commands: vec![
            GameplayCommand::Modify {
                actor,
                delta: AttributeDelta {
                    attribute_id: "health".into(),
                    amount: GameplayValue::from_int_checked(-40).unwrap(),
                },
            },
            effect("heal"),
            effect("missing"),
        ],
        ..Default::default()
    };
    assert!(step_tick(&catalog, &mut state, &input).is_err());
    assert_eq!(state, before);
    input.commands = vec![effect("heal"); 3000];
    assert!(matches!(
        step_tick(&catalog, &mut state, &input),
        Err(GameplayError::LimitExceeded {
            budget: "mutations per tick",
            ..
        })
    ));
    assert_eq!(state, before);
}
