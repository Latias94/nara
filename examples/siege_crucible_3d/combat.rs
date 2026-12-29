//! Q16.16 attributes and two 3D action timelines. Gameplay tag segments are lowercase.
use super::{DemoResult, HERO, Orders, ROCK, State, Vec3};
use nara_gameplay::*;
fn actor(id: u8) -> ActorKey {
    ActorKey {
        entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([id; 16]).unwrap()),
        incarnation: 1,
    }
}
fn value(n: i64) -> GameplayValue {
    GameplayValue::from_int_checked(n).unwrap()
}
fn point(p: Vec3) -> Position3 {
    let q = |v: f32| SpatialUnits::new((v * 1024.).round() as i32).unwrap();
    Position3 {
        x: q(p.x),
        y: q(p.y),
        z: q(p.z),
    }
}
fn ability(id: &str, cost: &str, windup: u32, damage: i64, radius: f32) -> AbilitySpec {
    AbilitySpec {
        id: id.into(),
        action_id: id.into(),
        duration: ActionTick(windup + 10),
        cooldown: TickSpan(0),
        requires: None,
        costs: vec![AttributeDelta {
            attribute_id: cost.into(),
            amount: value(10),
        }],
        windows: vec![ActionWindow {
            id: "impact".into(),
            start: ActionTick(windup),
            end: ActionTick(windup + 5),
            ordinal: 0,
            kind: WindowKind::Hitbox(HitboxSpec {
                shape: HitShape::ThreeD(HitShape3d::Sphere {
                    center: Position3::default(),
                    radius: point(Vec3::X * radius).x,
                }),
                mask: CollisionMask::ALL,
                group: HitGroupId(1),
                pulse_interval: None,
                damage: DamageSpec {
                    attribute_id: "integrity".into(),
                    amount: value(damage),
                    stagger: TickSpan(0),
                    attacker_hitstop: TickSpan(4),
                    target_hitstop: TickSpan(4),
                    effects: vec![],
                },
            }),
        }],
        events: vec![],
        combos: vec![],
    }
}
pub fn setup() -> DemoResult<(GameplayRuntime, GameplayState)> {
    let spec = GameplayCatalogSpec {
        catalog_id: "iron_bastion".into(),
        rules_version: 1,
        tags: tags::materialize_tags(&[
            "gate.intact".into(),
            "gate.breached".into(),
            "combat.hitstop".into(),
        ])?,
        attributes: ["integrity", "rally", "stamina"]
            .map(|id| AttributeSpec {
                id: id.into(),
                min: value(0),
                default_base: value(100),
                max: value(100),
            })
            .to_vec(),
        abilities: vec![
            ability("catapult", "rally", 27, 100, 1.05),
            ability("hammer", "stamina", 6, 25, 2.),
        ],
        effects: vec![],
        interactables: vec![],
    };
    let catalog = decode_cooked(&encode_cooked(&spec)?)?;
    let mut state = GameplayState::new(catalog.binding());
    for id in 1..=3 {
        let key = actor(id);
        state.actors.insert(key, GameplayActor::new(key, &catalog));
    }
    tag(&mut state, &catalog, "gate.intact", true)?;
    Ok((GameplayRuntime::new(catalog), state))
}
fn tag(
    state: &mut GameplayState,
    catalog: &GameplayCatalogAsset,
    path: &str,
    on: bool,
) -> Result<(), GameplayError> {
    let id = catalog.tag_id(path).unwrap();
    let tags = &mut state.actors.get_mut(&actor(1)).unwrap().tags;
    if on != tags.inherited_counts.contains_key(&id) {
        let change = if on { tags::grant } else { tags::revoke };
        change(catalog, tags, id, TagSource::Actor(actor(1)))?;
    }
    Ok(())
}
impl State {
    pub fn stats(&self) -> [i64; 3] {
        [(1, "integrity"), (2, "stamina"), (3, "rally")].map(|(id, key)| {
            self.game.actors[&actor(id)].attributes.current[&key.into()].raw()
                / GameplayValue::SCALE
        })
    }
    pub fn swing(&self) -> f32 {
        self.game.actors[&actor(2)]
            .combat
            .active_attack
            .as_ref()
            .map_or(0., |a| (a.cursor.0 as f32 * 0.22).sin())
    }
    pub fn fight(
        &mut self,
        runtime: &GameplayRuntime,
        input: Orders,
    ) -> Result<bool, GameplayError> {
        let mut frame = GameplayTickInput {
            sim_tick: self.game.sim_tick,
            ..Default::default()
        };
        let launch = input.fire && self.launch == 0 && self.breach == 0;
        if launch {
            self.launch = self.tick;
        }
        for (key, id, request, body) in [
            (actor(2), "hammer", input.strike, HERO),
            (actor(3), "catapult", launch, ROCK),
        ] {
            if request && self.game.actors[&key].combat.active_attack.is_none() {
                frame
                    .commands
                    .push(GameplayCommand::Transition(TransitionRequest {
                        actor: key,
                        ability_id: id.into(),
                        input_token: None,
                    }));
            }
            frame
                .combat
                .origins
                .push((key, point(self.poses[body].translation)));
        }
        if self.breach == 0 {
            frame.combat.hurtboxes.push(HurtboxProjection {
                actor: actor(1),
                mask: CollisionMask::ALL,
                shape: HitShape::ThreeD(HitShape3d::Aabb {
                    min: point(Vec3::new(-3., 0., -0.22)),
                    max: point(Vec3::new(3., 4., 0.22)),
                }),
            });
        }
        let tick_before = self.game.actors[&actor(1)].clock.tick;
        let out = runtime.step(&mut self.game, &frame)?;
        // ActorClock skips advancing its tick on exact hitstop freeze frames.
        self.frozen = self.game.actors[&actor(1)].clock.tick == tick_before;
        let catalog = runtime.catalog().unwrap();
        tag(&mut self.game, catalog, "combat.hitstop", self.frozen)?;
        if self.breach == 0 && self.stats()[0] == 0 {
            self.breach = self.tick;
            tag(&mut self.game, catalog, "gate.intact", false)?;
            tag(&mut self.game, catalog, "gate.breached", true)?;
        }
        Ok(!out.hits.hits.is_empty())
    }
}
// The runtime-only gameplay feature has no portable serializer. Encode the
// closed catalog's mutable state explicitly, and reject any new state domains
// until the example gives them a canonical representation.
pub fn encode(
    game: &GameplayState,
    d: &mut nara_input::replay::CanonicalDigest,
) -> Result<(), super::NetError> {
    use super::NetError;
    let invalid = NetError::InvalidConfig("unsupported siege gameplay state");
    if game.actors.len() != 3
        || !game.pending_settled_effects.is_empty()
        || game.interactions != InteractionState::default()
        || game.input != GameplayInputBuffer::default()
    {
        return Err(invalid);
    }
    d.push_bytes(&game.binding.catalog_digest.0);
    d.push_u64(game.sim_tick.0);
    d.push_u64(game.revision);
    d.push_u64(game.next_effect_instance.0);
    for id in 1..=3 {
        let a = &game.actors[&actor(id)];
        let c = &a.combat;
        if a.key != actor(id)
            || !a.effects.is_empty()
            || a.coyote != CoyoteState::default()
            || c.retired_external_through.is_some()
        {
            return Err(invalid);
        }
        d.push_u8(id);
        d.push_u64(a.revision);
        d.push_u64(a.clock.tick.0);
        d.push_u32(a.clock.remaining.0);
        d.push_u32(a.clock.pending_freeze.0);
        for table in [&a.attributes.base, &a.attributes.current] {
            d.push_u64(table.len() as u64);
            for (key, v) in table {
                d.push_str(key.as_str());
                d.push_i64(v.raw());
            }
        }
        d.push_u64(a.tags.grants.len() as u64);
        for (&(tag, source), &count) in &a.tags.grants {
            if source != TagSource::Actor(actor(1)) {
                return Err(invalid);
            }
            d.push_u16(tag.0);
            d.push_u32(count);
        }
        d.push_u64(a.tags.inherited_counts.len() as u64);
        for (tag, count) in &a.tags.inherited_counts {
            d.push_u16(tag.0);
            d.push_u32(*count);
        }
        d.push_u64(c.activation_serial);
        d.push_u32(c.stagger_remaining.0);
        d.push_bool(c.invuln);
        d.push_bool(c.super_armor);
        d.push_bool(c.active_attack.is_some());
        if let Some(attack) = &c.active_attack {
            if attack.id.actor != a.key || attack.id.source != AttackSource::Local {
                return Err(invalid);
            }
            d.push_u64(attack.id.activation_serial);
            d.push_str(attack.ability_id.as_str());
            d.push_u32(attack.cursor.0);
            d.push_u64(attack.active_windows.len() as u64);
            for w in &attack.active_windows {
                d.push_str(w.as_str());
            }
        }
        d.push_u64(c.cooldowns.len() as u64);
        for (key, tick) in &c.cooldowns {
            d.push_str(key.as_str());
            d.push_u64(tick.0);
        }
        d.push_u64(c.consumed_hits.len() as u64);
        for hit in &c.consumed_hits {
            if hit.attack.actor != a.key
                || hit.attack.source != AttackSource::Local
                || hit.target != actor(1)
            {
                return Err(invalid);
            }
            d.push_u64(hit.attack.activation_serial);
            d.push_u32(hit.group.0);
            d.push_u32(hit.pulse);
        }
    }
    Ok(())
}
