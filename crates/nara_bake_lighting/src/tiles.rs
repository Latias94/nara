use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use super::BakeError;

/// Only the caller polls the potentially non-Sync project cancellation callback.
pub(super) fn run<I: ExactSizeIterator + Send>(
    tiles: I,
    threads: usize,
    stop: &dyn Fn() -> bool,
    render: impl Fn(usize, I::Item, &dyn Fn() -> bool) -> Result<(), BakeError> + Sync,
) -> Result<(), BakeError> {
    let count = threads.clamp(1, 32).min(tiles.len());
    if count <= 1 {
        for (id, tile) in tiles.enumerate() {
            render(id, tile, stop)?;
        }
        return Ok(());
    }
    let queue = Mutex::new(tiles.enumerate());
    let cancelled = AtomicBool::new(stop());
    let stopped = || cancelled.load(Ordering::Relaxed);
    thread::scope(|scope| {
        let (done, receiver) = std::sync::mpsc::channel();
        let worker = || -> Result<(), BakeError> {
            while !stopped() {
                let Some((id, tile)) = queue.lock().unwrap().next() else {
                    break;
                };
                render(id, tile, &stopped)?;
            }
            Ok(())
        };
        for _ in 0..count {
            let done = done.clone();

            scope.spawn(move || {
                let _ = done.send(worker());
            });
        }
        drop(done);
        loop {
            match receiver.recv_timeout(Duration::from_millis(5)) {
                Ok(result) => result?,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if stop() => {
                    cancelled.store(true, Ordering::Relaxed)
                }
                Err(_) => {}
            }
        }
        if stopped() {
            Err(BakeError::Interrupted)
        } else {
            Ok(())
        }
    })
}
