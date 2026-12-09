use nara_core::Vec2;
use nara_render_3d::{MotionVectors3d, TemporalJitter3d, halton_2_3};

#[test]
fn halton_samples_are_centered_bounded_and_cyclic() {
    assert_eq!(halton_2_3(0, 8), Vec2::new(0.0, 1.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(1, 8), Vec2::new(-0.25, 2.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(2, 8), Vec2::new(0.25, 1.0 / 9.0 - 0.5));
    for count in 1..=16 {
        let cycle: Vec<_> = (0..count).map(|index| halton_2_3(index, count)).collect();
        for (index, &sample) in cycle.iter().enumerate() {
            assert!(sample.abs().max_element() <= 0.5);
            assert!(!cycle[..index].contains(&sample));
            assert_eq!(sample, halton_2_3(index as u32 + count, count));
        }
    }
    assert_eq!(halton_2_3(u32::MAX, 0), halton_2_3(0, 1));
    assert_eq!(halton_2_3(u32::MAX, u32::MAX), halton_2_3(15, 16));
    assert_eq!(TemporalJitter3d::default().sample_count, 8);
    assert_eq!(TemporalJitter3d::default().scale, 1.0);
    assert!(!MotionVectors3d::default().enabled);
}

#[cfg(not(target_family = "wasm"))]
#[path = "motion_vectors/vulkan.rs"]
mod vulkan;
