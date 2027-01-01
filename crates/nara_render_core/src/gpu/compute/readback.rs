use super::{ComputeBuffer, GpuContext, WgpuRenderError, check_epoch, validated_creation};
use crate::gpu::{GpuMap, GpuWorkStatus};
use std::{
    future::poll_fn,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

/// Copies and maps a native compute buffer, waiting at most `timeout` for GPU completion.
#[cfg(not(target_family = "wasm"))]
pub fn readback_compute_buffer(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, WgpuRenderError> {
    let start = std::time::Instant::now();
    pollster::block_on(readback(gpu, buffer, |submission| {
        crate::gpu::poll_gpu(
            gpu,
            Some(submission),
            timeout.saturating_sub(start.elapsed()),
        )
    }))
}

/// Copies and maps a buffer with `COPY_SRC`. The browser drives the completion callback.
/// On native, drive [`GpuContext::poll`] on the owner thread between polls of this future.
pub async fn readback_compute_buffer_async(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
) -> Result<Vec<u8>, WgpuRenderError> {
    readback(gpu, buffer, |_| Ok(())).await
}

async fn readback(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
    drive: impl FnOnce(wgpu::SubmissionIndex) -> Result<(), WgpuRenderError>,
) -> Result<Vec<u8>, WgpuRenderError> {
    check_epoch(gpu, buffer.epoch())?;
    buffer.require_usage(wgpu::BufferUsages::COPY_SRC)?;
    let staging = validated_creation(gpu, || {
        gpu.create_map_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_compute_readback"),
            size: buffer.buffer().size(),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    })
    .await?;
    let completion = Arc::new(Mutex::new(ReadbackCompletion::default()));
    let (map, submission) = {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        let mut encoder = gpu.create_command_encoder("nara_compute_readback");
        encoder.copy_buffer_to_buffer(
            buffer.buffer(),
            0,
            staging.buffer(),
            0,
            buffer.buffer().size(),
        );
        let (ticket, submission) = gpu.submit_owned(&owner, [encoder.finish()], Vec::new())?;
        let map = gpu.map_buffer_owned(&owner, &ticket, &staging, wgpu::MapMode::Read)?;
        // The map and managed proof callbacks are delivered before this notification.
        gpu.queue()
            .on_submitted_work_done(ReadbackCompletion::callback(&completion));
        (map, submission)
    };
    drive(submission)?;
    poll_fn(|context| {
        gpu.callbacks().check_live()?;
        let mut completion = completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if completion.done {
            Poll::Ready(Ok::<(), WgpuRenderError>(()))
        } else {
            completion.waker = Some(context.waker().clone());
            Poll::Pending
        }
    })
    .await?;
    gpu.collect(&gpu.owner()?)?;
    readback_bytes(gpu, staging.buffer(), map)
}

#[derive(Default)]
struct ReadbackCompletion {
    done: bool,
    waker: Option<Waker>,
}

impl ReadbackCompletion {
    fn callback(completion: &Arc<Mutex<Self>>) -> impl FnOnce() + Send + 'static {
        // WGPU can discard the callback during teardown. Both paths must wake the waiter.
        let guard = NotifyReadback(Arc::downgrade(completion));
        move || drop(guard)
    }
}

struct NotifyReadback(std::sync::Weak<Mutex<ReadbackCompletion>>);

impl Drop for NotifyReadback {
    fn drop(&mut self) {
        let Some(completion) = self.0.upgrade() else {
            return;
        };
        let waker = {
            let mut completion = completion
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            completion.done = true;
            completion.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

fn readback_bytes(
    gpu: &GpuContext,
    buffer: &wgpu::Buffer,
    map: GpuMap,
) -> Result<Vec<u8>, WgpuRenderError> {
    match map.status(gpu.epoch()) {
        GpuWorkStatus::Complete => (),
        GpuWorkStatus::Cancelled => return Err(WgpuRenderError::StaleSubmission),
        GpuWorkStatus::Pending | GpuWorkStatus::Failed => {
            return Err(WgpuRenderError::Device(
                "compute readback map did not complete".into(),
            ));
        }
    }
    let bytes = (|| {
        let mapped = buffer
            .get_mapped_range(..)
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(mapped.len())
            .map_err(|_| WgpuRenderError::Capacity("compute readback bytes"))?;
        bytes.extend_from_slice(&mapped);
        Ok(bytes)
    })();
    buffer.unmap();
    bytes
}

#[test]
fn readback_notifies_on_callback_delivery_or_drop() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Default)]
    struct Count(AtomicUsize);
    impl std::task::Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    for deliver in [false, true] {
        let count = Arc::new(Count::default());
        let completion = Arc::new(Mutex::new(ReadbackCompletion {
            done: false,
            waker: Some(count.clone().into()),
        }));
        let callback = ReadbackCompletion::callback(&completion);
        if deliver {
            callback();
        } else {
            drop(callback);
        }
        let state = completion.lock().unwrap();
        assert!(state.done && state.waker.is_none());
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
    }
}
