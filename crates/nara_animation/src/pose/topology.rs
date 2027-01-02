use nara_ecs::{
    Allow, Changed, Disabled, Entity, Local, Or, Query, Res, ResMut, Resource, World,
    bevy_ecs::{
        component::ComponentId,
        entity::{EntityHashMap, EntityHashSet},
        entity_disabling::DefaultQueryFilters,
        lifecycle::{AddEvent, RemoveEvent, RemovedComponents},
        observer::{Observer, On},
    },
};
use nara_scene::{
    EntityIdentity, SceneManager, SceneMember,
    spatial::{ChildOf, GlobalTransform, Transform},
};

use crate::{
    BoneSocket, BoneSocketTarget, FabrikIk3d, IkPole3d, LookAtIk3d, MeshSkin3d, ModelInstance3d,
    MotionWarp3d, NodeConstraint3d, PoseEntity3d, TwoBoneIk3d,
};

#[derive(Resource)]
pub(super) struct StructureChanged {
    dirty: bool,
    observed: Vec<ComponentId>,
}

impl Default for StructureChanged {
    fn default() -> Self {
        Self {
            dirty: true,
            observed: Vec::new(),
        }
    }
}

impl StructureChanged {
    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
    }
}

pub(super) fn observe(world: &mut World) {
    world.init_resource::<StructureChanged>();
    let mut components = vec![
        world.register_component::<ChildOf>(),
        world.register_component::<Transform>(),
        world.register_component::<GlobalTransform>(),
        world.register_component::<BoneSocket>(),
        world.register_component::<LookAtIk3d>(),
        world.register_component::<TwoBoneIk3d>(),
        world.register_component::<FabrikIk3d>(),
        world.register_component::<NodeConstraint3d>(),
        world.register_component::<MotionWarp3d>(),
        world.register_component::<MeshSkin3d>(),
        world.register_component::<ModelInstance3d>(),
        world.register_component::<EntityIdentity>(),
        world.register_component::<SceneMember>(),
    ];
    components.extend(
        world
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids),
    );
    components.sort_unstable();
    components.dedup();
    {
        let mut state = world.resource_mut::<StructureChanged>();
        state.dirty = true;
        components.retain(|id| !state.observed.contains(id));
        if components.is_empty() {
            return;
        }
        state.observed.extend(components.iter().copied());
    }
    world.spawn(
        Observer::new(|_: On<AddEvent>, mut dirty: ResMut<StructureChanged>| dirty.dirty = true)
            .with_components(components.iter().copied()),
    );
    world.spawn(
        Observer::new(|_: On<RemoveEvent>, mut dirty: ResMut<StructureChanged>| dirty.dirty = true)
            .with_components(components),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WeightActivity {
    Disabled,
    Invalid,
    Active,
}

impl WeightActivity {
    fn from_weight(enabled: bool, weight: f32) -> Self {
        if !enabled || weight <= 0.0 {
            Self::Disabled
        } else if !weight.is_finite() {
            Self::Invalid
        } else {
            Self::Active
        }
    }
}

fn pole_entity(pole: Option<IkPole3d>) -> Option<PoseEntity3d> {
    match pole {
        Some(IkPole3d::Entity(entity)) => Some(entity),
        _ => None,
    }
}

trait StructuralSignature<C>: Sized {
    fn matches(&self, component: &C) -> bool;
    fn update_from(&mut self, component: &C);
    fn from_component(component: &C) -> Self;
}

struct SocketSig {
    target: BoneSocketTarget,
}

impl StructuralSignature<BoneSocket> for SocketSig {
    fn matches(&self, socket: &BoneSocket) -> bool {
        self.target == socket.target
    }

    fn update_from(&mut self, socket: &BoneSocket) {
        self.target.clone_from(&socket.target);
    }

    fn from_component(socket: &BoneSocket) -> Self {
        Self {
            target: socket.target.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LookAtSig {
    activity: WeightActivity,
    target_entity: Option<PoseEntity3d>,
}

impl StructuralSignature<LookAtIk3d> for LookAtSig {
    fn matches(&self, solver: &LookAtIk3d) -> bool {
        self.activity == WeightActivity::from_weight(solver.enabled, solver.weight)
            && self.target_entity == solver.target_entity
    }

    fn update_from(&mut self, solver: &LookAtIk3d) {
        *self = Self::from_component(solver);
    }

    fn from_component(solver: &LookAtIk3d) -> Self {
        Self {
            activity: WeightActivity::from_weight(solver.enabled, solver.weight),
            target_entity: solver.target_entity,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TwoBoneSig {
    activity: WeightActivity,
    root: PoseEntity3d,
    mid: PoseEntity3d,
    tip: PoseEntity3d,
    target_entity: Option<PoseEntity3d>,
    pole_entity: Option<PoseEntity3d>,
    align_tip_rotation: bool,
}

impl StructuralSignature<TwoBoneIk3d> for TwoBoneSig {
    fn matches(&self, solver: &TwoBoneIk3d) -> bool {
        self.activity == WeightActivity::from_weight(solver.enabled, solver.weight)
            && self.root == solver.root
            && self.mid == solver.mid
            && self.tip == solver.tip
            && self.target_entity == solver.target_entity
            && self.pole_entity == pole_entity(solver.pole)
            && self.align_tip_rotation == solver.align_tip_rotation.is_some()
    }

    fn update_from(&mut self, solver: &TwoBoneIk3d) {
        *self = Self::from_component(solver);
    }

    fn from_component(solver: &TwoBoneIk3d) -> Self {
        Self {
            activity: WeightActivity::from_weight(solver.enabled, solver.weight),
            root: solver.root,
            mid: solver.mid,
            tip: solver.tip,
            target_entity: solver.target_entity,
            pole_entity: pole_entity(solver.pole),
            align_tip_rotation: solver.align_tip_rotation.is_some(),
        }
    }
}

struct FabrikSig {
    activity: WeightActivity,
    joints: Vec<PoseEntity3d>,
    target_entity: Option<PoseEntity3d>,
    pole_entity: Option<PoseEntity3d>,
}

impl FabrikSig {
    fn activity(settings: &FabrikIk3d) -> WeightActivity {
        if !settings.enabled || settings.weight <= 0.0 {
            WeightActivity::Disabled
        } else if !settings.weight.is_finite()
            || !settings.epsilon.is_finite()
            || !settings.target_offset.is_finite()
            || (settings.target_entity.is_none() && !settings.target.is_finite())
        {
            WeightActivity::Invalid
        } else {
            WeightActivity::Active
        }
    }
}

impl StructuralSignature<FabrikIk3d> for FabrikSig {
    fn matches(&self, settings: &FabrikIk3d) -> bool {
        self.activity == Self::activity(settings)
            && self.target_entity == settings.target_entity
            && self.pole_entity == pole_entity(settings.pole)
            && self.joints.as_slice() == settings.joints.as_slice()
    }

    fn update_from(&mut self, settings: &FabrikIk3d) {
        self.activity = Self::activity(settings);
        self.target_entity = settings.target_entity;
        self.pole_entity = pole_entity(settings.pole);
        self.joints.clone_from(&settings.joints);
    }

    fn from_component(settings: &FabrikIk3d) -> Self {
        Self {
            activity: Self::activity(settings),
            joints: settings.joints.clone(),
            target_entity: settings.target_entity,
            pole_entity: pole_entity(settings.pole),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NodeConstraintSig {
    activity: WeightActivity,
    source: PoseEntity3d,
    destination: PoseEntity3d,
}

impl StructuralSignature<NodeConstraint3d> for NodeConstraintSig {
    fn matches(&self, constraint: &NodeConstraint3d) -> bool {
        self.activity == WeightActivity::from_weight(constraint.enabled, constraint.weight)
            && self.source == constraint.source
            && self.destination == constraint.destination
    }

    fn update_from(&mut self, constraint: &NodeConstraint3d) {
        *self = Self::from_component(constraint);
    }

    fn from_component(constraint: &NodeConstraint3d) -> Self {
        Self {
            activity: WeightActivity::from_weight(constraint.enabled, constraint.weight),
            source: constraint.source,
            destination: constraint.destination,
        }
    }
}

struct MotionWarpSig {
    enabled: bool,
    warp_root: bool,
    orientation_active: bool,
    pelvis: Option<PoseEntity3d>,
    spine: Vec<PoseEntity3d>,
}

impl StructuralSignature<MotionWarp3d> for MotionWarpSig {
    fn matches(&self, warp: &MotionWarp3d) -> bool {
        let orientation_active = warp.orientation_alpha > 0.0;
        let pelvis = orientation_active.then_some(warp.pelvis);
        let spine = if orientation_active {
            warp.spine.as_slice()
        } else {
            &[]
        };
        self.enabled == warp.enabled
            && self.warp_root == warp.warp_root
            && self.orientation_active == orientation_active
            && self.pelvis == pelvis
            && self.spine.as_slice() == spine
    }

    fn update_from(&mut self, warp: &MotionWarp3d) {
        let orientation_active = warp.orientation_alpha > 0.0;
        self.enabled = warp.enabled;
        self.warp_root = warp.warp_root;
        self.orientation_active = orientation_active;
        self.pelvis = orientation_active.then_some(warp.pelvis);
        self.spine.clear();
        if orientation_active {
            self.spine.extend_from_slice(&warp.spine);
        }
    }

    fn from_component(warp: &MotionWarp3d) -> Self {
        let orientation_active = warp.orientation_alpha > 0.0;
        Self {
            enabled: warp.enabled,
            warp_root: warp.warp_root,
            orientation_active,
            pelvis: orientation_active.then_some(warp.pelvis),
            spine: if orientation_active {
                warp.spine.clone()
            } else {
                Vec::new()
            },
        }
    }
}

#[derive(Default)]
pub(super) struct ConstraintSignatures {
    sockets: EntityHashMap<SocketSig>,
    look_at: EntityHashMap<LookAtSig>,
    two_bone: EntityHashMap<TwoBoneSig>,
    fabrik: EntityHashMap<FabrikSig>,
    node_constraint: EntityHashMap<NodeConstraintSig>,
    motion_warp: EntityHashMap<MotionWarpSig>,
}

type StructuralChanges = (
    Allow<Disabled>,
    Or<(
        Changed<ChildOf>,
        Changed<MeshSkin3d>,
        Changed<ModelInstance3d>,
        Changed<EntityIdentity>,
        Changed<SceneMember>,
    )>,
);

type LocalPoses<'w, 's> =
    Query<'w, 's, (Entity, &'static Transform), (Changed<Transform>, Allow<Disabled>)>;
type GlobalPoses<'w, 's> =
    Query<'w, 's, (Entity, &'static GlobalTransform), (Changed<GlobalTransform>, Allow<Disabled>)>;

type ChangedConstraints<'w, 's> = (
    Query<'w, 's, (Entity, &'static BoneSocket), (Changed<BoneSocket>, Allow<Disabled>)>,
    Query<'w, 's, (Entity, &'static LookAtIk3d), (Changed<LookAtIk3d>, Allow<Disabled>)>,
    Query<'w, 's, (Entity, &'static TwoBoneIk3d), (Changed<TwoBoneIk3d>, Allow<Disabled>)>,
    Query<'w, 's, (Entity, &'static FabrikIk3d), (Changed<FabrikIk3d>, Allow<Disabled>)>,
    Query<
        'w,
        's,
        (Entity, &'static NodeConstraint3d),
        (Changed<NodeConstraint3d>, Allow<Disabled>),
    >,
    Query<'w, 's, (Entity, &'static MotionWarp3d), (Changed<MotionWarp3d>, Allow<Disabled>)>,
);

type RemovedConstraints<'w, 's> = (
    RemovedComponents<'w, 's, BoneSocket>,
    RemovedComponents<'w, 's, LookAtIk3d>,
    RemovedComponents<'w, 's, TwoBoneIk3d>,
    RemovedComponents<'w, 's, FabrikIk3d>,
    RemovedComponents<'w, 's, NodeConstraint3d>,
    RemovedComponents<'w, 's, MotionWarp3d>,
);

#[allow(clippy::too_many_arguments)]
pub(super) fn changed(
    mut structure: ResMut<StructureChanged>,
    inputs: Query<(), StructuralChanges>,
    manager: Option<Res<SceneManager>>,
    mut last_revision: Local<Option<u64>>,
    (local, global): (LocalPoses, GlobalPoses),
    (mut removed_local, mut removed_global): (
        RemovedComponents<Transform>,
        RemovedComponents<GlobalTransform>,
    ),
    mut invalid: Local<(EntityHashSet, EntityHashSet)>,
    (sockets, look_at, two_bone, fabrik, node_constraint, motion_warp): ChangedConstraints,
    (
        mut rm_sockets,
        mut rm_look_at,
        mut rm_two_bone,
        mut rm_fabrik,
        mut rm_node_constraint,
        mut rm_motion_warp,
    ): RemovedConstraints,
    mut signatures: Local<ConstraintSignatures>,
) -> bool {
    // Joint topology is independent of animation values and per-frame numeric IK parameters,
    // except when a pose becomes unusable or a constraint's structural signature changes.
    let (invalid_local, invalid_global) = &mut *invalid;
    let local_changed = validity_changed(
        invalid_local,
        removed_local.read(),
        local.iter().map(|(entity, pose)| {
            (
                entity,
                pose.rotation.is_finite() && pose.affine().is_finite(),
            )
        }),
    );
    let global_changed = validity_changed(
        invalid_global,
        removed_global.read(),
        global
            .iter()
            .map(|(entity, pose)| (entity, pose.affine().is_finite())),
    );
    let constraint_changed =
        signatures_changed(&mut signatures.sockets, rm_sockets.read(), sockets.iter())
            | signatures_changed(&mut signatures.look_at, rm_look_at.read(), look_at.iter())
            | signatures_changed(
                &mut signatures.two_bone,
                rm_two_bone.read(),
                two_bone.iter(),
            )
            | signatures_changed(&mut signatures.fabrik, rm_fabrik.read(), fabrik.iter())
            | signatures_changed(
                &mut signatures.node_constraint,
                rm_node_constraint.read(),
                node_constraint.iter(),
            )
            | signatures_changed(
                &mut signatures.motion_warp,
                rm_motion_warp.read(),
                motion_warp.iter(),
            );
    // ScenePlugin also borrows the manager mutably to drain empty queues.
    let revision = manager.as_deref().map(SceneManager::revision);
    let scene_changed = std::mem::replace(&mut *last_revision, revision) != revision;
    std::mem::take(&mut structure.dirty)
        || !inputs.is_empty()
        || scene_changed
        || local_changed
        || global_changed
        || constraint_changed
}

fn signatures_changed<'a, C: 'a, S: StructuralSignature<C>>(
    tracked: &mut EntityHashMap<S>,
    removed: impl Iterator<Item = Entity>,
    updated: impl Iterator<Item = (Entity, &'a C)>,
) -> bool {
    let mut changed = false;
    for entity in removed {
        changed |= tracked.remove(&entity).is_some();
    }
    for (entity, component) in updated {
        if let Some(existing) = tracked.get_mut(&entity) {
            if !existing.matches(component) {
                existing.update_from(component);
                changed = true;
            }
        } else {
            tracked.insert(entity, S::from_component(component));
            changed = true;
        }
    }
    changed
}

fn validity_changed(
    invalid: &mut EntityHashSet,
    removed: impl Iterator<Item = Entity>,
    updated: impl Iterator<Item = (Entity, bool)>,
) -> bool {
    for entity in removed {
        invalid.remove(&entity);
    }
    let mut changed = false;
    for (entity, valid) in updated {
        changed |= if valid {
            invalid.remove(&entity)
        } else {
            invalid.insert(entity)
        };
    }
    changed
}
