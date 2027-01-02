use super::scenario::{DETOUR, Entities, GOAL, PASSAGE};
use nara_ai::{
    AiAgent, AiInputs, AiReadView, AiRuntime, SpatialAiWorld,
    krisix::{
        brain::{IndexRange, OwnedBrainSpec, ScopeDef},
        prelude::*,
    },
    krisix_spatial::prelude::*,
};
use nara_animation::timeline::TimelinePlayer;
use nara_app::FixedTime;
use nara_ecs::World;
use nara_input::{FixedActionState, InputSeatId};
use nara_nav::{NavAgent2d, NavMesh2dQuery, NavQueryFilter};
use nara_net::{
    NetError,
    participant::{AuthorityDomain, SettledHostEffect, SettlementHook},
};
use nara_scene::spatial::Transform;

pub fn guard() -> AiAgent {
    AiAgent::new(AgentId(1), PhaseSlot(0))
}
const PATROL: TargetKey = TargetKey::Entity(2);
const INTERCEPT: TargetKey = TargetKey::Entity(3);

pub fn runtime() -> AiRuntime {
    let brain = std::sync::Arc::new(
        CompiledBrain::bind_owned(OwnedBrainSpec {
            num_channels: 1,
            root_scope: ScopeId(0),
            default_cadence_period: 1,
            scopes: Box::new([ScopeDef {
                id: ScopeId(0),
                parent: None,
                depth: 0,
                actions: IndexRange::new(0, 1),
                transitions: IndexRange::new(0, 0),
                unhandled_completion: UnhandledCompletionPolicy::Stay,
                failure_target: None,
            }]),
            scope_actions: Box::new([ActionId(0)]),
            actions: Box::new([ActionDef {
                id: ActionId(0),
                channel: ChannelId(0),
                priority: 1,
                resources: ResourceMask::NONE,
                targeted: true,
                aggregation: Aggregation::Product,
                weight: UtilityValue::ONE,
                hysteresis_multiplier: UtilityValue::ONE,
                hysteresis_additive: UtilityValue::ZERO,
                considerations: IndexRange::new(0, 0),
                min_commit_ticks: TickDelta(0),
                cooldown_ticks: TickDelta(0),
                max_duration_ticks: Some(TickDelta(8)),
                quota_bindings: QuotaBindings::NONE,
                cooldown_group: None,
                quota_lease_ticks: TickDelta(0),
                delivery: ActionDeliveryPolicy::DeferredUntilSettlement,
            }]),
            considerations: Box::new([]),
            lut_table: Box::new([]),
            transitions: Box::new([]),
            slot_writes: Box::new([]),
            transient_slots: Box::new([]),
            persistent_slots: Box::new([]),
            group_slots: Box::new([]),
            num_cooldown_groups: 0,
            quota_pools: Box::new([]),
        })
        .unwrap(),
    );
    let config = KernelConfig::for_brain(&brain, 8, 4);
    let capacity = AiRuntime::recommended_snapshot_pool_capacity(64, 12, 4);
    let mut runtime = AiRuntime::new(brain, config, 1, capacity).unwrap();
    let grid = ChunkedGridField::new_owned(GridConfig {
        layer_params: [None; MAX_LAYERS],
        chunk_size: 16,
        chunks_x: 1,
        chunks_y: 1,
        floors: 1,
        layers: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        update_policy: UpdatePolicy::EveryTick,
        diffusion: 1.,
        decay: 0.,
        layout_skew: FieldLayoutSkew(0),
        max_portals: 2,
        tile_pool_pages: capacity * 2,
    })
    .unwrap();
    let mut flow = FlowField::new_owned(FlowConfig {
        chunk_size: 16,
        chunks_x: 1,
        chunks_y: 1,
        floors: 1,
        origin_chunk_x: 0,
        origin_chunk_y: 0,
        max_goals: 2,
        max_portals: 2,
        layout_skew: FieldLayoutSkew(0),
        tile_pool_pages: capacity * 2,
    })
    .unwrap();
    flow.set_goal(flow.local_to_cell(0, 8, 14).unwrap())
        .unwrap();
    let graph = TacticalGraphField::new_owned(
        GraphConfig {
            layer_params: [None; MAX_LAYERS],
            layers: 1,
            update_policy: UpdatePolicy::EveryTick,
            diffusion: 1.,
            decay: 0.5,
        },
        &[PATROL, INTERCEPT],
        &[0, 1, 1],
        &[1],
        &[NormalizedScore::ONE],
    )
    .unwrap();
    runtime
        .attach_spatial(SpatialAiWorld::new(
            grid,
            flow,
            graph,
            EqsPool::new_owned(4, 4).unwrap(),
        ))
        .unwrap();
    runtime.sync_agents([guard()]).unwrap();
    runtime.capture().unwrap();
    runtime
}

pub fn rebuild(world: &mut World, entities: Entities) {
    let actions = world.resource::<FixedActionState>();
    let override_patrol = actions.for_seat(InputSeatId::new(1)).pressed("override");
    let vault_closed = !world
        .resource::<NavMesh2dQuery>()
        .contains_point(PASSAGE, &NavQueryFilter::default());
    let target = if override_patrol || vault_closed {
        INTERCEPT
    } else {
        PATROL
    };
    let mut view = AiReadView::default();
    view.set_position(
        TargetKey::Entity(1),
        world.get::<Transform>(entities.guard).unwrap().translation,
    );
    view.set_position(PATROL, GOAL.extend(0.));
    view.set_position(INTERCEPT, DETOUR.extend(0.));
    view.set_candidates(guard().id, ActionId(0), [target]);
    *world.resource_mut::<AiReadView>() = view;
    *world.resource_mut::<AiInputs>() = AiInputs::default();
}

pub fn command(world: &mut World, entities: Entities) {
    let target = world
        .resource::<AiRuntime>()
        .kernel()
        .committed_slots()
        .iter()
        .find(|slot| slot.key.agent == guard().id)
        .map(|slot| slot.target);
    let Some(target) = target else { return };
    let destination = if target == INTERCEPT { DETOUR } else { GOAL };
    world
        .get_mut::<NavAgent2d>(entities.guard)
        .unwrap()
        .set_destination(destination);
    if world.resource::<FixedTime>().tick() == 1 {
        for owner in [entities.timeline, entities.alarm] {
            world.get_mut::<TimelinePlayer>(owner).unwrap().resume();
        }
    }
}

#[derive(Default)]
pub struct PublishAi(std::sync::atomic::AtomicU64);

impl SettlementHook for PublishAi {
    fn id(&self) -> &'static str {
        "arena.ai"
    }

    fn settle(
        &self,
        world: &mut World,
        tick: u64,
        _: u64,
        _: AuthorityDomain,
    ) -> Result<Vec<SettledHostEffect>, NetError> {
        let mut runtime = world.resource_mut::<AiRuntime>();
        let digest = runtime.checkpoint().unwrap().simulation_digest();
        let effects = runtime
            .settle_and_publish(Tick(tick))
            .map_err(super::portable::failure)?;
        assert_eq!(runtime.checkpoint().unwrap().simulation_digest(), digest);
        self.0.store(tick, std::sync::atomic::Ordering::Relaxed);
        Ok(effects
            .into_iter()
            .enumerate()
            .map(|(ordinal, effect)| SettledHostEffect {
                source: self.source(),
                settled_nara_tick: effect.tick.0,
                ordinal: ordinal as u32,
                payload: effect.slot.key.activation.0.to_le_bytes().to_vec(),
            })
            .collect())
    }

    fn reconcile_after_restore(&self, world: &mut World, _: u64) -> Result<(), NetError> {
        let tick = self.0.load(std::sync::atomic::Ordering::Relaxed);
        if tick > 0 {
            assert!(
                world
                    .resource_mut::<AiRuntime>()
                    .settle_and_publish(Tick(tick))
                    .map_err(super::portable::failure)?
                    .is_empty()
            );
        }
        Ok(())
    }
}
