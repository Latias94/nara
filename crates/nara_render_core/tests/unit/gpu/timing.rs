
use super::*;

#[test]
fn late_and_duplicate_gpu_timings_do_not_replace_newer_samples() {
    let old_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let new_source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut latest = None;
    let mut publish = |source, frame_index, nanos| {
        publish_timing(
            &mut latest,
            GpuFrameTiming {
                source,
                frame_index,
                duration: Duration::from_nanos(nanos),
            },
        );
        latest.unwrap()
    };

    let first = publish(old_source, 12, 10);
    assert_eq!(publish(old_source, 11, 20), first);
    assert_eq!(publish(old_source, 12, 30), first);
    assert_eq!(publish(old_source, 13, 40).frame_index, 13);

    let restarted = publish(new_source, 1, 50);
    assert_eq!((restarted.source, restarted.frame_index), (new_source, 1));
    assert_eq!(publish(old_source, u64::MAX, 60), restarted);
}
