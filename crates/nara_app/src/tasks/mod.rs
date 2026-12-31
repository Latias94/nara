//! Bevy task pools and typed futures.
//!
//! Keep each `Task` with the state that needs its result. Dropping that handle cancels the
//! task under Bevy's cancellation semantics. A detached task may outlive the App.

#[cfg(feature = "tasks")]
mod policy;
#[cfg(feature = "tasks")]
pub use policy::{
    ActiveTaskPoolConfig, TaskPoolDrift, TaskPoolInitReport, TaskPoolPolicy,
    active_task_pool_config, configure_task_pools,
};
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
pub use queue::{
    CancellationToken, CompletedTask, ScopedTaskQueue, TaskBacklog, TaskCapacityError, TaskFailure,
    TaskId, TaskPoolKind,
};

/// Returns the process-wide pool for per-frame parallel ECS and compute workloads.
#[cfg(any(feature = "tasks", not(target_arch = "wasm32")))]
pub fn compute_pool() -> &'static ComputeTaskPool {
    #[cfg(feature = "tasks")]
    let threads = TaskPoolPolicy::default().compute_threads;
    #[cfg(not(feature = "tasks"))]
    let threads = bevy_tasks::available_parallelism();
    ComputeTaskPool::get_or_init(|| build_pool("Nara Compute", threads))
}

/// Returns the process-wide pool for work that may span multiple frames.
/// Spawn with `async_compute_pool().spawn(future)` and keep the returned task with its owner.
#[cfg(feature = "tasks")]
pub fn async_compute_pool() -> &'static AsyncComputeTaskPool {
    AsyncComputeTaskPool::get_or_init(|| {
        build_pool(
            "Nara Async Compute",
            TaskPoolPolicy::default().async_compute_threads,
        )
    })
}

/// Returns the process-wide pool for I/O futures.
#[cfg(feature = "tasks")]
pub fn io_pool() -> &'static IoTaskPool {
    IoTaskPool::get_or_init(|| build_pool("Nara I/O", TaskPoolPolicy::default().io_threads))
}

#[cfg(any(feature = "tasks", not(target_arch = "wasm32")))]
fn build_pool(name: &str, threads: usize) -> bevy_tasks::TaskPool {
    TaskPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(name.to_owned())
        .build()
}
