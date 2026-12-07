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
        ApplyDeferred, ConditionWithAccess, InternedSystemSet, Schedule, SingleThreadedExecutor,
        SystemWithAccess,
    },
    system::{IntoSystem, ReadOnlySystem, RunSystemError, System, SystemAccess, SystemStateFlags},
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
            use bevy_tasks::{ComputeTaskPool, TaskPoolBuilder};

            let pool = ComputeTaskPool::get_or_init(|| TaskPoolBuilder::new().build());
            if pool.thread_num() == 0 {
                return Err(ExecutionProfileError::EmptyComputePool);
            }
            Ok(())
        }
    }

    pub(crate) fn configure_executor(self, schedule: &mut Schedule) {
        #[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
        if self == Self::Parallel {
            schedule.set_executor(MultiThreadedExecutor::new());
            return;
        }
        schedule.set_executor(SingleThreadedExecutor::new());
    }
}

#[derive(Clone)]
pub(crate) struct ScheduleExecution {
    reporter: RuntimeFaultReporter,
    enabled: Arc<AtomicBool>,
}

impl ScheduleExecution {
    pub(crate) fn new(reporter: RuntimeFaultReporter) -> Self {
        Self {
            reporter,
            enabled: Arc::new(AtomicBool::new(true)),
        }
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
        let graph = schedule.graph_mut();
        let keys: Vec<_> = graph.systems.iter().map(|(key, _, _)| key).collect();
        for key in keys {
            let system = &mut graph.systems[key];
            let system_type = system.system_type();
            if system_type != TypeId::of::<GuardedSystem<SystemWithAccess>>()
                && system_type != TypeId::of::<ApplyDeferred>()
            {
                let placeholder = SystemWithAccess::new(Box::new(IntoSystem::into_system(|| ())));
                let inner = Box::new(std::mem::replace(system, placeholder));
                *system = SystemWithAccess::new(Box::new(GuardedSystem {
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
            if condition.system_type() != TypeId::of::<GuardedCondition>() {
                let placeholder = Box::new(IntoSystem::into_system(|| false));
                condition.condition = Box::new(GuardedCondition {
                    inner: std::mem::replace(&mut condition.condition, placeholder),
                    execution: self.clone(),
                    kind: RuntimeFaultKind::RunCondition,
                });
            }
        }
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
    execution: ScheduleExecution,
    kind: RuntimeFaultKind,
}

impl<S: System<In = ()> + ?Sized> System for GuardedSystem<S>
where
    S::Out: Default,
{
    type In = ();
    type Out = S::Out;

    fn name(&self) -> DebugName {
        self.inner.name()
    }

    fn flags(&self) -> SystemStateFlags {
        self.inner.flags()
    }

    unsafe fn run_unsafe(
        &mut self,
        (): (),
        world: UnsafeWorldCell,
    ) -> Result<Self::Out, RunSystemError> {
        if !self.execution.can_run() {
            return Ok(Self::Out::default());
        }
        let _scope = self.execution.reporter.scope();
        // SAFETY: Initialization returns exactly the inner system's access.
        match unsafe { self.inner.run_unsafe((), world) } {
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
