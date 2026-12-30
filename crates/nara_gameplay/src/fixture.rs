//! Stable in-memory fixtures shared by simulation, cooking and runtime tests.
use crate::*;
use std::num::NonZeroU32;

pub fn sample_catalog_spec() -> GameplayCatalogSpec {
    let value = |v| GameplayValue::from_int_checked(v).unwrap();
    let volume = HitShape::TwoD(HitShape2d::Circle {
        center: Position2::default(),
        radius: SpatialUnits::new(1024).unwrap(),
    });
    GameplayCatalogSpec {
        catalog_id: "relay".into(),
        rules_version: 1,
        tags: vec![
            GameplayTagSpec {
                id: TagId(1),
                path: "state".into(),
                parent: None,
                subtree_end_exclusive: 3,
            },
            GameplayTagSpec {
                id: TagId(2),
                path: "state.ready".into(),
                parent: Some(TagId(1)),
                subtree_end_exclusive: 3,
            },
        ],
        attributes: vec![AttributeSpec {
            id: "health".into(),
            min: value(0),
            default_base: value(100),
            max: value(100),
        }],
        effects: vec![GameplayEffectSpec {
            id: "heal".into(),
            duration: EffectDuration::Instant,
            clock: EffectClock::GlobalSim,
            period: None,
            scope: StackScope::ByTarget,
            stacking: None,
            requires: None,
            grants: vec![],
            modifiers: vec![],
            on_apply: vec![AttributeDelta {
                attribute_id: "health".into(),
                amount: value(5),
            }],
            periodic: vec![],
            on_expire: vec![],
        }],
        abilities: vec![AbilitySpec {
            id: "strike".into(),
            action_id: "attack".into(),
            duration: ActionTick(6),
            cooldown: TickSpan(2),
            requires: None,
            costs: vec![],
            windows: vec![ActionWindow {
                id: "swing".into(),
                start: ActionTick(1),
                end: ActionTick(4),
                ordinal: 0,
                kind: WindowKind::Hitbox(HitboxSpec {
                    shape: volume,
                    mask: CollisionMask::ALL,
                    group: HitGroupId(1),
                    pulse_interval: NonZeroTickSpan::new(2),
                    damage: DamageSpec {
                        attribute_id: "health".into(),
                        amount: value(10),
                        stagger: TickSpan(2),
                        attacker_hitstop: TickSpan(1),
                        target_hitstop: TickSpan(1),
                        effects: vec![],
                    },
                }),
            }],
            events: vec![PointEvent {
                tick: ActionTick(1),
                ordinal: 1,
                kind: PointEventKind::Present("swing".into()),
            }],
            combos: vec![],
        }],
        interactables: vec![InteractableSpec {
            id: "station".into(),
            volume,
            boundary: BoundaryPolicy::Inclusive,
            mode: InteractionMode::Hold,
            action_id: "use".into(),
            prompt_key: "station.use".into(),
            required_ticks: NonZeroU32::new(30).unwrap(),
            minimum_facing_q15: OMNIDIRECTIONAL,
            priority: 1,
            requires: None,
            cooldown: TickSpan(60),
            cooldown_scope: CooldownScope::Shared,
            one_shot: true,
            effects: vec!["heal".into()],
        }],
    }
}

/// Uses a fixture-only identity while the canonical encoder is unavailable.
/// The token must never be used to authenticate or admit a cooked asset.
pub fn sample_catalog_asset() -> GameplayCatalogAsset {
    let spec = sample_catalog_spec();
    let digest = CatalogDigest(*b"relay-fixture-v1................");
    #[cfg(feature = "cooked")]
    let digest = match crate::wire::encode_cooked(&spec) {
        Ok(bytes) => crate::wire::catalog_digest(&bytes),
        Err(GameplayError::InvalidState) => digest,
        Err(error) => panic!("invalid gameplay fixture: {error}"),
    };
    GameplayCatalogAsset::new(spec, digest)
}

pub fn sample_gameplay_state() -> GameplayState {
    let catalog = sample_catalog_asset();
    let mut state = GameplayState::new(catalog.binding());
    for id in [1, 2] {
        let key = ActorKey {
            entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([id; 16]).unwrap()),
            incarnation: 1,
        };
        state.actors.insert(key, GameplayActor::new(key, &catalog));
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actor_incarnations_and_branch_intents_are_independent() {
        let mut state = sample_gameplay_state();
        let actor = *state.actors.keys().next().unwrap();
        let attack = AttackId {
            source: AttackSource::Local,
            actor,
            activation_serial: 7,
        };
        let hit = HitKey {
            attack,
            group: HitGroupId(1),
            pulse: 0,
            target: actor,
        };
        let respawn = ActorKey {
            incarnation: actor.incarnation + 1,
            ..actor
        };
        let ledger = &mut state.actors.get_mut(&actor).unwrap().combat.consumed_hits;
        assert!(ledger.insert(hit));
        assert!(!ledger.insert(hit));
        assert!(ledger.insert(HitKey {
            target: respawn,
            ..hit
        }));
        assert!(ledger.insert(HitKey { pulse: 1, ..hit }));
        let mut branch = state.clone();
        branch.pending_settled_effects.push(PendingSettledEffect {
            sim_tick: branch.sim_tick,
            actor,
            ordinal: 0,
            effect_id: "unlocked".into(),
            payload: vec![1],
        });
        assert!(state.pending_settled_effects.is_empty());
        assert_ne!(branch, state);
    }

    #[test]
    fn fixture_links_are_resolvable() {
        let catalog = sample_catalog_asset();
        let state = sample_gameplay_state();
        assert_eq!(catalog.binding(), state.binding);
        assert_eq!(state.actors.len(), 2);
        assert_eq!(catalog.tag_id("state.ready"), Some(TagId(2)));
        assert_eq!(catalog.tag_id("state.read"), None);
        assert!(catalog.tag(TagId(0)).is_none());
        let station = catalog.interactable(&"station".into()).unwrap();
        let heal = catalog.effect(&station.effects[0]).unwrap();
        assert!(catalog.attribute(&heal.on_apply[0].attribute_id).is_some());
        assert!(catalog.ability(&"strike".into()).is_some());
    }
}
