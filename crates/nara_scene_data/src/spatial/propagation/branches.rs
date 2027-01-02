use super::*;
use nara_ecs::bevy_ecs::entity::EntityHashMap;

#[cfg(not(target_arch = "wasm32"))]
const BRANCH_PAR_THRESHOLD: usize = 256;
const BRANCH_CHUNK_SIZE: usize = 64;

pub(super) fn explicit_branches(
    roots: nara_ecs::bevy_ecs::system::InRef<[Entity]>,
    spatial: SpatialPropagation,
    mut dirty: Local<EntityHashSet>,
) {
    spatial.run(|mut spatial| {
        // Keep this set separate from the normal pass, which may have held every entity at startup.
        dirty.extend(roots.0.iter().copied());
        let orders = (spatial.active_orders.0 != 0).then_some(&spatial.orders);
        spatial.work.find_branches(&dirty, &spatial.nodes, orders);
        dirty.clear();
        apply_branches(spatial, true, true);
    });
}

pub(super) fn remove_orphan(commands: &mut Commands, entity: Entity) {
    commands.queue(move |world: &mut World| {
        if let Ok(mut entity) = world.get_entity_mut(entity)
            && !entity.contains::<RenderOrder2d>()
        {
            entity.remove::<GlobalRenderOrder2d>();
        }
    });
}

pub(super) fn apply_branches(mut spatial: SpatialQueries, explicit: bool, allow_parallel: bool) {
    let orders = (spatial.active_orders.0 != 0).then_some(&spatial.orders);
    let state = &mut *spatial.dirty;
    #[cfg(test)]
    {
        state.branches_visited = 0;
    }
    let mut invalid_visited = EntityHashSet::default();
    while let Some(entity) = spatial.work.invalid.pop() {
        if let Ok((_, children, ..)) = spatial.nodes.get(entity) {
            if explicit && spatial.orphans.contains(entity) {
                remove_orphan(&mut spatial.commands, entity);
            }
            let first = state.invalid.insert(entity);
            if (if explicit {
                invalid_visited.insert(entity)
            } else {
                first
            }) && let Some(children) = children
            {
                spatial.work.invalid.extend(children.iter().copied());
            }
        } else {
            state.invalid.remove(&entity);
        }
    }
    let PropagationWork {
        branches,
        eval_chunks,
        ..
    } = &mut *spatial.work;
    if branches.is_empty() {
        return;
    }
    let chunk_count = branches.len().div_ceil(BRANCH_CHUNK_SIZE);
    if eval_chunks.len() < chunk_count {
        eval_chunks.resize_with(chunk_count, Default::default);
    }
    let nodes = &spatial.nodes;
    let orphans = &spatial.orphans;
    #[cfg(not(target_arch = "wasm32"))]
    let run_parallel = allow_parallel && branches.len() >= BRANCH_PAR_THRESHOLD;
    #[cfg(target_arch = "wasm32")]
    let run_parallel = {
        let _ = allow_parallel;
        false
    };

    if run_parallel {
        #[cfg(not(target_arch = "wasm32"))]
        nara_app::tasks::compute_pool().scope(|scope| {
            for (roots, chunk) in branches
                .chunks(BRANCH_CHUNK_SIZE)
                .zip(&mut eval_chunks[..chunk_count])
            {
                scope.spawn(async move {
                    evaluate_branch_chunk(
                        roots,
                        nodes,
                        orders,
                        orphans,
                        explicit,
                        &mut chunk.stack,
                        &mut chunk.out,
                    );
                });
            }
        });
    } else {
        for (roots, chunk) in branches
            .chunks(BRANCH_CHUNK_SIZE)
            .zip(&mut eval_chunks[..chunk_count])
        {
            evaluate_branch_chunk(
                roots,
                nodes,
                orders,
                orphans,
                explicit,
                &mut chunk.stack,
                &mut chunk.out,
            );
        }
    }

    let mut derived = spatial.derived.p0();
    for chunk in &mut eval_chunks[..chunk_count] {
        for node in chunk.out.drain(..) {
            #[cfg(test)]
            {
                state.branches_visited += 1;
            }
            state.invalid.remove(&node.entity);
            if node.remove_orphan {
                remove_orphan(&mut spatial.commands, node.entity);
            }
            if !node.found {
                continue;
            }
            if let Ok((global, visibility, global_order)) = derived.get_mut(node.entity) {
                if let Some(mut global) = global {
                    global.set_if_neq(node.global);
                }
                if let Some(mut visibility) = visibility {
                    visibility.set_if_neq(node.visibility);
                }
                if let (Some(mut global), Some(local_global)) = (global_order, node.global_order) {
                    global.set_if_neq(local_global);
                }
            }
        }
    }
    branches.clear();
}

#[derive(Clone, Copy)]
struct EvaluatedNode {
    entity: Entity,
    found: bool,
    global: GlobalTransform,
    visibility: InheritedVisibility,
    global_order: Option<GlobalRenderOrder2d>,
    remove_orphan: bool,
}

fn evaluate_branch_chunk(
    roots: &[(Entity, SpatialValue)],
    nodes: &Query<SpatialNode>,
    orders: Option<&EditQuery<RenderOrder2d>>,
    orphans: &Query<Entity, (With<GlobalRenderOrder2d>, Without<RenderOrder2d>)>,
    explicit: bool,
    stack: &mut Vec<(Entity, SpatialValue)>,
    out: &mut Vec<EvaluatedNode>,
) {
    stack.clear();
    out.clear();
    for &(root, parent) in roots {
        stack.push((root, parent));
        while let Some((entity, parent)) = stack.pop() {
            let Ok((_, children, transform, exact, visibility)) = nodes.get(entity) else {
                out.push(EvaluatedNode {
                    entity,
                    found: false,
                    global: GlobalTransform::IDENTITY,
                    visibility: InheritedVisibility::VISIBLE,
                    global_order: None,
                    remove_orphan: false,
                });
                continue;
            };
            let order = orders.and_then(|query| read_order(query, entity));
            let remove_orphan = explicit && order.is_none() && orphans.contains(entity);
            let current = parent.with_local(transform, exact, visibility, order);
            let global_order = order.map(|local| GlobalRenderOrder2d {
                layer: local.layer,
                sub_order: current.sub_order,
                y_sort_offset: local.y_sort_offset,
                sort_group: local.sort_group,
            });
            out.push(EvaluatedNode {
                entity,
                found: true,
                global: current.global,
                visibility: current.visibility,
                global_order,
                remove_orphan,
            });
            if let Some(children) = children {
                stack.extend(children.iter().map(|&child| (child, current)));
            }
        }
    }
}

fn read_order(query: &EditQuery<RenderOrder2d>, entity: Entity) -> Option<RenderOrder2d> {
    query.get(entity).ok().map(|(_, order)| *order)
}

#[derive(Clone, Copy, Default)]
struct SpatialValue {
    global: GlobalTransform,
    visibility: InheritedVisibility,
    sub_order: f32,
}

impl SpatialValue {
    fn with_local(
        self,
        transform: Option<&Transform>,
        exact: Option<&SpatialAffineOverride>,
        visibility: Option<&Visibility>,
        order: Option<RenderOrder2d>,
    ) -> Self {
        let global = GlobalTransform(crate::spatial::affine::compose(
            self.global.0,
            transform,
            exact,
        ));
        let visibility = match visibility.copied().unwrap_or_default() {
            Visibility::Inherited => self.visibility,
            Visibility::Visible => InheritedVisibility::VISIBLE,
            Visibility::Hidden => InheritedVisibility::HIDDEN,
        };
        let sub_order = order.map_or(self.sub_order, |local| self.sub_order + local.sub_order);
        Self {
            global,
            visibility,
            sub_order,
        }
    }
}

#[derive(Clone, Copy)]
enum AncestorState {
    Visiting,
    Clean(SpatialValue),
    Dirty,
    Invalid,
}

type AncestorLocal = (
    Entity,
    Option<Transform>,
    Option<SpatialAffineOverride>,
    Option<Visibility>,
);

#[derive(Default)]
struct EvalChunk {
    stack: Vec<(Entity, SpatialValue)>,
    out: Vec<EvaluatedNode>,
}

#[derive(Default)]
pub(super) struct PropagationWork {
    ancestors: EntityHashMap<AncestorState>,
    path: Vec<AncestorLocal>,
    branches: Vec<(Entity, SpatialValue)>,
    invalid: Vec<Entity>,
    pub(super) scan_chunks: Vec<Vec<Entity>>,
    eval_chunks: Vec<EvalChunk>,
}

impl PropagationWork {
    pub(super) fn find_branches(
        &mut self,
        dirty: &EntityHashSet,
        nodes: &Query<SpatialNode>,
        orders: Option<&EditQuery<RenderOrder2d>>,
    ) {
        for &entity in dirty {
            let mut cursor = Some(entity);
            let mut state = loop {
                let Some(ancestor) = cursor else {
                    break AncestorState::Clean(SpatialValue::default());
                };
                if let Some(&state) = self.ancestors.get(&ancestor) {
                    break match state {
                        AncestorState::Visiting => AncestorState::Invalid,
                        state => state,
                    };
                }
                let Ok((parent, _, transform, exact, visibility)) = nodes.get(ancestor) else {
                    self.ancestors.insert(ancestor, AncestorState::Invalid);
                    if !self.path.is_empty() {
                        self.invalid.push(ancestor);
                    }
                    break AncestorState::Invalid;
                };
                self.ancestors.insert(ancestor, AncestorState::Visiting);
                self.path.push((
                    ancestor,
                    transform.copied(),
                    exact.copied(),
                    visibility.copied(),
                ));
                cursor = parent.map(ChildOf::parent);
            };
            for (ancestor, transform, exact, visibility) in self.path.drain(..).rev() {
                if let AncestorState::Clean(parent) = state {
                    state = if dirty.contains(&ancestor) {
                        self.branches.push((ancestor, parent));
                        AncestorState::Dirty
                    } else {
                        let order = orders.and_then(|query| read_order(query, ancestor));
                        AncestorState::Clean(parent.with_local(
                            transform.as_ref(),
                            exact.as_ref(),
                            visibility.as_ref(),
                            order,
                        ))
                    };
                }
                self.ancestors.insert(ancestor, state);
            }
            if matches!(state, AncestorState::Invalid) {
                self.invalid.push(entity);
            }
        }
        self.ancestors.clear();
    }
}
