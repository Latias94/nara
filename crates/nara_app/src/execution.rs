#[cfg(all(feature = "parallel-executor", not(target_arch = "wasm32")))]
use nara_ecs::bevy_ecs::schedule::MultiThreadedExecutor;
use nara_ecs::bevy_ecs::schedule::{Schedule, SingleThreadedExecutor};
use thiserror::Error;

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
