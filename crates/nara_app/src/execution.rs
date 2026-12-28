use std::{
    any::TypeId,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
use nara_ecs::bevy_ecs::schedule::MultiThreadedExecutor;
use nara_ecs::bevy_ecs::{
    change_detection::{CheckChangeTicks, Tick},
    schedule::{
        ApplyDeferred, ConditionWithAccess, FixedBitSet, InternedSystemSet, Schedule,
        SingleThreadedExecutor, SystemExecutor, SystemSchedule, SystemWithAccess,
    },
    system::{
        IntoSystem, ReadOnlySystem, RunSystemError, System, SystemAccess, SystemIn,
        SystemStateFlags,
    },
    utils::prelude::DebugName,
    world::{DeferredWorld, World, unsafe_world_cell::UnsafeWorldCell},
};
use thiserror::Error;

use crate::{RuntimeFaultKind, RuntimeFaultReporter};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProfile {
    #[default]
    Serial,
    Parallel,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProfileError {
    #[error("parallel execution requires the parallel-executor feature")]
    ParallelNotBuilt,
    #[error("parallel execution is unavailable on this target")]
    UnsupportedTarget,
    #[error("the Bevy compute pool has no worker threads")]
    EmptyComputePool,
}

impl ExecutionProfile {
    pub(crate) fn validate(self) -> Result<(), ExecutionProfileError> {
        if self == Self::Serial {
            return Ok(());
        }
        #[cfg(not(feature = "parallel-executor"))]
        return Err(ExecutionProfileError::ParallelNotBuilt);
        #[cfg(all(feature = "parallel-executor", target_arch = "wasm32"))]
        return Err(ExecutionProfileError::UnsupportedTarget);
        #[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
        {
            let pool = crate::tasks::compute_pool();
            if pool.thread_num() == 0 {
                return Err(ExecutionProfileError::EmptyComputePool);
            }
            Ok(())
        }
    }

    pub(crate) fn configure_executor(self, schedule: &mut Schedule, execution: ScheduleExecution) {
        #[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
        if self == Self::Parallel {
            schedule.set_executor(PermitExecutor {
                inner: MultiThreadedExecutor::new(),
                execution,
            });
            return;
        }
        schedule.set_executor(PermitExecutor {
            inner: SingleThreadedExecutor::new(),
            execution,
        });
    }
}

#[derive(Clone)]
pub(crate) struct ScheduleExecution {
    reporter: RuntimeFaultReporter,
    enabled: Arc<AtomicBool>,
    is_lifecycle: bool,
    #[cfg(feature = "profiling")]
    invocation: Arc<crate::profiling::Invocation>,
}

impl ScheduleExecution {
    pub(crate) fn new(reporter: RuntimeFaultReporter, is_lifecycle: bool) -> Self {
        Self {
            reporter,
            #[cfg(feature = "profiling")]
            invocation: Arc::default(),
            enabled: Arc::new(AtomicBool::new(!is_lifecycle)),
            is_lifecycle,
        }
    }

    pub(crate) fn is_lifecycle(&self) -> bool {
        self.is_lifecycle
    }

    pub(crate) fn mark_lifecycle(&mut self) {
        self.is_lifecycle = true;
        self.protect_lifecycle();
    }

    pub(crate) fn protect_lifecycle(&self) {
        self.enabled.store(false, Ordering::Relaxed);
    }

    pub(crate) fn enter_lifecycle(&self) -> impl Drop + '_ {
        self.enabled.store(true, Ordering::Relaxed);
        LifecyclePermit(self)
    }

    fn can_run(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && self.reporter.fault_ref().is_none()
    }

    /// Installs guards before Bevy moves new systems out of the graph and into its executor.
    pub(crate) fn prepare(&self, schedule: &mut Schedule) {
        if !schedule.is_changed() {
            return;
        }
        #[cfg(feature = "profiling")]
        self.invocation.schedule(format!("{:?}", schedule.label()));
        let graph = schedule.graph_mut();
        let keys: Vec<_> = graph.systems.iter().map(|(key, _, _)| key).collect();
        for key in keys {
            let system = &mut graph.systems[key];
            let system_type = system.system_type();
            // Bevy keeps initialized access private; replacing an initialized node
            // would erase its access and invalidate parallel scheduling.
            if system.access().is_none()
                && !system.flags().contains(GUARDED)
                && system_type != TypeId::of::<ApplyDeferred>()
            {
                let placeholder = SystemWithAccess::new(Box::new(IntoSystem::into_system(|| ())));
                let inner = Box::new(std::mem::replace(system, placeholder));
                *system = SystemWithAccess::new(Box::new(GuardedSystem {
                    #[cfg(feature = "profiling")]
                    name_id: self.invocation.intern(inner.name().to_string()),
                    inner,
                    execution: self.clone(),
                    kind: RuntimeFaultKind::System,
                }));
            }
            if let Some(conditions) = graph.systems.get_conditions_mut(key) {
                self.prepare_conditions(conditions);
            }
        }
        let keys: Vec<_> = graph.system_sets.iter().map(|(key, _, _)| key).collect();
        for key in keys {
            if let Some(conditions) = graph.system_sets.get_conditions_mut(key) {
                self.prepare_conditions(conditions);
            }
        }
    }

    fn prepare_conditions(&self, conditions: &mut [ConditionWithAccess]) {
        for condition in conditions {
            if !condition.flags().contains(GUARDED) {
                let placeholder = Box::new(IntoSystem::into_system(|| false));
                condition.condition = Box::new(GuardedCondition {
                    #[cfg(feature = "profiling")]
                    name_id: self
                        .invocation
                        .intern(condition.condition.name().to_string()),
                    inner: std::mem::replace(&mut condition.condition, placeholder),
                    execution: self.clone(),
                    kind: RuntimeFaultKind::RunCondition,
                });
            }
        }
    }
}

// Preserve original system type identity. This private marker is outside Bevy's
// currently assigned flag bits and does not change its access requirements.
const GUARDED: SystemStateFlags = SystemStateFlags::from_bits_retain(1 << 7);

struct PermitExecutor<E> {
    inner: E,
    execution: ScheduleExecution,
}

impl<E: SystemExecutor> SystemExecutor for PermitExecutor<E> {
    fn init(&mut self, schedule: &SystemSchedule) {
        self.inner.init(schedule);
    }

    fn run(
        &mut self,
        schedule: &mut SystemSchedule,
        world: &mut World,
        skip_systems: Option<&FixedBitSet>,
        error_handler: nara_ecs::bevy_ecs::error::ErrorHandler,
    ) {
        if self.execution.can_run() {
            let _scope = self.execution.reporter.scope();
            #[cfg(feature = "profiling")]
            let _schedule = self.execution.invocation.publish(world);
            self.inner.run(schedule, world, skip_systems, error_handler);
        }
    }

    fn set_apply_final_deferred(&mut self, value: bool) {
        self.inner.set_apply_final_deferred(value);
    }
}

struct LifecyclePermit<'a>(&'a ScheduleExecution);

impl Drop for LifecyclePermit<'_> {
    fn drop(&mut self) {
        self.0.protect_lifecycle();
    }
}

type GuardedCondition = GuardedSystem<dyn ReadOnlySystem<In = (), Out = bool>>;

/// Keeps Bevy's access, change ticks and deferred buffers on the wrapped system.
struct GuardedSystem<S: ?Sized> {
    inner: Box<S>,
    #[cfg(feature = "profiling")]
    name_id: u32,
    execution: ScheduleExecution,
    kind: RuntimeFaultKind,
}

impl<S: System + ?Sized> System for GuardedSystem<S>
where
    S::Out: Default,
{
    type In = S::In;
    type Out = S::Out;

    fn name(&self) -> DebugName {
        self.inner.name()
    }

    fn system_type(&self) -> TypeId {
        self.inner.system_type()
    }

    fn flags(&self) -> SystemStateFlags {
        self.inner.flags() | GUARDED
    }

    unsafe fn run_unsafe(
        &mut self,
        input: SystemIn<'_, Self>,
        world: UnsafeWorldCell,
    ) -> Result<Self::Out, RunSystemError> {
        if !self.execution.can_run() {
            return Ok(Self::Out::default());
        }
        let _scope = self.execution.reporter.scope();
        #[cfg(feature = "profiling")]
        let _span = self.execution.invocation.begin(
            self.name_id,
            if matches!(self.kind, RuntimeFaultKind::RunCondition) {
                2
            } else {
                1
            },
        );
        // SAFETY: Initialization returns exactly the inner system's access.
        match unsafe { self.inner.run_unsafe(input, world) } {
            Err(RunSystemError::Failed(error))
                if self.execution.reporter.record_error(self.kind, &error) =>
            {
                Ok(Self::Out::default())
            }
            result => result,
        }
    }

    fn apply_deferred(&mut self, world: &mut World) {
        if self.execution.can_run() {
            let _scope = self.execution.reporter.scope();
            #[cfg(feature = "profiling")]
            let _span = self.execution.invocation.begin(self.name_id, 3);
            self.inner.apply_deferred(world);
        }
    }

    fn queue_deferred(&mut self, world: DeferredWorld) {
        if self.execution.can_run() {
            self.inner.queue_deferred(world);
        }
    }

    fn initialize(&mut self, world: &mut World) -> SystemAccess {
        self.inner.initialize(world)
    }

    fn check_change_tick(&mut self, check: CheckChangeTicks) {
        self.inner.check_change_tick(check);
    }

    fn default_system_sets(&self) -> Vec<InternedSystemSet> {
        self.inner.default_system_sets()
    }

    fn get_last_run(&self) -> Tick {
        self.inner.get_last_run()
    }

    fn set_last_run(&mut self, last_run: Tick) {
        self.inner.set_last_run(last_run);
    }
}

// SAFETY: The inner system is read-only and the fault slot is outside the world.
unsafe impl ReadOnlySystem for GuardedCondition {}

/// An observer that can be registered with [`crate::App::add_observer`].
/// Typed observer systems bind their fault handling and deferred buffers to the app.
pub trait IntoAppObserver<M>: Send + 'static {
    fn into_app_observer(
        self,
        reporter: RuntimeFaultReporter,
    ) -> nara_ecs::bevy_ecs::observer::Observer;
}

impl IntoAppObserver<()> for nara_ecs::bevy_ecs::observer::Observer {
    fn into_app_observer(self, reporter: RuntimeFaultReporter) -> Self {
        self.run_if(move || reporter.fault_ref().is_none())
    }
}

impl<E, M, O> IntoAppObserver<(E, M)> for O
where
    E: nara_ecs::bevy_ecs::event::EventPattern,
    O: nara_ecs::bevy_ecs::system::IntoObserverSystem<E, M>,
{
    fn into_app_observer(
        self,
        reporter: RuntimeFaultReporter,
    ) -> nara_ecs::bevy_ecs::observer::Observer {
        nara_ecs::bevy_ecs::observer::Observer::new(GuardedSystem {
            #[cfg(feature = "profiling")]
            name_id: 0,
            inner: Box::new(O::into_system(self)),
            execution: ScheduleExecution::new(reporter, false),
            kind: RuntimeFaultKind::Observer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::schedule::{IntoScheduleConfigs, ScheduleLabel};
    use nara_ecs::{ResMut, Resource};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, ScheduleLabel)]
    struct Test;
    #[derive(Resource, Default)]
    struct Counter(u32);

    #[test]
    fn guarding_preinitialized_graph_preserves_conflicting_access() {
        let mut world = World::new();
        world.init_resource::<Counter>();
        let mut schedule = Schedule::new(Test);
        schedule.add_systems(
            (
                |mut value: ResMut<Counter>| value.0 += 1,
                |mut value: ResMut<Counter>| value.0 += 2,
            )
                .chain(),
        );
        schedule.graph_mut().initialize(&mut world);
        let access = |schedule: &Schedule| {
            schedule
                .graph()
                .systems
                .iter()
                .map(|(key, _, _)| schedule.graph().systems[key].access().clone())
                .collect::<Vec<_>>()
        };
        let before = access(&schedule);
        assert_eq!(before.len(), 2);
        assert!(!before[0].is_compatible(&before[1]));
        ScheduleExecution::new(RuntimeFaultReporter::new(), false).prepare(&mut schedule);
        assert_eq!(before, access(&schedule));
    }
}
