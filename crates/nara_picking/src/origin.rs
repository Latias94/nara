#[cfg(feature = "3d")]
use nara_app::RealTime;
use nara_app::{App, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Entity, Has, IntoScheduleConfigs, Query, QueryState, Res, ResMut, Resource, SystemParam, World,
    bevy_ecs::{
        change_detection::Tick,
        entity::{Entities, EntityHashMap, EntityHashSet},
        query::ReadOnlyQueryData,
        system::{ReadOnlySystemParam, SystemAccess, SystemMeta, SystemParamValidationError},
        world::unsafe_world_cell::UnsafeWorldCell,
    },
    query_including_disabled,
};
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{ChildOf, GlobalTransform, OriginExempt, OriginRebaseHandlerSet},
};

struct InclusiveQuery<'w, 's, D: ReadOnlyQueryData>(Query<'w, 's, D>);

// SAFETY: All access is registered and fetched through Query with the same inclusive state.
unsafe impl<D: ReadOnlyQueryData + 'static> SystemParam for InclusiveQuery<'_, '_, D> {
    type State = QueryState<D>;
    type Item<'w, 's> = InclusiveQuery<'w, 's, D>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<D>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: The caller provides the access registered for this query state.
        unsafe { Query::<D>::get_param(state, meta, world, tick) }.map(InclusiveQuery)
    }
}

// SAFETY: The wrapped query reads components only.
unsafe impl<D: ReadOnlyQueryData + 'static> ReadOnlySystemParam for InclusiveQuery<'_, '_, D> {}

#[derive(SystemParam)]
pub(crate) struct OriginDomains<'w, 's> {
    nodes: InclusiveQuery<'w, 's, (Option<&'static ChildOf>, Has<OriginExempt>)>,
    entities: &'w Entities,
}

impl OriginDomains<'_, '_> {
    pub(crate) fn is_exempt(&self, mut entity: Entity) -> bool {
        for _ in 0..self.entities.len() {
            let Ok((parent, exempt)) = self.nodes.0.get(entity) else {
                break;
            };
            if exempt {
                return true;
            }
            let Some(parent) = parent else { break };
            entity = parent.parent();
        }
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub(crate) struct CaptureRebase;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<OriginHistory>() {
        app.init_resource::<OriginHistory>()?.add_systems(
            WorldOriginRebase,
            capture_rebase
                .in_set(CaptureRebase)
                .in_set(OriginRebaseHandlerSet::Picking),
        )?;
    }
    Ok(())
}

#[derive(Default, Resource)]
pub(crate) struct OriginHistory(Vec<Rebase>);

struct Rebase {
    #[cfg(feature = "3d")]
    frame: u64,
    #[cfg(feature = "3d")]
    before: [f64; 3],
    nominal: [f64; 3],
    captured: EntityHashSet,
    exceptions: EntityHashMap<Vec3>,
}

fn capture_rebase(
    entities: Query<Entity, nara_ecs::With<GlobalTransform>>,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    #[cfg(feature = "3d")] time: Res<RealTime>,
    mut history: ResMut<OriginHistory>,
) {
    let nominal = (-event.delta).as_dvec3().to_array();
    let mut step = Rebase {
        #[cfg(feature = "3d")]
        frame: time.frame,
        #[cfg(feature = "3d")]
        before: subtract(event.accumulated_offset, negate(nominal)),
        nominal,
        captured: EntityHashSet::default(),
        exceptions: EntityHashMap::default(),
    };
    for entity in &entities {
        // A missing movable record returns the supplied sentinel. Exempt fallback is zero.
        let actual = poses.translate_position(entity, Vec3::ZERO, Vec3::splat(f32::NAN));
        if !actual.is_nan() {
            step.captured.insert(entity);
            if actual != -event.delta {
                step.exceptions.insert(entity, actual);
            }
        }
    }
    history.0.push(step);
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PresentationShift<'a> {
    steps: &'a [Rebase],
    residual: [f64; 3],
}

impl OriginHistory {
    #[cfg(feature = "2d")]
    pub(crate) fn cursor(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn since(&self, cursor: usize, nominal: [f64; 3]) -> PresentationShift<'_> {
        let steps = self.0.get(cursor..).unwrap_or_default();
        let residual = steps
            .iter()
            .fold(nominal, |delta, step| subtract(delta, step.nominal));
        PresentationShift { steps, residual }
    }

    #[cfg(feature = "3d")]
    pub(crate) fn for_packet(
        &self,
        frame: u64,
        presented: [f64; 3],
        current: [f64; 3],
    ) -> PresentationShift<'_> {
        // Runtime packet indices identify the capture frame. An independent producer can
        // use its own counter, so fall back to the matching captured basis when needed.
        let expected = self.0.partition_point(|step| step.frame <= frame);
        let cursor = if self
            .0
            .get(expected)
            .is_some_and(|step| step.before == presented)
            || (expected == self.0.len() && presented == current)
        {
            expected
        } else {
            self.0
                .iter()
                .rposition(|step| step.before == presented)
                .unwrap_or(self.0.len())
        };
        self.since(cursor, subtract(presented, current))
    }
}

impl PresentationShift<'_> {
    #[cfg(feature = "3d")]
    pub(crate) fn without_history(presented: [f64; 3], current: [f64; 3]) -> Self {
        Self {
            steps: &[],
            residual: subtract(presented, current),
        }
    }

    #[cfg(feature = "physics-3d")]
    pub(crate) fn movable(self) -> [f64; 3] {
        self.steps
            .iter()
            .fold(self.residual, |delta, step| add(delta, step.nominal))
    }

    #[cfg(feature = "physics-3d")]
    pub(crate) fn exceptions(self) -> impl Iterator<Item = Entity> + 'static {
        // Collect only non-uniform shifts. Most entities share one of the two domain rays.
        self.steps
            .iter()
            .flat_map(|step| step.exceptions.keys().copied())
            .collect::<EntityHashSet>()
            .into_iter()
    }

    pub(crate) fn for_entity(self, entity: Entity, domains: &OriginDomains) -> [f64; 3] {
        let mut actual = [0.0; 3];
        let mut missing = self.residual;
        for step in self.steps {
            if let Some(displacement) = step.exceptions.get(&entity) {
                actual = add(actual, displacement.as_dvec3().to_array());
            } else if step.captured.contains(&entity) {
                actual = add(actual, step.nominal);
            } else {
                missing = add(missing, step.nominal);
            }
        }
        if missing != [0.0; 3] && !domains.is_exempt(entity) {
            add(actual, missing)
        } else {
            actual
        }
    }
}

pub(crate) fn subtract(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] - b[axis])
}

fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| a[axis] + b[axis])
}

#[cfg(feature = "3d")]
fn negate(a: [f64; 3]) -> [f64; 3] {
    a.map(|axis| -axis)
}
