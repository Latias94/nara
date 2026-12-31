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

#[cfg(not(target_arch = "wasm32"))]
mod queue {
    use std::{
        cell::Cell,
        future::{pending, ready},
        sync::mpsc,
        time::{Duration, Instant},
    };

    use nara_app::prelude::{
        App, CancellationToken, CompletedTask, CoreStage, ScopedTaskQueue, TaskPoolKind,
    };
    use nara_ecs::{ResMut, Resource};

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "task queue did not settle");
            std::thread::yield_now();
        }
    }

    fn wait_for_ready<T, K>(queue: &mut ScopedTaskQueue<T, K>, count: usize) {
        wait_until(|| {
            queue.poll_ready();
            queue.ready_count() == count
        });
    }

    #[test]
    fn scoped_queue_drains_with_per_frame_budget() {
        let mut queue = ScopedTaskQueue::<usize>::new();
        let mut expected = Vec::new();
        for value in 0..6 {
            let id = queue.spawn_compute(|_| ready(value)).unwrap();
            expected.push(CompletedTask {
                id,
                key: None,
                generation: queue.generation(),
                value,
            });
            // Establish completion order independently of the worker count.
            wait_for_ready(&mut queue, value + 1);
        }
        assert!(queue.drain_ready(0).is_empty());
        assert_eq!(queue.ready_count(), 6);
        for frame in expected.as_chunks::<2>().0 {
            assert_eq!(queue.drain_ready(2), frame.as_slice());
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn scoped_queue_invalidate_scope_cancels_and_discards_stale_results() {
        let mut queue = ScopedTaskQueue::<usize>::new();
        queue.spawn_compute(|_| ready(1)).unwrap();
        wait_for_ready(&mut queue, 1);

        let (started, token) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (finished, observed) = mpsc::channel();
        let old_id = queue
            .spawn_io(|cancel| async move {
                started.send(cancel.clone()).unwrap();
                gate.recv_timeout(TIMEOUT).unwrap();
                finished.send(cancel.is_cancelled()).unwrap();
                2
            })
            .unwrap();
        let token = token.recv_timeout(TIMEOUT).unwrap();
        assert!(!token.is_cancelled());
        let generation = queue.generation();
        assert_eq!(queue.invalidate_scope(), generation + 1);
        assert!(token.is_cancelled());
        assert!(queue.is_empty());
        release.send(()).unwrap();
        assert!(observed.recv_timeout(TIMEOUT).unwrap());
        assert!(queue.drain_ready(2).is_empty());

        let id = queue.spawn_compute(|_| ready(3)).unwrap();
        assert_ne!(id, old_id);
        wait_for_ready(&mut queue, 1);
        assert_eq!(
            queue.drain_ready(2),
            [CompletedTask {
                id,
                key: None,
                generation: generation + 1,
                value: 3,
            }]
        );
    }

    #[test]
    fn scoped_queue_keyed_spawn_replaces_superseded_work() {
        let mut queue = ScopedTaskQueue::<usize, &str>::new();
        let mut first = None;
        let old_id = queue
            .spawn_keyed(TaskPoolKind::AsyncCompute, "chunk-0", |cancel| {
                first = Some(cancel);
                pending()
            })
            .unwrap();
        let id = queue
            .spawn_keyed(TaskPoolKind::Io, "chunk-0", |_| ready(42))
            .unwrap();
        assert!(first.unwrap().is_cancelled());
        assert!(!queue.cancel(old_id));
        assert_eq!(queue.in_flight_count(), 1);
        wait_for_ready(&mut queue, 1);
        assert_eq!(
            queue.drain_ready(2),
            [CompletedTask {
                id,
                key: Some("chunk-0"),
                generation: queue.generation(),
                value: 42,
            }]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn scoped_queue_replaces_and_cancels_buffered_results() {
        let mut queue = ScopedTaskQueue::<usize, u32>::new();
        let mut first = None;
        queue
            .spawn_keyed(TaskPoolKind::Io, 7, |cancel| {
                first = Some(cancel);
                ready(1)
            })
            .unwrap();
        wait_for_ready(&mut queue, 1);
        queue
            .spawn_keyed(TaskPoolKind::AsyncCompute, 7, |_| ready(2))
            .unwrap();
        assert!(first.unwrap().is_cancelled());
        assert_eq!(queue.ready_count(), 0);
        let other = queue.spawn_compute(|_| ready(3)).unwrap();
        wait_for_ready(&mut queue, 2);
        assert!(queue.cancel_key(&7));
        assert!(!queue.cancel_key(&7));
        assert_eq!(queue.ready_count(), 1);
        assert!(queue.cancel(other));
        assert!(!queue.cancel(other));
        assert!(queue.drain_ready(2).is_empty());
    }

    #[test]
    fn scoped_queue_skips_cancelled_results_without_spending_the_budget() {
        let mut queue = ScopedTaskQueue::<usize>::new();
        let pending_id = queue.spawn_io(|_| pending()).unwrap();
        let mut token = None;
        queue
            .spawn_compute(|cancel| {
                token = Some(cancel);
                ready(1)
            })
            .unwrap();
        wait_for_ready(&mut queue, 1);
        token.unwrap().cancel();
        let current = queue.spawn_compute(|_| ready(2)).unwrap();
        wait_until(|| {
            queue.poll_ready();
            queue.in_flight_count() == 1
        });
        let results = queue.drain_ready(1);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, current);
        assert!(queue.cancel(pending_id));
        assert!(queue.is_empty());
    }

    #[test]
    fn scoped_queue_drop_cancels_in_flight_tokens() {
        let mut queue = ScopedTaskQueue::<()>::new();
        let mut token = None;
        queue
            .spawn_io(|cancel| {
                token = Some(cancel);
                pending()
            })
            .unwrap();
        let token: CancellationToken = token.unwrap();
        assert!(!token.is_cancelled());
        drop(queue);
        assert!(token.is_cancelled());
    }

    #[test]
    fn scoped_queue_works_as_ecs_resource() {
        #[derive(Default, Resource)]
        struct Received(Vec<CompletedTask<usize, u32>>);

        let mut queue = ScopedTaskQueue::<usize, u32>::new();
        let id = queue
            .spawn_keyed(TaskPoolKind::Io, 7, |_| ready(42))
            .unwrap();
        let mut app = App::new();
        app.insert_resource(queue).unwrap();
        app.init_resource::<Received>().unwrap();
        app.add_systems(
            CoreStage::TaskUpdate,
            |mut queue: ResMut<ScopedTaskQueue<usize, u32>>, mut received: ResMut<Received>| {
                received.0.extend(queue.drain_ready(1));
            },
        )
        .unwrap();
        wait_until(|| {
            app.update_with_delta(Duration::ZERO).unwrap();
            !app.world().resource::<Received>().0.is_empty()
        });
        assert_eq!(
            app.world().resource::<Received>().0,
            [CompletedTask {
                id,
                key: Some(7),
                generation: 0,
                value: 42,
            }]
        );
        assert!(
            app.world()
                .resource::<ScopedTaskQueue<usize, u32>>()
                .is_empty()
        );
    }

    #[test]
    fn scoped_queue_accepts_send_only_results_as_a_resource() {
        let mut queue = ScopedTaskQueue::<Cell<usize>>::new();
        queue.spawn_compute(|_| ready(Cell::new(42))).unwrap();
        wait_for_ready(&mut queue, 1);
        let mut app = App::new();
        app.insert_resource(queue).unwrap();
        let mut queue = app
            .world_mut()
            .unwrap()
            .resource_mut::<ScopedTaskQueue<Cell<usize>>>();
        assert_eq!(queue.drain_ready(1)[0].value.get(), 42);
    }
}

#[cfg(target_arch = "wasm32")]
#[test]
fn scoped_queue_accepts_browser_local_futures() {
    use std::rc::Rc;

    use nara_app::tasks::ScopedTaskQueue;

    let mut queue = ScopedTaskQueue::<usize>::new();
    let local = Rc::new(42);
    let id = queue.spawn_io(|_| async move { *local }).unwrap();
    assert!(queue.cancel(id));
}
