use super::{AiDiagnostics, document as doc};
use krisix::prelude::*;
use krisix_cook::prelude::*;
use krisix_htn::prelude::*;
use krisix_spatial::prelude::{FieldLayoutSkew, GridConfig, MAX_LAYERS, UpdatePolicy};

fn curve(value: &doc::Curve) -> Result<ResponseCurve, KrisixError> {
    let score = NormalizedScore::try_new;
    Ok(match *value {
        doc::Curve::Identity => ResponseCurve::identity(),
        doc::Curve::Linear { y0, y1 } => ResponseCurve::Linear {
            y0: score(y0)?,
            y1: score(y1)?,
        },
        doc::Curve::Step {
            threshold,
            below,
            above,
        } => ResponseCurve::Step {
            threshold: score(threshold)?,
            below: score(below)?,
            above: score(above)?,
        },
    })
}

pub(super) fn brain(
    d: &doc::AiAuthoringDocument,
    report: &mut AiDiagnostics,
) -> Option<BuiltBrain> {
    let mut b = BrainBuilder::new(d.channels, d.cadence);
    for p in &d.quota_pools {
        let keying = if p.keyed_by_target_slot {
            QuotaKeying::ByTargetSlot
        } else {
            QuotaKeying::Global
        };
        b.add_quota_pool(&p.name, p.capacity, keying);
    }
    for a in &d.actions {
        let mut draft = ActionDraft::new(ChannelId(a.channel))
            .priority(a.priority)
            .targeted(a.targeted)
            .resources(ResourceMask(a.resource_mask))
            .aggregation(match a.aggregation {
                doc::Aggregation::Product => Aggregation::Product,
                doc::Aggregation::CompensatedProduct => Aggregation::CompensatedProduct,
                doc::Aggregation::Minimum => Aggregation::Minimum,
            })
            .delivery(match a.delivery {
                doc::Delivery::Continuous => ActionDeliveryPolicy::Continuous,
                doc::Delivery::DeduplicatedEdge => ActionDeliveryPolicy::DeduplicatedEdge,
                doc::Delivery::DeferredUntilSettlement => {
                    ActionDeliveryPolicy::DeferredUntilSettlement
                }
            });
        if let Some(weight) = a.weight {
            match UtilityValue::try_new(weight) {
                Ok(w) => draft = draft.weight(w),
                Err(e) => report.error("weight", format_args!("action weight is invalid: {e}")),
            }
        }
        if let Some(q) = &a.quota {
            draft = draft.quota(PoolHandle(PoolId(q.pool)), TickDelta(q.lease_ticks));
        }
        for (index, c) in a.considerations.iter().enumerate() {
            if report.full() {
                return None;
            }
            let input = if c.paired {
                InputSource::TargetPaired(InputKey(c.input))
            } else {
                InputSource::Agent(InputKey(c.input))
            };
            match curve(&c.curve) {
                Ok(curve) => draft = draft.consideration(input, curve),
                Err(e) => report.error(
                    "curve",
                    format_args!("action consideration {index} is invalid: {e}"),
                ),
            }
        }
        b.add_action(&a.name, draft);
    }
    let mut scopes = Vec::with_capacity(d.scopes.len());
    for s in &d.scopes {
        let parent = s.parent.map(|i| ScopeHandle(ScopeId(i)));
        let scope = b.add_scope(&s.name, parent, UnhandledCompletionPolicy::Stay);
        for &a in &s.actions {
            b.scope_action(scope, ActionHandle(ActionId(a)));
        }
        scopes.push(scope);
    }
    for (scope, data) in scopes.into_iter().zip(&d.scopes) {
        for transition in &data.transitions {
            b.add_transition(
                scope,
                ScopeHandle(ScopeId(transition.to)),
                transition.tier,
                transition.priority,
                TransitionTrigger::OnEvent(transition.event),
                &[],
            );
        }
    }
    if d.optimize_scope_action_order {
        b.optimize_scope_action_order();
    }
    report.build(b.diagnose(), || b.build())
}

fn value(v: doc::Value) -> FactValue {
    match v {
        doc::Value::Bool(x) => FactValue::Bool(x),
        doc::Value::Integer(x) => FactValue::Integer(x),
    }
}
fn condition(a: &doc::Assignment) -> FactCondition {
    FactCondition::Eq {
        key: FactKey(a.fact),
        value: value(a.value),
    }
}

pub(super) fn domain(d: &doc::Domain, report: &mut AiDiagnostics) -> Option<BuiltHtnDomain> {
    let mut h = HtnDomainBuilder::new();
    for f in &d.facts {
        match f.initial {
            doc::Value::Bool(x) => h.add_bool_fact(&f.name, x),
            doc::Value::Integer(x) => h.add_int_fact(&f.name, x),
        };
    }
    for task in &d.tasks {
        match task {
            doc::Task::Compound(name) => h.add_compound(name),
            doc::Task::Pause(name) => h.add_pause_plan(name),
            doc::Task::Primitive {
                name,
                action,
                target_entity,
                preconditions,
                effects,
            } => {
                let mut draft = PrimitiveDraft::new(ActionId(*action));
                if let Some(id) = target_entity {
                    draft = draft.target(TargetKey::Entity(*id));
                }
                for p in preconditions {
                    draft = draft.precond(condition(p));
                }
                for e in effects {
                    draft = draft.effect(FactEffect {
                        key: FactKey(e.fact),
                        op: FactEffectOp::Set(value(e.value)),
                        effect_type: EffectType::PlanAndExecute,
                    });
                }
                h.add_primitive(name, draft)
            }
        };
    }
    for method in &d.methods {
        let tasks = method.subtasks.iter().map(|&id| TaskHandle(TaskId(id)));
        // Invalid handles are accumulated by the builder for diagnose().
        let _ = h.add_method(
            TaskHandle(TaskId(method.task)),
            method
                .preconditions
                .iter()
                .map(condition)
                .collect::<Vec<_>>(),
            tasks,
        );
    }
    report.build(h.diagnose(), || h.build())
}

pub(super) fn crowd(c: &doc::Crowd, report: &mut AiDiagnostics) -> Option<BuiltCrowdConfig> {
    let mut b = CrowdConfigBuilder::new();
    if c.group_limit == 0 || c.archetypes.len() > c.group_limit {
        report.error("group_limit", "Crowd archetype count exceeds group limit");
    }
    for group in &c.archetypes {
        let archetype = b.add_archetype(&group.name);
        if group.actions.len() > c.actions_per_group {
            report.error(
                "actions_per_group",
                "crowd archetype exceeds group action limit",
            );
        }
        for action in &group.actions {
            let mut draft = CrowdActionDraft::new().priority(action.priority);
            for &input in &action.inputs {
                draft = draft.consideration(InputKey(input), ResponseCurve::identity());
            }
            let id = b.add_action(&action.name, draft);
            b.archetype_action(archetype, id);
        }
    }
    report.build(b.diagnose(), || b.build())
}

pub(super) fn grid(g: &doc::Grid) -> GridConfig {
    let mut config = GridConfig {
        layer_params: [None; MAX_LAYERS],
        chunk_size: g.chunk_size,
        chunks_x: g.chunks_x,
        chunks_y: g.chunks_y,
        floors: g.floors,
        layers: g.layers,
        origin_chunk_x: g.origin_chunk_x,
        origin_chunk_y: g.origin_chunk_y,
        decay: g.decay,
        diffusion: g.diffusion,
        max_portals: g.max_portals,
        update_policy: match g.update_policy {
            doc::Policy::EveryTick => UpdatePolicy::EveryTick,
            doc::Policy::DirtyEvent => UpdatePolicy::DirtyEvent,
            doc::Policy::Periodic(period) => UpdatePolicy::Periodic { period },
        },
        layout_skew: FieldLayoutSkew(0),
        tile_pool_pages: 0,
    };
    // Physical page counts are excluded from the frozen grid payload.
    if let Ok(pages) = config.min_tile_pool_pages() {
        config.tile_pool_pages = pages;
    }
    config
}
