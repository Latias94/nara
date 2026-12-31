#![cfg(all(
    feature = "cook",
    any(target_os = "linux", target_os = "macos", windows)
))]

use nara_gameplay::{fixture::sample_catalog_spec, *};
use std::num::NonZeroU32;

fn ron_source(spec: &GameplayCatalogSpec) -> String {
    ron::to_string(spec).unwrap()
}
fn reject(spec: &GameplayCatalogSpec) {
    assert!(encode_cooked(spec).is_err());
    assert!(compile_catalog(spec).is_err());
    assert!(parse_ron(&ron_source(spec)).is_err());
}
fn bad_bytes(bytes: &[u8]) {
    assert_eq!(
        validate_cooked(bytes).unwrap_err(),
        decode_cooked(bytes).unwrap_err()
    );
}

#[test]
fn v1_layout_is_stable_independently_of_the_decoder() {
    let source = r#"(catalog_id:"g",rules_version:16909060,tags:[
        (id:(1),path:"a",parent:None,subtree_end_exclusive:2)
    ],attributes:[],effects:[],abilities:[],interactables:[])"#;
    let expected: &[u8] = &[
        b'N', b'G', b'L', b'Y', 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'g', 4, 3, 2,
        1, // catalog and rules
        1, 0, 0, 0, 1, 0, 1, 0, 0, 0, b'a', 0, 2, 0, 0, 0, // one root
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // remaining tables
    ];
    assert_eq!(compile_ron(source).unwrap(), expected);
    assert_eq!(
        decode_cooked(expected).unwrap().spec(),
        &parse_ron(source).unwrap()
    );
}

#[test]
fn fixture_has_one_canonical_encoding_and_digest() {
    let spec = sample_catalog_spec();
    let source = ron_source(&spec);
    assert_eq!(parse_ron(&source).unwrap(), spec);
    let bytes = compile_ron(&source).unwrap();
    assert_eq!(&bytes[..12], b"NGLY\x01\0\0\0\0\0\0\0");
    let asset = decode_cooked(&bytes).unwrap();
    assert_eq!(asset.spec(), &spec);
    assert_eq!(asset, compile_catalog(&spec).unwrap());
    assert_eq!(asset.digest().0, *blake3::hash(&bytes).as_bytes());
    assert_eq!(bytes, encode_cooked(asset.spec()).unwrap());
    assert_eq!(bytes, compile_ron(&ron_source(asset.spec())).unwrap());
    validate_cooked(&bytes).unwrap();
}

#[test]
fn header_counts_utf8_boolean_and_exact_end_fail_closed() {
    let bytes = encode_cooked(&sample_catalog_spec()).unwrap();
    for end in 0..bytes.len() {
        bad_bytes(&bytes[..end]);
    }
    for offset in [
        0,
        4,
        6,
        8,
        16,
        25,
        26,
        27,
        28,
        bytes.len() - 13,
        bytes.len() - 14,
    ] {
        let mut bad = bytes.clone();
        bad[offset] = 0xff;
        bad_bytes(&bad);
    }
    let mut trailing = bytes;
    trailing.push(0);
    bad_bytes(&trailing);
    bad_bytes(&vec![0; GameplayLimits::MAX.max_cooked_bytes + 1]);
    assert!(matches!(
        parse_ron(&" ".repeat(MAX_GAMEPLAY_SOURCE_BYTES + 1)),
        Err(GameplayError::LimitExceeded { .. })
    ));
}

#[test]
fn authored_order_is_normalized_but_wire_tables_must_be_strictly_ordered() {
    let mut c = sample_catalog_spec();
    let mut other = c.attributes[0].clone();
    other.id = "energy".into();
    c.attributes.push(other);
    assert!(encode_cooked(&c).is_err());
    let mut bytes = compile_ron(&ron_source(&c)).unwrap();
    c.attributes.reverse();
    assert_eq!(bytes, encode_cooked(&c).unwrap());
    let index = bytes.windows(6).position(|s| s == b"energy").unwrap();
    for name in [b"zzzzzz", b"health"] {
        bytes[index..index + 6].copy_from_slice(name);
        bad_bytes(&bytes);
    }
    c.attributes[0].id = "health".into();
    reject(&c);
}

#[test]
fn cooked_rules_reject_unexecutable_commands_and_queries() {
    let mut c = sample_catalog_spec();
    c.effects[0].grants.push(TagId(1));
    reject(&c);
    let mut c = sample_catalog_spec();
    c.abilities[0].costs.push(AttributeDelta {
        attribute_id: "health".into(),
        amount: GameplayValue::from_raw(-1),
    });
    reject(&c);
    let mut c = sample_catalog_spec();
    let WindowKind::Hitbox(h) = &mut c.abilities[0].windows[0].kind else {
        unreachable!()
    };
    h.damage.amount = GameplayValue::from_raw(-1);
    reject(&c);
    let mut c = sample_catalog_spec();
    let mut q = TagQuery::Has(TagId(1));
    for _ in 0..GameplayLimits::MAX.max_tag_depth {
        q = TagQuery::All(vec![q]);
    }
    c.abilities[0].requires = Some(q);
    reject(&c);
}

#[test]
fn tag_ancestors_are_materialized_and_all_references_follow_authored_ids() {
    let mut c = sample_catalog_spec();
    c.tags = ["a0", "a_", "a.b.c"]
        .into_iter()
        .enumerate()
        .map(|(i, path)| GameplayTagSpec {
            path: path.into(),
            id: TagId(i as u16 + 1),
            parent: None,
            subtree_end_exclusive: 0,
        })
        .collect();
    c.effects[0].duration = EffectDuration::Infinite;
    c.effects[0].grants = vec![TagId(3)];
    c.abilities[0].requires = Some(TagQuery::All(vec![
        TagQuery::Exact(TagId(1)),
        TagQuery::None(vec![TagQuery::Has(TagId(2))]),
    ]));
    let asset = compile_catalog(&c).unwrap();
    assert_eq!(asset.tag_id("a.b"), Some(TagId(2)));
    assert_eq!(asset.tags[0].subtree_end_exclusive, 4);
    assert_eq!(asset.tags[2].parent, Some(TagId(2)));
    assert_eq!(asset.effects[0].grants, [TagId(3)]);
    assert_eq!(
        asset.abilities[0].requires,
        Some(TagQuery::All(vec![
            TagQuery::Exact(TagId(4)),
            TagQuery::None(vec![TagQuery::Has(TagId(5))])
        ]))
    );
    let mut bytes = compile_ron(&ron_source(&c)).unwrap();
    assert_eq!(asset, decode_cooked(&bytes).unwrap());
    // First tag starts after header, catalog identity, rules version and count.
    let tag = 12 + 4 + 5 + 4 + 4;
    for offset in [tag, tag + 7, tag + 8] {
        bytes[offset] ^= 2;
        bad_bytes(&bytes);
        bytes[offset] ^= 2;
    }
    for bad in [
        ".a",
        "a.",
        "a..b",
        "A",
        "a-0",
        "a0",
        "a.b.c.d.e.f.g.h.i.j.k.l.m.n.o.p.q",
    ] {
        c.tags[2].path = bad.into();
        reject(&c);
    }
}

#[test]
fn semantic_errors_do_not_reach_a_catalog_binding() {
    let cases: &[fn(&mut GameplayCatalogSpec)] = &[
        |c| c.catalog_id.0 = "é".repeat(65),
        |c| c.attributes[0].max = GameplayValue::ZERO,
        |c| c.tags[0].id = TagId(2),
        |c| c.tags[0].parent = Some(TagId(2)),
        |c| c.effects[0].period = NonZeroU32::new(2),
        |c| c.effects[0].stacking = Some(StackingPolicy::Independent),
        |c| {
            c.effects[0].modifiers.push(AttributeModifier {
                attribute_id: "health".into(),
                op: ModifierOp::Multiply,
                value: GameplayValue::ONE,
                priority: 0,
            })
        },
        |c| c.effects[0].on_apply[0].attribute_id = "missing".into(),
        |c| c.effects[0].on_expire.push("heal".into()),
        |c| c.abilities[0].events[0].tick = ActionTick(6),
        |c| c.abilities[0].windows[0].end = ActionTick(1),
        |c| {
            c.abilities[0].windows[0].kind = WindowKind::Cancel {
                abilities: vec!["absent".into()],
            }
        },
        |c| c.interactables[0].effects = vec!["absent".into()],
        |c| c.interactables[0].requires = Some(TagQuery::Has(TagId(0))),
        |c| {
            c.interactables[0].volume = HitShape::ThreeD(HitShape3d::Aabb {
                min: Position3::new(0, 0, 1).unwrap(),
                max: Position3::default(),
            })
        },
        |c| {
            c.abilities[0].windows[0].kind = WindowKind::Hurtbox(HurtboxSpec {
                mask: CollisionMask::ALL,
                shape: HitShape::TwoD(HitShape2d::Circle {
                    center: Position2::default(),
                    radius: SpatialUnits::new(-1).unwrap(),
                }),
            })
        },
    ];
    for mutate in cases {
        let mut c = sample_catalog_spec();
        mutate(&mut c);
        reject(&c);
    }
}

#[test]
fn only_cycles_with_progress_are_legal() {
    let mut c = sample_catalog_spec();
    let mut other = c.abilities[0].clone();
    other.id = "dash".into();
    c.abilities.push(other);
    for (ability, target) in c.abilities.iter_mut().zip(["dash", "strike"]) {
        ability.combos.push(ComboTransition {
            action_id: "attack".into(),
            target: target.into(),
            start: ActionTick(0),
            end: ability.duration,
            priority: -1,
            requires: Some(TagQuery::Exact(TagId(2))),
        });
    }
    c.abilities.reverse();
    reject(&c);
    c.abilities[0].combos[0].start = ActionTick(1);
    assert_eq!(
        decode_cooked(&compile_ron(&ron_source(&c)).unwrap())
            .unwrap()
            .spec(),
        &c
    );
}

#[test]
fn query_and_cumulative_record_budgets_include_children() {
    let mut c = sample_catalog_spec();
    c.effects[0].requires = Some(TagQuery::Any(vec![TagQuery::Has(TagId(1)); 255]));
    let bytes = encode_cooked(&c).unwrap();
    validate_cooked(&bytes).unwrap();
    c.effects[0].requires = Some(TagQuery::Any(vec![TagQuery::Has(TagId(1)); 256]));
    reject(&c);
    c.effects[0].requires = None;
    c.abilities[0].costs =
        vec![c.effects[0].on_apply[0].clone(); GameplayLimits::MAX.max_records - 10];
    let mut bytes = encode_cooked(&c).unwrap();
    validate_cooked(&bytes).unwrap();
    c.abilities[0].costs.push(c.effects[0].on_apply[0].clone());
    assert!(matches!(
        encode_cooked(&c),
        Err(GameplayError::LimitExceeded { .. })
    ));
    let count = bytes.len() - 12;
    bytes[count..count + 4].copy_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(b"\x04\0\0\0heal");
    bad_bytes(&bytes);
}

#[test]
fn signed_values_nonzero_intervals_and_spatial_bounds_survive_wire() {
    let mut c = sample_catalog_spec();
    let effect = &mut c.effects[0];
    effect.duration = EffectDuration::Finite(NonZeroU32::MAX);
    effect.clock = EffectClock::TargetActorLocal;
    effect.scope = StackScope::BySource;
    effect.period = NonZeroU32::new(1);
    effect.periodic = effect.on_apply.clone();
    effect.stacking = Some(StackingPolicy::Stack {
        max: NonZeroU32::MAX,
        refresh_duration: true,
    });
    effect.modifiers.push(AttributeModifier {
        attribute_id: "health".into(),
        op: ModifierOp::Add,
        value: GameplayValue::from_raw(i64::MIN),
        priority: i32::MIN,
    });
    let i = &mut c.interactables[0];
    i.volume = HitShape::ThreeD(HitShape3d::Sphere {
        center: Position3::new(-SpatialUnits::LIMIT, 0, SpatialUnits::LIMIT).unwrap(),
        radius: SpatialUnits::new(SpatialUnits::LIMIT).unwrap(),
    });
    i.mode = InteractionMode::WhileInside {
        interval: NonZeroU32::MAX,
    };
    i.minimum_facing_q15 = -20;
    i.boundary = BoundaryPolicy::Exclusive;
    let bytes = compile_ron(&ron_source(&c)).unwrap();
    assert_eq!(decode_cooked(&bytes).unwrap().spec(), &c);
    let volume = bytes.windows(7).position(|s| s == b"station").unwrap() + 7;
    for (offset, value) in [(2, i32::MIN), (14, -1), (20, 0)] {
        let mut bad = bytes.clone();
        bad[volume + offset..volume + offset + 4].copy_from_slice(&value.to_le_bytes());
        bad_bytes(&bad);
    }
    let source = ron_source(&c).replace("-9223372036854775808", "9223372036854775808");
    assert!(parse_ron(&source).is_err());
}

#[test]
fn last_tag_has_a_wide_exclusive_end_and_materialization_obeys_tag_limit() {
    let mut c = GameplayCatalogSpec {
        catalog_id: "full".into(),
        rules_version: 1,
        tags: vec![],
        attributes: vec![],
        effects: vec![],
        abilities: vec![],
        interactables: vec![],
    };
    for n in 1..=u16::MAX {
        c.tags.push(GameplayTagSpec {
            id: TagId(n),
            path: format!("a{n:05}"),
            parent: None,
            subtree_end_exclusive: u32::from(n) + 1,
        });
    }
    let asset = decode_cooked(&encode_cooked(&c).unwrap()).unwrap();
    assert_eq!(asset.tags.last().unwrap().subtree_end_exclusive, 65536);
    c.tags[0].path = "new.child".into();
    assert!(matches!(
        compile_catalog(&c),
        Err(GameplayError::LimitExceeded { budget: "tags", .. })
    ));
}
