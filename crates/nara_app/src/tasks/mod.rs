//! Bevy task pools and typed futures.
//!
//! Keep each `Task` with the state that needs its result. Dropping that handle cancels the
//! task under Bevy's cancellation semantics. A detached task may outlive the App.

#[cfg(feature = "tasks")]
mod queue;

#[cfg(feature = "tasks")]
pub use bevy_tasks::{
    AsyncComputeTaskPool, ComputeTaskPool, IoTaskPool, Task, TaskPool, TaskPoolBuilder, block_on,
    poll_once,
};
#[cfg(all(not(feature = "tasks"), not(target_arch = "wasm32")))]
use bevy_tasks::{ComputeTaskPool, TaskPoolBuilder};
#[cfg(feature = "tasks")]
pub use queue::{CancellationToken, CompletedTask, ScopedTaskQueue, TaskId, TaskPoolKind};

/// Returns the process-wide pool for per-frame parallel ECS and compute workloads.
#[cfg(any(feature = "tasks", not(target_arch = "wasm32")))]
pub fn compute_pool() -> &'static ComputeTaskPool {
    ComputeTaskPool::get_or_init(|| {
        TaskPoolBuilder::new()
            .thread_name("Nara Compute".to_owned())
            .build()
    })
}

/// Returns the process-wide pool for work that may span multiple frames.
/// Spawn with `async_compute_pool().spawn(future)` and keep the returned task with its owner.
#[cfg(feature = "tasks")]
pub fn async_compute_pool() -> &'static AsyncComputeTaskPool {
    AsyncComputeTaskPool::get_or_init(|| {
        TaskPoolBuilder::new()
            .num_threads(bevy_tasks::available_parallelism().min(4))
            .thread_name("Nara Async Compute".to_owned())
            .build()
    })
}

/// Returns the process-wide pool for I/O futures.
#[cfg(feature = "tasks")]
pub fn io_pool() -> &'static IoTaskPool {
    IoTaskPool::get_or_init(|| {
        TaskPoolBuilder::new()
            .num_threads(bevy_tasks::available_parallelism().min(2))
            .thread_name("Nara I/O".to_owned())
            .build()
    })
}
