use super::*;
use JobLane::*;
use std::sync::mpsc;

#[test]
fn coalescing_never_overlaps_and_preserves_latest_and_progress() {
    let scheduler = EditorJobScheduler::new().unwrap();
    let (started, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    scheduler
        .submitter()
        .submit_coalesced(IoBounded, "scene", "first", move |job| {
            job.set_progress(0.5);
            started.send(()).unwrap();
            wait.recv().unwrap();
            0
        });
    ready.recv().unwrap();
    for i in 1..=100 {
        scheduler
            .submitter()
            .submit_coalesced(IoBounded, "scene", "snapshot", move |_| i);
    }
    let status = scheduler.progress_snapshot();
    release.send(()).unwrap();
    assert_eq!((status.active_count, status.queued_count), (1, 1));
    assert_eq!(status.items[0].progress, 0.5);
    scheduler.wait_for_lane(IoBounded);
    assert_eq!(
        scheduler
            .poll_completions()
            .into_iter()
            .map(|c| c.result.unwrap())
            .collect::<Vec<_>>(),
        [0, 100]
    );
}

#[test]
fn fifo_jobs_separate_coalescing_intervals() {
    let scheduler = EditorJobScheduler::new().unwrap();
    let (release, wait) = mpsc::channel();
    scheduler
        .submitter()
        .submit(IoBounded, Some("s".into()), "gate", move |_| {
            wait.recv().unwrap();
            0
        });
    scheduler
        .submitter()
        .submit_coalesced(IoBounded, "s", "before", |_| 1);
    scheduler
        .submitter()
        .submit(IoBounded, Some("s".into()), "fifo", |_| 2);
    scheduler
        .submitter()
        .submit_coalesced(IoBounded, "s", "old", |_| 3);
    scheduler
        .submitter()
        .submit_coalesced(IoBounded, "s", "new", |_| 4);
    release.send(()).unwrap();
    scheduler.wait_for_lane(IoBounded);
    assert_eq!(
        scheduler
            .poll_completions()
            .into_iter()
            .map(|c| c.result.unwrap())
            .collect::<Vec<_>>(),
        [0, 1, 2, 4]
    );
}

#[test]
fn stale_submitter_cannot_enqueue_in_a_new_project() {
    let scheduler = EditorJobScheduler::new().unwrap();
    let old = scheduler.submitter();
    scheduler.advance_project_generation();
    let rejected = old.clone().submit(IoBounded, None, "stale", |_| 1);
    assert!(rejected.cancelled());
    assert_eq!(rejected.project_generation, 0);
    scheduler.wait_for_lane(IoBounded);
    assert!(scheduler.poll_completions().is_empty());
}

#[test]
fn generation_discards_ready_running_and_queued_work_and_cancel_fences_delivery() {
    let scheduler = EditorJobScheduler::new().unwrap();
    scheduler
        .submitter()
        .submit(BackgroundCompute, None, "ready", |_| 1);
    scheduler.wait_for_lane(BackgroundCompute);
    let (started, ready) = mpsc::channel();
    let wait = Arc::new(std::sync::Barrier::new(3));
    let mut running = Vec::new();
    for key in ["import", "autosave"] {
        let notify = started.clone();
        let wait = wait.clone();
        running.push(
            scheduler
                .submitter()
                .submit(IoBounded, Some(key.into()), key, move |_| {
                    notify.send(()).unwrap();
                    wait.wait();
                    2
                }),
        );
    }
    ready.recv().unwrap();
    ready.recv().unwrap();
    let queued = scheduler
        .submitter()
        .submit(IoBounded, None, "queued", |_| 3);
    let generation = scheduler.advance_project_generation();
    wait.wait();
    assert!(queued.cancelled());
    assert!(running.iter().all(JobContext::cancelled));
    let cancel = scheduler
        .submitter()
        .submit(BackgroundCompute, None, "cancel", |_| 4);
    scheduler.cancel(cancel.request_id);
    let new = scheduler
        .submitter()
        .submit(IoBounded, None, "current", |_| 5);
    scheduler.wait_for_lane(IoBounded);
    scheduler.wait_for_lane(BackgroundCompute);
    let mut results = scheduler.poll_completions();
    assert_eq!(results.len(), 1);
    let result = results.pop().unwrap();
    assert_eq!(
        (result.project_generation, result.request_id),
        (generation, new.request_id)
    );
    assert_eq!(result.result.unwrap(), 5);
}

#[test]
fn shutdown_cancels_and_joins_the_exclusive_worker() {
    verify_shutdown(drop);
}

#[test]
fn dropping_retirement_barrier_still_joins_workers() {
    verify_shutdown(|mut scheduler| drop(scheduler.retire()));
}

fn verify_shutdown(shutdown: impl FnOnce(EditorJobScheduler<()>)) {
    let scheduler = EditorJobScheduler::new().unwrap();
    let (tx, rx) = mpsc::channel();
    scheduler
        .submitter()
        .submit(ExclusiveProcess, None, "play", move |job| {
            tx.send("started").unwrap();
            while !job.cancelled() {
                thread::yield_now();
            }
            tx.send("stopped").unwrap();
        });
    assert_eq!(rx.recv().unwrap(), "started");
    let queued = scheduler
        .submitter()
        .submit(ExclusiveProcess, None, "cook", |_| {
            panic!("must stay queued")
        });
    shutdown(scheduler);
    assert_eq!(rx.try_recv().unwrap(), "stopped");
    assert!(queued.cancelled());
}
