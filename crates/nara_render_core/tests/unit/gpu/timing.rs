use super::*;

#[test]
fn late_and_duplicate_frames_keep_their_tickets_without_replacing_latest() {
    let old_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let new_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let epoch = GpuEpoch::next().unwrap();
    let target = RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    let mut completed = CompletedTimings::default();
    for (serial, source, frame_index, latest_serial) in [
        (1, old_source, 12, 1),
        (2, old_source, 11, 1),
        (3, old_source, 12, 1),
        (4, old_source, 13, 4),
        (5, new_source, 1, 5),
        (6, old_source, u64::MAX, 5),
    ] {
        let ticket = SubmissionTicket { epoch, serial };
        let frame = GpuFrameTiming {
            source,
            frame_index,
            duration: Duration::from_nanos(serial),
        };
        let pass = GpuPassTiming {
            target,
            id: PassId("test.pass"),
            start_offset: Some(Duration::ZERO),
            duration: Some(frame.duration),
        };
        completed.publish(
            ticket,
            CompletedTiming {
                frame,
                passes: Some(GpuPassTimings {
                    frame,
                    passes: Arc::from([pass]),
                    submitted_at: TraceInstant::now(),
                }),
            },
        );
        assert_eq!(
            completed.latest.as_ref().unwrap().frame.duration,
            Duration::from_nanos(latest_serial)
        );
    }
    for serial in 1..=6 {
        let sample = completed
            .for_submission(SubmissionTicket { epoch, serial })
            .unwrap();
        assert_eq!(sample.frame.duration, Duration::from_nanos(serial));
        assert_eq!(
            sample.passes.as_ref().unwrap().passes[0].duration,
            Some(sample.frame.duration)
        );
    }
    let other_epoch = GpuEpoch::next().unwrap();
    assert!(
        completed
            .for_submission(SubmissionTicket {
                epoch: other_epoch,
                serial: 1,
            })
            .is_none()
    );
}

#[test]
fn completed_timing_history_is_bounded_and_keeps_the_latest_frame() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let epoch = GpuEpoch::next().unwrap();
    let mut completed = CompletedTimings::default();
    let count = COMPLETED_TIMING_LIMIT as u64 + 1;
    for serial in 1..=count {
        completed.publish(
            SubmissionTicket { epoch, serial },
            CompletedTiming {
                frame: GpuFrameTiming {
                    source,
                    frame_index: count - serial,
                    duration: Duration::from_nanos(serial),
                },
                passes: None,
            },
        );
    }

    assert_eq!(completed.recent.len(), COMPLETED_TIMING_LIMIT);
    assert!(
        completed
            .for_submission(SubmissionTicket { epoch, serial: 1 })
            .is_none()
    );
    for serial in 2..=count {
        let sample = completed
            .for_submission(SubmissionTicket { epoch, serial })
            .unwrap();
        assert_eq!(sample.frame.duration, Duration::from_nanos(serial));
    }
    assert_eq!(completed.latest.unwrap().frame.frame_index, count - 1);
}
