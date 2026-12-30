use super::*;
struct Probe(Box<dyn Fn() + Send + Sync>);
impl Drop for Probe {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[test]
fn callbacks_pending_tasks_and_results_reenter_unlocked_queue() {
    // No workers race the probe for the mutex during this test.
    let scheduler = EditorJobScheduler::<Probe>::with_lanes([]).unwrap();
    let probe = || {
        let submitter = scheduler.submitter();
        Probe(Box::new(move || {
            assert!(submitter.queue.state.try_lock().is_ok());
            submitter.submit(JobLane::IoBounded, None, "reentrant", |_| unreachable!());
        }))
    };
    let callback = probe();
    scheduler.set_wake(Some(Arc::new(move || {
        let _ = &callback;
    })));
    scheduler.set_wake(None);
    let submitter = scheduler.submitter();
    let mut ids = Vec::new();
    for _ in 0..2 {
        let captured = probe();
        ids.push(
            submitter
                .submit_coalesced(JobLane::IoBounded, "same", "test", move |_| captured)
                .request_id,
        );
    }
    scheduler.cancel(ids[1]);
    let ctx = submitter.submit(JobLane::IoBounded, None, "test", |_| unreachable!());
    let result = probe();
    scheduler.queue.lock().ready.push((ctx, Ok(result)));
    scheduler.advance_project_generation();
}

#[test]
fn poisoned_shutdown_revokes_cloned_submitter() {
    let scheduler = EditorJobScheduler::<()>::new().unwrap();
    let handle = scheduler.submitter().clone();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = handle.queue.state.lock().unwrap();
        panic!("poison");
    }));
    drop(scheduler);
    assert!(
        handle
            .submit(JobLane::IoBounded, None, "late", |_| unreachable!())
            .cancelled()
    );
}

#[test]
fn cancelled_capture_and_result_panicking_on_drop_preserve_lane_and_scope() {
    struct PanicOnDrop(bool);
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            if self.0 {
                panic!("capture drop panicked");
            }
        }
    }

    let scheduler =
        EditorJobScheduler::<PanicOnDrop>::with_lanes([JobLane::ExclusiveProcess]).unwrap();
    let submitter = scheduler.submitter();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

    // 1. Block the single lane worker so the next task is dequeued already cancelled.
    submitter.submit(
        JobLane::ExclusiveProcess,
        Some("scope".into()),
        "blocker",
        move |_| {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
            PanicOnDrop(false)
        },
    );
    started_rx.recv().unwrap();

    let captured = PanicOnDrop(true);
    let doomed = submitter.submit(
        JobLane::ExclusiveProcess,
        Some("scope".into()),
        "cancelled-capture",
        move |_| {
            let _keep = captured;
            PanicOnDrop(false)
        },
    );
    // Flip the cancellation flag directly (leaving the task queued until the blocker releases)
    // so Queue::run hits the cancelled-before-run branch and drops `task.work`.
    doomed.cancellation.store(true, Ordering::Release);

    // 2. Also test a task whose result value panics on drop when cancelled mid-execution.
    submitter.submit(
        JobLane::ExclusiveProcess,
        Some("scope".into()),
        "cancelled-result",
        move |ctx| {
            ctx.cancellation.store(true, Ordering::Release);
            PanicOnDrop(true)
        },
    );

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    submitter.submit(
        JobLane::ExclusiveProcess,
        Some("scope".into()),
        "survivor",
        move |_| {
            done_tx.send(()).unwrap();
            PanicOnDrop(false)
        },
    );

    drop(release_tx);
    done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("lane worker must survive panic-on-drop captures and results");
    scheduler.wait_for_lane(JobLane::ExclusiveProcess);
}

#[test]
fn worker_dropping_retirement_can_still_release_its_sibling() {
    use std::{sync::mpsc, time::Duration};
    let lane = JobLane::IoBounded;
    let mut scheduler = EditorJobScheduler::with_lanes([lane, lane]).unwrap();
    let submitter = scheduler.submitter();
    let (started, ready) = mpsc::channel();
    let (send_guard, guard) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let sibling = started.clone();
    submitter.submit(lane, None, "wait for peer", move |_| {
        sibling.send(()).unwrap();
        done.send(wait.recv_timeout(Duration::from_secs(5)))
            .unwrap();
    });
    submitter.submit(lane, None, "drop barrier", move |_| {
        started.send(()).unwrap();
        drop(guard.recv().unwrap());
        let _ = release.send(());
    });
    for _ in 0..2 {
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    send_guard.send(scheduler.retire()).unwrap();
    result
        .recv_timeout(Duration::from_secs(6))
        .unwrap()
        .unwrap();
}
