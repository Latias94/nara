use super::*;

#[test]
fn releases_nested_owner_and_late_drop_resources_without_collect() {
    use std::rc::Rc;

    use browser_retirement::{defer, enter, leave};

    for _ in 0..3 {
        let resource = Rc::new(());
        enter();
        enter();
        defer(resource.clone());
        leave();
        assert_eq!(Rc::strong_count(&resource), 2);
        leave();
        assert_eq!(Rc::strong_count(&resource), 1);
        defer(resource.clone());
        assert_eq!(Rc::strong_count(&resource), 1);
    }
}

struct LeaseEnd {
    name: &'static str,
    drops: Arc<Mutex<Vec<&'static str>>>,
    signal: Option<std::sync::mpsc::Sender<()>>,
}

impl Drop for LeaseEnd {
    fn drop(&mut self) {
        lock(&self.drops).push(self.name);
        if let Some(signal) = &self.signal {
            let _ = signal.send(());
        }
    }
}

struct FakeQueue {
    hub: GpuCallbackHub,
    submitted_indices: Vec<u64>,
    poll_modes: Vec<wgpu::PollType>,
}

impl FakeQueue {
    fn new(epoch: GpuEpoch) -> Self {
        Self {
            hub: GpuCallbackHub::new(epoch),
            submitted_indices: Vec::new(),
            poll_modes: Vec::new(),
        }
    }

    fn submit(&mut self, index: u64, retained: Vec<Box<dyn Send + Sync>>) -> GpuSubmission {
        self.submitted_indices.push(index);
        self.hub
            .owner()
            .unwrap()
            .reserve_submission(retained)
            .unwrap()
    }

    fn verify(&self, submission: &GpuSubmission) {
        self.hub
            .ingress
            .enqueue(GpuEvent::Verified(submission.ticket()));
    }

    fn map(&self, submission: &GpuSubmission) -> (GpuMap, u64) {
        self.hub.owner().unwrap().reserve_map(submission).unwrap()
    }

    fn mapped(&self, epoch: GpuEpoch, map: u64, ok: bool) {
        self.hub
            .ingress
            .enqueue(GpuEvent::Mapped { epoch, map, ok });
    }

    fn collect(&self) -> Result<(), WgpuRenderError> {
        self.hub.owner()?.collect()
    }

    fn poll(&mut self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        let owner = self.hub.owner()?;
        owner.poll_once(
            || false,
            |mode| {
                self.poll_modes.push(mode);
                Ok(wgpu::PollStatus::QueueEmpty)
            },
        )
    }
}

#[test]
fn a2_submission_holes_and_wake_only_callbacks_cannot_recycle_dual_end_leases() {
    let epoch = GpuEpoch::next().unwrap();
    let mut queue = FakeQueue::new(epoch);
    let drops = Arc::new(Mutex::new(Vec::new()));
    let checkout = Arc::new(LeaseEnd {
        name: "texture returned",
        drops: drops.clone(),
        signal: None,
    });
    let end = |name| -> Box<dyn Send + Sync> {
        Box::new((
            LeaseEnd {
                name,
                drops: drops.clone(),
                signal: None,
            },
            checkout.clone(),
        ))
    };
    let producer = queue.submit(7, vec![end("producer")]);
    let consumer = queue.submit(19, vec![end("consumer")]);
    drop(checkout);
    assert_eq!(queue.submitted_indices, [7, 19]);
    assert_eq!([producer.ticket().serial, consumer.ticket().serial], [1, 2]);

    let (readback, map) = queue.map(&consumer);
    queue.hub.ingress.enqueue(GpuEvent::Wake);
    queue.mapped(epoch, map, true);
    queue.collect().unwrap();
    assert_eq!(readback.status(epoch), GpuWorkStatus::Pending);
    assert!(lock(&drops).is_empty());

    for _ in 0..2 {
        queue.verify(&consumer);
        queue.collect().unwrap();
        assert_eq!(consumer.status(), GpuWorkStatus::Pending);
    }
    queue.verify(&producer);
    queue.verify(&producer);
    queue.mapped(epoch, map, false);
    queue.collect().unwrap();
    assert_eq!(producer.status(), GpuWorkStatus::Complete);
    assert_eq!(consumer.status(), GpuWorkStatus::Complete);
    assert_eq!(readback.status(epoch), GpuWorkStatus::Complete);
    assert_eq!(*lock(&drops), ["producer", "consumer", "texture returned"]);
    assert!(!queue.hub.has_pending_work());
    queue.verify(&producer);
    queue.verify(&consumer);
    queue.mapped(epoch, map, false);
    queue.collect().unwrap();
    assert_eq!(readback.status(epoch), GpuWorkStatus::Complete);
    assert_eq!(*lock(&drops), ["producer", "consumer", "texture returned"]);
}

#[test]
fn a2_loss_wins_over_completion_and_late_maps_and_allows_a_fresh_epoch() {
    let mut lifecycle = DeviceLifecycle::default();
    let stale_request = lifecycle.begin_request().unwrap();
    assert!(lifecycle.begin_request().is_err());
    assert_eq!(lifecycle.pending_request(), Some(stale_request));
    assert!(lifecycle.cancel_request(stale_request));
    let old_epoch = lifecycle.begin_request().unwrap();
    assert!(!lifecycle.cancel_request(stale_request));
    assert!(!lifecycle.install(stale_request));
    assert!(lifecycle.install(old_epoch));

    let mut old_queue = FakeQueue::new(old_epoch);
    let drops = Arc::new(Mutex::new(Vec::new()));
    let (signal, retired) = std::sync::mpsc::channel();
    let checkout = Arc::new(LeaseEnd {
        name: "old allocation discarded",
        drops: drops.clone(),
        signal: Some(signal),
    });
    let end = |name| -> Box<dyn Send + Sync> {
        Box::new((
            LeaseEnd {
                name,
                drops: drops.clone(),
                signal: None,
            },
            checkout.clone(),
        ))
    };
    let producer = old_queue.submit(37, vec![end("producer cancelled")]);
    let consumer = old_queue.submit(51, vec![end("consumer cancelled")]);
    let weak_allocation = Arc::downgrade(&checkout);
    drop(checkout);
    let (readback, map) = old_queue.map(&consumer);
    assert_eq!(old_queue.poll().unwrap(), wgpu::PollStatus::QueueEmpty);
    assert_eq!(consumer.status(), GpuWorkStatus::Pending);
    old_queue.verify(&consumer);
    old_queue.verify(&producer);
    old_queue.mapped(old_epoch, map, true);
    old_queue.hub.ingress.device_lost();
    assert!(matches!(
        old_queue.hub.check_live(),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert!(matches!(old_queue.poll(), Err(WgpuRenderError::DeviceLost)));
    assert!(matches!(
        old_queue.poll_modes.as_slice(),
        [wgpu::PollType::Poll]
    ));
    assert!(lifecycle.lose(old_epoch));
    assert_eq!(lifecycle.state(), DeviceLifecycleState::Lost(old_epoch));
    assert!(lifecycle.retire(old_epoch));
    old_queue.hub.owner().unwrap().close();
    assert!(lifecycle.restart(old_epoch));
    assert_eq!(producer.status(), GpuWorkStatus::Cancelled);
    assert_eq!(consumer.status(), GpuWorkStatus::Cancelled);
    assert_eq!(readback.status(old_epoch), GpuWorkStatus::Cancelled);
    retired
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert!(weak_allocation.upgrade().is_none());
    assert_eq!(
        *lock(&drops),
        [
            "producer cancelled",
            "consumer cancelled",
            "old allocation discarded"
        ]
    );

    let epoch = lifecycle.begin_request().unwrap();
    assert!(epoch > old_epoch && lifecycle.install(epoch));
    assert!(!lifecycle.lose(old_epoch));
    let mut new_queue = FakeQueue::new(epoch);
    let fresh = new_queue.submit(1, Vec::new());
    let (fresh_readback, fresh_map) = new_queue.map(&fresh);
    assert_eq!((fresh.ticket().serial, fresh_map), (1, map));
    new_queue.verify(&producer);
    new_queue.mapped(old_epoch, map, true);
    old_queue.mapped(old_epoch, map, true);
    new_queue.collect().unwrap();
    assert_eq!(fresh.status(), GpuWorkStatus::Pending);
    assert_eq!(fresh_readback.status(epoch), GpuWorkStatus::Pending);
    assert_eq!(readback.status(epoch), GpuWorkStatus::Cancelled);
    new_queue.mapped(epoch, fresh_map, false);
    new_queue.verify(&fresh);
    new_queue.collect().unwrap();
    assert_eq!(fresh.status(), GpuWorkStatus::Complete);
    assert_eq!(fresh_readback.status(epoch), GpuWorkStatus::Failed);
    assert!(!new_queue.hub.has_pending_work());

    assert!(lifecycle.retire(epoch));
    lifecycle.close();
    assert!(!lifecycle.install(epoch));
    assert!(lifecycle.begin_request().is_err());
}

#[test]
fn native_device_removal_during_poll_rejects_completion_and_map_results() {
    let epoch = GpuEpoch::next().unwrap();
    let mut queue = FakeQueue::new(epoch);
    let submission = queue.submit(74, Vec::new());
    let (readback, map) = queue.map(&submission);
    let removed = std::cell::Cell::new(false);
    let owner = queue.hub.owner().unwrap();
    assert!(matches!(
        owner.poll_once(
            || removed.get(),
            |mode| {
                assert!(matches!(mode, wgpu::PollType::Poll));
                queue.verify(&submission);
                queue.mapped(epoch, map, true);
                removed.set(true);
                Ok(wgpu::PollStatus::QueueEmpty)
            }
        ),
        Err(WgpuRenderError::DeviceLost)
    ));
    assert_eq!(submission.status(), GpuWorkStatus::Cancelled);
    assert_eq!(readback.status(epoch), GpuWorkStatus::Cancelled);
    assert!(!queue.hub.has_pending_work());
}

#[test]
#[cfg(not(target_arch = "wasm32"))]
fn rejected_native_submission_settles_without_poisoning_the_next_ticket() {
    let epoch = GpuEpoch::next().unwrap();
    let mut queue = FakeQueue::new(epoch);
    let rejected = queue.submit(13, Vec::new());
    let next = queue.submit(18, Vec::new());
    let (readback, map) = queue.map(&rejected);
    queue
        .hub
        .owner()
        .unwrap()
        .reject_submission(rejected.ticket());
    queue.mapped(epoch, map, true);
    queue.verify(&next);
    queue.verify(&rejected);
    queue.collect().unwrap();
    assert_eq!(rejected.status(), GpuWorkStatus::Failed);
    assert_eq!(next.status(), GpuWorkStatus::Complete);
    assert_eq!(readback.status(epoch), GpuWorkStatus::Failed);
}

#[test]
fn callback_ingress_only_wakes_and_owner_serializes_admission_with_close() {
    let epoch = GpuEpoch::next().unwrap();
    let hub = GpuCallbackHub::new(epoch);
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    hub.set_wake_hook(Some(Arc::new({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        }
    })));
    let owner = hub.owner().unwrap();
    let work = owner.reserve_submission(Vec::new()).unwrap();
    hub.ingress.device_lost();
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    assert_eq!(work.status(), GpuWorkStatus::Pending);
    assert!(matches!(hub.owner(), Err(WgpuRenderError::GpuBoundaryBusy)));
    assert!(matches!(
        owner.reserve_submission(Vec::new()),
        Err(WgpuRenderError::DeviceLost)
    ));
    drop(owner);
    hub.owner().unwrap().close();
    assert_eq!(work.status(), GpuWorkStatus::Cancelled);
    assert!(!hub.has_pending_work());
}

#[test]
fn proof_failure_is_local_to_its_ticket() {
    let mut queue = FakeQueue::new(GpuEpoch::next().unwrap());
    let rejected = queue.submit(4, Vec::new());
    let healthy = queue.submit(8, Vec::new());
    let owner = queue.hub.owner().unwrap();
    owner.verify(healthy.ticket(), true);
    owner.verify(rejected.ticket(), false);
    assert_eq!(rejected.status(), GpuWorkStatus::Failed);
    assert_eq!(healthy.status(), GpuWorkStatus::Complete);
    owner.check_live().unwrap();
}

#[test]
fn failed_proof_retires_without_another_submission_after_queue_drains() {
    for drain_first in [false, true] {
        let epoch = GpuEpoch::next().unwrap();
        let mut queue = FakeQueue::new(epoch);
        let lease = Arc::new(());
        let weak = Arc::downgrade(&lease);
        let rejected = queue.submit(4, vec![Box::new(lease)]);
        let (readback, _) = queue.map(&rejected);
        let drain = || {
            queue
                .hub
                .ingress
                .enqueue(GpuEvent::QueueDrained(rejected.ticket()))
        };
        if drain_first {
            drain();
            queue.collect().unwrap();
            assert_eq!(rejected.status(), GpuWorkStatus::Pending);
            assert!(weak.upgrade().is_some());
        }
        queue.hub.owner().unwrap().verify(rejected.ticket(), false);
        assert_eq!(rejected.retired(), drain_first);
        if !drain_first {
            assert!(weak.upgrade().is_some());
            drain();
        }
        queue.collect().unwrap();
        assert_eq!(rejected.status(), GpuWorkStatus::Failed);
        assert_eq!(readback.status(epoch), GpuWorkStatus::Failed);
        assert!(rejected.retired());
        assert!(weak.upgrade().is_none());
        assert!(!queue.hub.has_pending_work());
    }
}

#[test]
fn replaced_wake_and_deferred_gpu_owners_drop_outside_their_locks() {
    struct ReenterOnDrop {
        inbox: std::sync::Weak<CallbackIngress>,
        checked: Arc<AtomicBool>,
    }
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            let inbox = self.inbox.upgrade().unwrap();
            assert!(inbox.inbox.try_lock().is_ok());
            assert!(inbox.retired.try_lock().is_ok());
            self.checked.store(true, Ordering::Release);
        }
    }
    let hub = GpuCallbackHub::new(GpuEpoch::next().unwrap());
    let checked = Arc::new(AtomicBool::new(false));
    let witness = || ReenterOnDrop {
        inbox: Arc::downgrade(&hub.ingress),
        checked: checked.clone(),
    };
    let wake = witness();
    hub.set_wake_hook(Some(Arc::new(move || {
        let _ = &wake;
    })));
    hub.set_wake_hook(None);
    assert!(checked.swap(false, Ordering::AcqRel));
    hub.ingress.retire_resource(Box::new(witness()));
    assert!(!checked.load(Ordering::Acquire));
    hub.owner().unwrap().collect().unwrap();
    assert!(checked.load(Ordering::Acquire));
}

#[test]
fn validation_wake_selects_only_the_targets_waiting_for_its_pipeline() {
    let hub = GpuCallbackHub::new(GpuEpoch::next().unwrap());
    let redraw = ValidationRedraw::default();
    let window = RenderTarget::Window(nara_window::WindowId::PRIMARY);
    let image = RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    redraw.insert(window);
    let waker = redraw.waker(&hub);
    redraw.insert(image);
    waker.wake_by_ref();
    assert_eq!(hub.take_redraws(), (false, HashSet::from([window, image])));
    drop(redraw);
    waker.wake();
    assert_eq!(hub.take_redraws(), (false, HashSet::new()));
}

#[test]
fn submission_gated_staging_maps_hold_ticket_until_all_maps_arrive() {
    let epoch = GpuEpoch::next().unwrap();
    let mut queue = FakeQueue::new(epoch);
    let first = queue.submit(1, Vec::new());
    let second = queue.submit(2, Vec::new());
    let (staging_a, map_a) = queue
        .hub
        .owner()
        .unwrap()
        .reserve_submission_map(&first)
        .unwrap();
    let (staging_b, map_b) = queue
        .hub
        .owner()
        .unwrap()
        .reserve_submission_map(&first)
        .unwrap();

    queue.verify(&first);
    queue.verify(&second);
    queue.collect().unwrap();
    assert_eq!(first.status(), GpuWorkStatus::Pending);
    assert_eq!(second.status(), GpuWorkStatus::Pending);
    assert_eq!(staging_a.status(epoch), GpuWorkStatus::Pending);
    assert_eq!(staging_b.status(epoch), GpuWorkStatus::Pending);

    queue.mapped(epoch, map_a, true);
    queue.collect().unwrap();
    assert_eq!(first.status(), GpuWorkStatus::Pending);
    assert_eq!(second.status(), GpuWorkStatus::Pending);

    // Duplicate arrival for map_a must not double-decrement pending_maps.
    queue.mapped(epoch, map_a, true);
    queue.collect().unwrap();
    assert_eq!(first.status(), GpuWorkStatus::Pending);

    queue.mapped(epoch, map_b, true);
    queue.collect().unwrap();
    assert_eq!(first.status(), GpuWorkStatus::Complete);
    assert_eq!(second.status(), GpuWorkStatus::Complete);
    assert_eq!(staging_a.status(epoch), GpuWorkStatus::Complete);
    assert_eq!(staging_b.status(epoch), GpuWorkStatus::Complete);
    assert!(!queue.hub.has_pending_work());
}

#[test]
fn failed_staging_map_unblocks_verified_submission_and_failed_proof_unblocks_pending_maps() {
    let epoch = GpuEpoch::next().unwrap();
    let mut queue = FakeQueue::new(epoch);
    let ok_frame = queue.submit(1, Vec::new());
    let (bad_staging, bad_map) = queue
        .hub
        .owner()
        .unwrap()
        .reserve_submission_map(&ok_frame)
        .unwrap();
    queue.verify(&ok_frame);
    queue.mapped(epoch, bad_map, false);
    queue.collect().unwrap();
    assert_eq!(ok_frame.status(), GpuWorkStatus::Complete);
    assert_eq!(bad_staging.status(epoch), GpuWorkStatus::Failed);
    assert!(!queue.hub.has_pending_work());

    let lease = Arc::new(());
    let weak = Arc::downgrade(&lease);
    let failed_frame = queue.submit(2, vec![Box::new(lease)]);
    let (dropped_staging, _) = queue
        .hub
        .owner()
        .unwrap()
        .reserve_submission_map(&failed_frame)
        .unwrap();
    queue
        .hub
        .owner()
        .unwrap()
        .verify(failed_frame.ticket(), false);
    queue
        .hub
        .ingress
        .enqueue(GpuEvent::QueueDrained(failed_frame.ticket()));
    queue.collect().unwrap();
    assert_eq!(failed_frame.status(), GpuWorkStatus::Failed);
    assert_eq!(dropped_staging.status(epoch), GpuWorkStatus::Failed);
    assert!(weak.upgrade().is_none());
    assert!(!queue.hub.has_pending_work());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn retirement_worker_reuses_its_thread_after_a_panicking_drop() {
    use std::{sync::mpsc, thread, time::Duration};

    struct Probe(mpsc::Sender<thread::ThreadId>, bool);

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.send(thread::current().id()).unwrap();
            assert!(!self.1, "retired destructor panicked");
        }
    }

    let (send, receive) = mpsc::channel();
    retire_on_worker(Probe(send.clone(), true));
    retire_on_worker(Probe(send, false));
    let first = receive.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(first, thread::current().id());
    assert_eq!(first, receive.recv_timeout(Duration::from_secs(5)).unwrap());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "gpu-resource-stats")]
fn native_work_stats_charge_intentional_descriptor_creation() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let device = gpu.device();
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl("@compute @workgroup_size(1) fn main() {}".into()),
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[],
    });
    let mut work = WgpuNativeWorkStats::default();
    let scope = FrameWorkScope::begin(device);
    let _pipeline =
        crate::gpu::compute_pipeline(device, &shader, &layout, "main", gpu.pipeline_cache());
    let _group = crate::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[],
        },
    );
    scope.collect(&mut work);
    assert_eq!(
        (work.created_pipeline_calls, work.total_bind_group_calls()),
        (1, 1)
    );
}

#[test]
fn surface_image_lease_blocks_reconfigure_while_allowing_verified_submissions() {
    let epoch = GpuEpoch::next().unwrap();
    let hub = GpuCallbackHub::new(epoch);
    let image = {
        let owner = hub.owner().unwrap();
        assert!(matches!(hub.owner(), Err(WgpuRenderError::GpuBoundaryBusy)));
        owner.track_surface_image()
    };
    {
        let owner = hub.owner().unwrap();
        assert!(matches!(
            owner.require_no_surface_images(),
            Err(WgpuRenderError::GpuBoundaryBusy)
        ));
        let ticket = owner.reserve_submission(Vec::new()).unwrap();
        hub.ingress.enqueue(GpuEvent::Verified(ticket.ticket()));
        owner.collect().unwrap();
        assert_eq!(ticket.status(), GpuWorkStatus::Complete);
    }
    drop(image);
    hub.owner().unwrap().require_no_surface_images().unwrap();
}

#[test]
fn completion_is_recorded_at_callback_and_qualified_only_after_settlement() {
    use std::time::Duration;
    let hub = GpuCallbackHub::new(GpuEpoch::next().unwrap());
    let owner = hub.owner().unwrap();
    let submission = owner.reserve_submission(Vec::new()).unwrap();
    let duration = Duration::from_millis(4);
    submission.clock.elapsed.set(duration).unwrap();
    assert_eq!(submission.completion_latency(), None);
    owner.verify_for_test(submission.ticket(), true);
    assert_eq!(submission.completion_latency(), Some(duration));
    let stale = owner.reserve_submission(Vec::new()).unwrap();
    let queued = owner.reserve_submission(Vec::new()).unwrap();
    queued.clock.elapsed.set(duration).unwrap();
    stale.clock.observe(Duration::from_millis(40));
    stale.mark_completed();
    owner.verify_for_test(stale.ticket(), true);
    assert_eq!(stale.completion_latency(), None);
    owner.verify_for_test(queued.ticket(), true);
    assert_eq!(queued.status(), GpuWorkStatus::Complete);
    assert_eq!(queued.completion_latency(), None);
    let failed = owner.reserve_submission(Vec::new()).unwrap();
    failed.mark_completed();
    owner.verify_for_test(failed.ticket(), false);
    assert_eq!(failed.completion_latency(), None);
}
