use super::{AsyncComputeTaskPool, ComputeTaskPool, IoTaskPool, build_pool};

/// Requested worker counts. Zero requests the minimum of one worker.
/// Single-threaded targets report one effective worker per pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskPoolPolicy {
    pub compute_threads: usize,
    pub async_compute_threads: usize,
    pub io_threads: usize,
}

impl TaskPoolPolicy {
    /// Derives platform-tiered worker counts from `available` hardware threads:
    /// - Native desktop scales `async_compute` (`(available / 2).clamp(2, 16)`) and `io`
    ///   (`(available / 4).clamp(2, 8)`) proportionally without exceeding `available`.
    /// - WebAssembly targets keep single-threaded `1 / 1 / 1` pools.
    #[must_use]
    pub const fn for_parallelism(available: usize) -> Self {
        let available = if available == 0 { 1 } else { available };
        #[cfg(target_family = "wasm")]
        {
            let _ = available;
            Self {
                compute_threads: 1,
                async_compute_threads: 1,
                io_threads: 1,
            }
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let half = available / 2;
            let async_compute = if half < 2 {
                2
            } else if half > 16 {
                16
            } else {
                half
            };
            let quarter = available / 4;
            let io = if quarter < 2 {
                2
            } else if quarter > 8 {
                8
            } else {
                quarter
            };
            Self {
                compute_threads: available,
                async_compute_threads: if async_compute > available {
                    available
                } else {
                    async_compute
                },
                io_threads: if io > available { available } else { io },
            }
        }
    }
}

impl Default for TaskPoolPolicy {
    fn default() -> Self {
        Self::for_parallelism(bevy_tasks::available_parallelism())
    }
}

/// Each field is absent until the corresponding Bevy pool is initialized.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveTaskPoolConfig {
    pub compute_threads: Option<usize>,
    pub async_compute_threads: Option<usize>,
    pub io_threads: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskPoolDrift {
    pub pool: &'static str,
    pub requested: usize,
    pub active: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskPoolInitReport {
    /// At least one pool had already been initialized by another call or host.
    pub already_initialized: bool,
    pub active: ActiveTaskPoolConfig,
    pub drift: Vec<TaskPoolDrift>,
}

/// Observes the actual process pools without creating any of them.
pub fn active_task_pool_config() -> ActiveTaskPoolConfig {
    ActiveTaskPoolConfig {
        compute_threads: ComputeTaskPool::try_get().map(|p| p.thread_num()),
        async_compute_threads: AsyncComputeTaskPool::try_get().map(|p| p.thread_num()),
        io_threads: IoTaskPool::try_get().map(|p| p.thread_num()),
    }
}

/// Call before driving the app or spawning tasks. Bevy initializes each pool once.
/// Count initializer executions so a concurrent host winning initialization is reported too.
pub fn configure_task_pools(policy: TaskPoolPolicy) -> TaskPoolInitReport {
    let mut initialized = 0;
    let mut build = |name, threads| {
        initialized += 1;
        build_pool(name, threads)
    };
    let compute = ComputeTaskPool::get_or_init(|| build("Nara Compute", policy.compute_threads));
    let background = AsyncComputeTaskPool::get_or_init(|| {
        build("Nara Async Compute", policy.async_compute_threads)
    });
    let io = IoTaskPool::get_or_init(|| build("Nara I/O", policy.io_threads));
    let mut drift = Vec::new();
    for (pool, requested, active) in [
        ("compute", policy.compute_threads, compute.thread_num()),
        (
            "async_compute",
            policy.async_compute_threads,
            background.thread_num(),
        ),
        ("io", policy.io_threads, io.thread_num()),
    ] {
        let requested = requested.max(1);
        if requested != active {
            drift.push(TaskPoolDrift {
                pool,
                requested,
                active,
            });
        }
    }
    TaskPoolInitReport {
        already_initialized: initialized != 3,
        active: active_task_pool_config(),
        drift,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn desktop_policy_scales_proportionally_without_tiny_caps() {
        assert_eq!(
            TaskPoolPolicy::for_parallelism(1),
            TaskPoolPolicy {
                compute_threads: 1,
                async_compute_threads: 1,
                io_threads: 1,
            }
        );
        assert_eq!(
            TaskPoolPolicy::for_parallelism(8),
            TaskPoolPolicy {
                compute_threads: 8,
                async_compute_threads: 4,
                io_threads: 2,
            }
        );
        assert_eq!(
            TaskPoolPolicy::for_parallelism(32),
            TaskPoolPolicy {
                compute_threads: 32,
                async_compute_threads: 16,
                io_threads: 8,
            }
        );
        assert_eq!(
            TaskPoolPolicy::for_parallelism(64),
            TaskPoolPolicy {
                compute_threads: 64,
                async_compute_threads: 16,
                io_threads: 8,
            }
        );
    }

    #[test]
    fn host_configuration_and_repeat_requests_report_actual_workers() {
        // A plain cargo test can share a process with tests that drive the ECS.
        let before = active_task_pool_config();
        let policy = TaskPoolPolicy {
            compute_threads: 2,
            async_compute_threads: 1,
            io_threads: 1,
        };
        let first = configure_task_pools(policy);
        assert_eq!(
            first.already_initialized,
            before != ActiveTaskPoolConfig::default()
        );
        if !first.already_initialized {
            assert!(first.drift.is_empty());
            assert_eq!(
                first.active,
                ActiveTaskPoolConfig {
                    compute_threads: Some(2),
                    async_compute_threads: Some(1),
                    io_threads: Some(1)
                }
            );
        }
        let compute = first.active.compute_threads.unwrap();
        let io = first.active.io_threads.unwrap();
        let second = configure_task_pools(TaskPoolPolicy {
            compute_threads: compute + 1,
            async_compute_threads: first.active.async_compute_threads.unwrap(),
            io_threads: io + 2,
        });
        assert!(second.already_initialized);
        assert_eq!(second.active, first.active);
        assert_eq!(
            second.drift,
            [
                TaskPoolDrift {
                    pool: "compute",
                    requested: compute + 1,
                    active: compute
                },
                TaskPoolDrift {
                    pool: "io",
                    requested: io + 2,
                    active: io
                },
            ]
        );
    }
}

#[test]
fn zero_workers_requests_the_minimum_without_drift() {
    let report = configure_task_pools(TaskPoolPolicy {
        compute_threads: 0,
        async_compute_threads: 0,
        io_threads: 0,
    });
    let minimum = configure_task_pools(TaskPoolPolicy {
        compute_threads: 1,
        async_compute_threads: 1,
        io_threads: 1,
    });
    assert_eq!(report.drift, minimum.drift);
    if !report.already_initialized {
        assert!(report.drift.is_empty());
    }
}
