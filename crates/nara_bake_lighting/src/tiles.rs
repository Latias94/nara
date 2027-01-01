use super::BakeError;
use std::{
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    thread,
    time::Duration,
};

/// Only the caller polls the potentially non-Sync project cancellation callback.
pub(super) fn run<I: ExactSizeIterator>(
    tiles: I,
    threads: usize,
    stop: &dyn Fn() -> bool,
    render: impl Fn(usize, I::Item, &dyn Fn() -> bool) -> Result<(), BakeError> + Sync,
) -> Result<(), BakeError>
where
    I::Item: Send,
{
    let count = threads.clamp(1, 32).min(tiles.len());
    if count <= 1 {
        for (id, tile) in tiles.enumerate() {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            render(id, tile, stop)?;
        }
    } else {
        if stop() {
            return Err(BakeError::Interrupted);
        }
        // The three bakers hand us disjoint mutable output ranges. Moving the range
        // out once avoids duplicating the atlas or serializing every claim on a lock.
        struct Tiles<T> {
            next: AtomicUsize,
            slots: Vec<std::cell::Cell<Option<T>>>,
        }

        // SAFETY: The only shared access to slots is claim(). Each caller gets a
        // distinct cell, transfers ownership of T, and never exposes a reference to
        // the cell. Unclaimed ranges are dropped after scoped workers have joined.
        unsafe impl<T: Send> Sync for Tiles<T> {}

        impl<T> Tiles<T> {
            fn claim(&self) -> Option<(usize, T)> {
                // Each worker stops on its first miss. The vector holds at most
                // isize::MAX nonempty Option<T> slots, so the additional 32
                // terminal claims cannot wrap. Thread spawn publishes the data;
                // only the uniqueness of each index requires atomicity.
                let id = self.next.fetch_add(1, Ordering::Relaxed);
                self.slots.get(id)?.take().map(|tile| (id, tile))
            }
        }

        let queue = Tiles {
            next: AtomicUsize::new(0),
            slots: tiles.map(|tile| std::cell::Cell::new(Some(tile))).collect(),
        };
        let cancelled = AtomicBool::new(false);
        let stopped = || cancelled.load(Ordering::Relaxed);
        thread::scope(|scope| {
            let (done, receiver) = std::sync::mpsc::channel();
            let worker = || -> Result<(), BakeError> {
                while !stopped() {
                    let Some((id, tile)) = queue.claim() else {
                        break;
                    };
                    if stopped() {
                        break;
                    }
                    render(id, tile, &stopped)?;
                }
                Ok(())
            };
            let mut handles = Vec::with_capacity(count);
            let mut failure = None;
            let cancel = &cancelled;
            for _ in 0..count {
                if stopped() {
                    break;
                }
                let done = done.clone();
                match thread::Builder::new().spawn_scoped(scope, move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(worker))
                        .unwrap_or(Err(BakeError::WorkerPanic));
                    if result.is_err() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    let _ = done.send(());
                    result
                }) {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        cancel.store(true, Ordering::Relaxed);
                        failure = Some(BakeError::WorkerSpawn(error));
                        break;
                    }
                }
            }
            drop(done);
            while !stopped() {
                match receiver.recv_timeout(Duration::from_millis(5)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    _ if stop() => cancel.store(true, Ordering::Relaxed),
                    _ => {}
                }
            }
            for handle in handles {
                if let Err(error) = handle.join().unwrap_or(Err(BakeError::WorkerPanic))
                    && !matches!(error, BakeError::Interrupted)
                {
                    failure.get_or_insert(error);
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if stopped() {
                return Err(BakeError::Interrupted);
            }
            Ok(())
        })?;
    }
    if stop() {
        return Err(BakeError::Interrupted);
    }
    Ok(())
}

#[test]
fn worker_panics_and_failures_cancel_siblings_and_are_reported() {
    for panic in [true, false] {
        let result = run(0..100, 4, &|| false, |id, _, stop| {
            if id == 0 {
                if panic {
                    panic!("injected worker failure");
                }
                return Err(BakeError::Invalid("injected".into()));
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !stop() {
                assert!(std::time::Instant::now() < deadline);
                thread::yield_now();
            }
            Err(BakeError::Interrupted)
        });
        if panic {
            assert!(matches!(result, Err(BakeError::WorkerPanic)));
        } else {
            assert!(matches!(result, Err(BakeError::Invalid(_))));
        }
    }
}

#[test]
fn cancellation_is_polled_before_and_after_tiles() {
    assert!(matches!(
        run(0..1, 1, &|| true, |_, _, _| panic!()),
        Err(BakeError::Interrupted)
    ));
    for workers in [1, 4] {
        let finished = AtomicBool::new(false);
        let result = run(
            0..4,
            workers,
            &|| finished.load(Ordering::Relaxed),
            |id, _, _| {
                if id == 3 {
                    finished.store(true, Ordering::Relaxed);
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(BakeError::Interrupted)));
    }
}

#[test]
fn scoped_claims_fill_disjoint_ranges_once_in_source_order() {
    for threads in [0, 1, 2, 8, 32] {
        let mut output = vec![0; 1027];
        run(output.chunks_mut(5), threads, &|| false, |id, tile, _| {
            for value in tile {
                assert_eq!(*value, 0);
                *value = id + 1;
            }
            Ok(())
        })
        .unwrap();
        assert!(output.iter().enumerate().all(|(i, &v)| v == i / 5 + 1));
    }
}
