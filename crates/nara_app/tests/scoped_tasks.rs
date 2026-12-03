#![cfg(feature = "tasks")]

use nara_app::tasks::{TaskPool, async_compute_pool, io_pool};

#[test]
fn each_pool_completes_more_than_64_tasks_in_one_scope() {
    const TASK_COUNT: usize = 65;
    let pools: [&TaskPool; 2] = [io_pool(), async_compute_pool()];
    for pool in pools {
        let mut completed = pool.scope(|scope| {
            for task in 0..TASK_COUNT {
                scope.spawn(std::future::ready(task));
            }
        });
        completed.sort_unstable();
        assert_eq!(completed, (0..TASK_COUNT).collect::<Vec<_>>());
    }
}
