use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use nara_animation::{
    AutoColliderRule, AutoSpringBindReport, AutoSpringRule, AutoSpringRuleSet, MeshSkin3d,
    ModelInstance3d, PoseEntity3d, SpringBone3d, SpringCollider3d, TimeScaleChannel,
    build_spring_rig_from_joints,
};
use nara_asset::model::SkeletonJoint;
use nara_core::Vec3;
use nara_ecs::{
    Added, Changed, Commands, Component, Disabled, Entity, Has, Query, RemovedComponents, World,
    bevy_ecs::{
        query::{Allow, Or, With, Without},
        system::SystemState,
    },
};
use nara_scene::spatial::{ChildOf, Transform};

use super::OwnedModelHierarchy;

/// Runtime opt-in on a [ModelScene3d](super::ModelScene3d) root. Defaults to tactical
/// prefixes and body capsules. A character rig with authored chains takes precedence.
/// Install [nara_animation::PosePostProcessPlugin] for simulation in a standalone app.
#[derive(Component, Clone, Debug)]
pub struct ModelAutoSpring3d(pub AutoSpringRuleSet);

// Use the solver's signed-zero normalization and retain NaN payloads. Even invalid rules
// must compare equal to their own snapshot so a patch cannot republish diagnostics.
impl PartialEq for ModelAutoSpring3d {
    fn eq(&self, other: &Self) -> bool {
        let bits = |x: f32| (x + 0.0).to_bits();
        let rates = |rule: &AutoSpringRule| {
            [
                rule.stiffness,
                rule.drag,
                rule.gravity_factor,
                rule.wind_sensitivity,
                rule.hit_radius,
                rule.max_angle,
            ]
            .map(bits)
        };
        self.0.springs.len() == other.0.springs.len()
            && self.0.colliders.len() == other.0.colliders.len()
            && self
                .0
                .springs
                .iter()
                .zip(&other.0.springs)
                .all(|(a, b)| a.prefix == b.prefix && rates(a) == rates(b))
            && self
                .0
                .colliders
                .iter()
                .zip(&other.0.colliders)
                .all(|(a, b)| {
                    a.start == b.start && a.end == b.end && bits(a.radius) == bits(b.radius)
                })
    }
}

impl Default for ModelAutoSpring3d {
    fn default() -> Self {
        Self(AutoSpringRuleSet::standard_tactical_defaults())
    }
}

/// Published on the model root while automatic binding is active, including failed matches.
/// Counts describe spawned entities after resolving overlap between skin palettes.
#[derive(Component, Debug)]
pub struct ModelAutoSpringState3d {
    pub bound_chains: usize,
    pub bound_colliders: usize,
    /// First mesh and diagnostics for each distinct skeleton and joint palette, in draw order.
    pub reports: Vec<(Entity, AutoSpringBindReport)>,
    applied: ModelAutoSpring3d,
}

type Removed<T> = RemovedComponents<'static, 'static, T>;
type SpringChanges = SystemState<(
    Query<
        'static,
        'static,
        Entity,
        (
            With<OwnedModelHierarchy>,
            Allow<Disabled>,
            Or<(
                Changed<ModelAutoSpring3d>,
                (Without<ModelAutoSpring3d>, With<ModelAutoSpringState3d>),
            )>,
        ),
    >,
    Query<'static, 'static, Entity, (With<OwnedModelHierarchy>, With<Disabled>, Added<Disabled>)>,
    Removed<ModelAutoSpring3d>,
    Removed<ModelAutoSpringState3d>,
    Removed<Disabled>,
)>;

pub(super) fn sync(world: &mut World, changes: &mut SpringChanges) {
    let Ok((changed, added_disabled, mut removed_config, mut removed_state, mut removed_disabled)) =
        changes.get(world)
    else {
        return;
    };
    let mut seen_bind = HashSet::new();
    let bind_roots: Vec<_> = changed
        .iter()
        .chain(removed_config.read())
        .chain(removed_state.read())
        .filter(|&root| seen_bind.insert(root))
        .collect();
    let mut seen_disabled = HashSet::new();
    let disabled_roots: Vec<_> = added_disabled
        .iter()
        .chain(removed_disabled.read())
        .filter(|&root| seen_disabled.insert(root))
        .collect();
    for root in bind_roots {
        bind(world, root);
    }
    for root in disabled_roots {
        sync_disabled_for_root(world, root);
    }
}

fn sync_disabled_for_root(world: &mut World, root: Entity) {
    let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
        return;
    };
    if live.auto_spring_entities.is_empty() {
        return;
    }
    let disabled = world.get::<Disabled>(root).is_some();
    let children = live.auto_spring_entities.clone();
    for child in children {
        let Ok(mut entity) = world.get_entity_mut(child) else {
            continue;
        };
        if disabled {
            if !entity.contains::<Disabled>() {
                entity.insert(Disabled);
            }
        } else if entity.contains::<Disabled>() {
            entity.remove::<Disabled>();
        }
    }
}

type ChangedChannelQuery<'w, 's> = Query<
    'w,
    's,
    (&'static OwnedModelHierarchy, &'static TimeScaleChannel),
    (Changed<TimeScaleChannel>, Allow<Disabled>),
>;
type ClearedChannelQuery<'w, 's> =
    Query<'w, 's, &'static OwnedModelHierarchy, (Without<TimeScaleChannel>, Allow<Disabled>)>;
type SpringChannelQuery<'w, 's> =
    Query<'w, 's, Option<&'static TimeScaleChannel>, (With<SpringBone3d>, Allow<Disabled>)>;
type AddedDisabledQuery<'w, 's> =
    Query<'w, 's, &'static OwnedModelHierarchy, (With<Disabled>, Added<Disabled>)>;

/// Apply channel and `Disabled` edits made during gameplay before the solver samples the owner's clock.
#[allow(clippy::too_many_arguments)]
pub(super) fn sync_channels(
    mut commands: Commands,
    changed: ChangedChannelQuery<'_, '_>,
    mut removed: RemovedComponents<TimeScaleChannel>,
    cleared: ClearedChannelQuery<'_, '_>,
    springs: SpringChannelQuery<'_, '_>,
    added_disabled: AddedDisabledQuery<'_, '_>,
    mut removed_disabled: RemovedComponents<Disabled>,
    enabled_roots: Query<&OwnedModelHierarchy, Without<Disabled>>,
    child_disabled: Query<Has<Disabled>, Allow<Disabled>>,
) {
    for (live, channel) in &changed {
        for &child in &live.auto_spring_entities {
            if let Ok(current) = springs.get(child)
                && current != Some(channel)
            {
                commands.entity(child).insert(*channel);
            }
        }
    }
    for root in removed.read() {
        if let Ok(live) = cleared.get(root) {
            for &child in &live.auto_spring_entities {
                if let Ok(Some(_)) = springs.get(child) {
                    commands.entity(child).remove::<TimeScaleChannel>();
                }
            }
        }
    }
    for live in &added_disabled {
        for &child in &live.auto_spring_entities {
            if matches!(child_disabled.get(child), Ok(false)) {
                commands.entity(child).insert(Disabled);
            }
        }
    }
    for root in removed_disabled.read() {
        if let Ok(live) = enabled_roots.get(root) {
            for &child in &live.auto_spring_entities {
                if matches!(child_disabled.get(child), Ok(true)) {
                    commands.entity(child).remove::<Disabled>();
                }
            }
        }
    }
}

pub(super) fn bind(world: &mut World, root: Entity) {
    let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
        return;
    };
    let config = world
        .get::<ModelAutoSpring3d>(root)
        .filter(|_| !live.explicit_springs);
    // Synchronous publication and a subsequent edit can share a change tick. Compare values
    // so we also preserve particle history on unrelated patches and identical rule writes.
    if config
        == world
            .get::<ModelAutoSpringState3d>(root)
            .map(|state| &state.applied)
        && (config.is_some() || live.auto_spring_entities.is_empty())
    {
        return;
    }
    let next = config.cloned();
    let Some(mut live) = world.get_mut::<OwnedModelHierarchy>(root) else {
        return;
    };
    let mut owned = std::mem::take(&mut live.auto_spring_entities);
    for child in owned.drain(..) {
        world.despawn(child);
    }
    let Some(applied) = next else {
        world.entity_mut(root).remove::<ModelAutoSpringState3d>();
        return;
    };
    let state = spawn(world, root, applied, &mut owned);
    if let Some(mut live) = world.get_mut::<OwnedModelHierarchy>(root) {
        live.auto_spring_entities = owned;
        world.entity_mut(root).insert(state);
    }
}

fn humanoid_name(name: &str) -> String {
    let base = name.rsplit([':', '|']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match cleaned.as_str() {
        "pelvis" => "hips",
        "headtopend" => "headend",
        "spine01" | "jbipcspine" => "spine",
        "spine1" | "spine001" | "spine02" | "jbipcchest" => "chest",
        "jbipchips" => "hips",
        "jbipchead" => "head",
        "leftupleg" | "leftupperleg" | "leftthigh" | "thighl" | "lthigh" | "jbiplupperleg" => {
            "thigh_l"
        }
        "rightupleg" | "rightupperleg" | "rightthigh" | "thighr" | "rthigh" | "jbiprupperleg" => {
            "thigh_r"
        }
        "leftleg" | "leftlowerleg" | "leftcalf" | "calfl" | "lcalf" | "shinl" | "lshin"
        | "jbipllowerleg" => "calf_l",
        "rightleg" | "rightlowerleg" | "rightcalf" | "calfr" | "rcalf" | "shinr" | "rshin"
        | "jbiprlowerleg" => "calf_r",
        _ => return cleaned,
    }
    .into()
}

fn matched_collider_rule_index(
    joints: &[SkeletonJoint],
    bone: usize,
    rules: &[AutoColliderRule],
) -> usize {
    let Some(joint) = joints.get(bone) else {
        return rules.len();
    };
    let name = humanoid_name(&joint.name);
    if name.is_empty() {
        return rules.len();
    }
    rules
        .iter()
        .position(|rule| {
            if humanoid_name(&rule.start) != name {
                return false;
            }
            let Some(end) = rule.end.as_deref() else {
                return true;
            };
            let end_name = humanoid_name(end);
            joints.iter().any(|child| {
                child.parent == Some(bone as u32) && humanoid_name(&child.name) == end_name && {
                    let len = Vec3::from(child.local_transform.translation).length_squared();
                    len.is_finite() && len > 1e-12
                }
            })
        })
        .unwrap_or(rules.len())
}

fn spawn(
    world: &mut World,
    root: Entity,
    applied: ModelAutoSpring3d,
    owned: &mut Vec<Entity>,
) -> ModelAutoSpringState3d {
    let instance = world.get::<ModelInstance3d>(root);
    let mut seen = HashSet::new();
    let skins: Vec<_> = instance
        .into_iter()
        .flat_map(ModelInstance3d::skin_entities)
        .filter_map(|mesh| {
            let skin = world.get::<MeshSkin3d>(mesh)?;
            // Primitive copies share the skeleton Arc. Two products can name the same
            // live joints differently, so the palette alone cannot identify a binding.
            seen.insert((skin.joints(), std::ptr::from_ref(skin.skeleton())))
                .then(|| (mesh, skin.clone()))
        })
        .collect();
    let roots: HashSet<_> = instance
        .into_iter()
        .flat_map(ModelInstance3d::roots)
        .copied()
        .collect();
    let mut path = Vec::new();
    // Resolve each attachment independently so even a skin spanning multiple trees
    // cannot join unrelated armatures. Mesh hosts need not be ancestors of the bones.
    let mut group = |world: &World, joint| {
        if !nara_scene::spatial::hierarchy_into(world, joint, &mut path) {
            return None;
        }
        path.iter().copied().find(|node| roots.contains(node))
    };
    let disabled = world.get::<Disabled>(root).is_some();
    let mut reports = Vec::with_capacity(skins.len());
    let mut collider_candidates = Vec::new();
    let mut candidates = Vec::new();
    for (slot, (mesh, skin)) in skins.iter().enumerate() {
        let joints = skin.skeleton().joints();
        let report = build_spring_rig_from_joints(joints, &applied.0);
        let palette = skin.joints();
        for (index, collider) in report.rig().colliders.iter().enumerate() {
            if let Some((joint, shape)) = report.collider(index, palette)
                && let Some(rig) = group(world, joint)
            {
                let is_sphere_fallback = matches!(shape, SpringCollider3d::Sphere { .. });
                let rule_index = matched_collider_rule_index(
                    joints,
                    usize::from(collider.bone),
                    &applied.0.colliders,
                );
                collider_candidates.push((
                    (
                        is_sphere_fallback,
                        rule_index,
                        Reverse(palette.len()),
                        slot,
                        index,
                    ),
                    joint,
                    rig,
                    shape,
                ));
            }
        }
        for (index, chain) in report.rig().springs.iter().enumerate() {
            candidates.push((Reverse(chain.joints.len()), slot, index));
        }
        reports.push((*mesh, report));
    }

    // Prefer capsules over sphere fallbacks, earlier rules, larger palettes, then draw/collider order.
    collider_candidates.sort_unstable_by_key(|(priority, ..)| *priority);
    let mut colliders = HashSet::new();
    let mut partners = HashMap::<Entity, Vec<PoseEntity3d>>::new();
    for (_, joint, rig, shape) in collider_candidates {
        if colliders.insert(joint) {
            let mut entity = world.spawn((ChildOf(joint), Transform::IDENTITY, shape));
            if disabled {
                entity.insert(Disabled);
            }
            let child = entity.id();
            owned.push(child);
            partners.entry(rig).or_default().push(child.into());
        }
    }

    // Prefer complete chains over sub-palettes, then break ties by draw and chain order.
    candidates.sort_unstable();
    let channel = world.get::<TimeScaleChannel>(root).copied();
    let mut pivots = HashSet::new();
    let mut bound_chains = 0;
    for (_, slot, index) in candidates {
        let palette = skins[slot].1.joints();
        let report = &reports[slot].1;
        let chain = &report.rig().springs[index];
        let Some(first) = chain.joints.first() else {
            continue;
        };
        let Some(&first_entity) = palette.get(usize::from(first.bone)) else {
            continue;
        };
        let Some(rig) = group(world, first_entity) else {
            continue;
        };
        // Reject broken or cross-armature chains before claiming pivots or spawning solvers.
        if !chain.joints.iter().all(|j| {
            palette
                .get(usize::from(j.bone))
                .and_then(|&joint| group(world, joint))
                == Some(rig)
        }) {
            continue;
        }
        // Passive tips may be another chain's pivot. Only rotating joints are exclusive.
        let rotating = chain
            .joints
            .iter()
            .rev()
            .skip(1)
            .map(|j| palette[usize::from(j.bone)]);
        if rotating.clone().any(|joint| pivots.contains(&joint)) {
            continue;
        }
        if let Some(mut spring) = report.spring(index, palette) {
            pivots.extend(rotating);
            if let Some(group_partners) = partners.get(&rig) {
                spring.colliders.clone_from(group_partners);
            } else {
                // An empty list opts into the world broadphase. One unbound reference
                // explicitly selects no contacts for a rig without body colliders.
                spring.colliders.clear();
                spring.colliders.push(PoseEntity3d::default());
            }
            let mut owner = world.spawn((ChildOf(root), Transform::IDENTITY, spring));
            if let Some(channel) = channel {
                owner.insert(channel);
            }
            if disabled {
                owner.insert(Disabled);
            }
            owned.push(owner.id());
            bound_chains += 1;
        }
    }
    ModelAutoSpringState3d {
        bound_chains,
        bound_colliders: colliders.len(),
        reports,
        applied,
    }
}
