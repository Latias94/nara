use super::*;
use nara_asset::image::{ImageColorSpace, ImageFlags, ImageFormat};

fn hash(tag: u8) -> ImageContentHash {
    ImageContentHash::for_streamable(
        ImageExtent::new(8, 8),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        4,
        [tag; 32],
        &[tag],
    )
}
fn array_key(tag: u8) -> array::ImageArrayKey {
    array::ImageArrayKey {
        first_layer: hash(tag),
        digest: [tag; 32],
    }
}
fn targets() -> [MigrationTarget; 2] {
    [
        MigrationTarget::Image(hash(1)),
        MigrationTarget::Array(array_key(2)),
    ]
}
fn policy() -> FramePolicy {
    FramePolicy {
        config: MipStreamingConfig {
            max_mip_transitions_per_frame: 1,
            demote_grace_frames: 2,
            ..MipStreamingConfig::minimal_test()
        },
        pressure: MemoryPressureLevel::Nominal,
        frame: 1,
    }
}
fn cost(mip: u32) -> (u32, u64) {
    (mip, 64 >> (mip * 2))
}
fn resident(target: MigrationTarget, mip: u32) -> Residency {
    Residency {
        target,
        mip,
        bytes: cost(mip).1,
        tail: 3,
    }
}

#[test]
fn one_transition_favors_either_pin_then_priority_across_types() {
    let mut planner = Planner::default();
    for winner in targets() {
        for pinned in [true, false] {
            planner.begin(32, 128);
            for target in targets() {
                let demand = if target == winner && pinned {
                    ImageMipDemand::pinned(hash(1))
                } else {
                    ImageMipDemand::new(
                        hash(1),
                        0,
                        if target == winner || pinned {
                            u32::MAX
                        } else {
                            1
                        },
                    )
                };
                planner.consider(
                    policy(),
                    resident(target, 1),
                    &mut DemandHistory::default(),
                    Some(demand),
                    |m| Some(cost(m)),
                );
            }
            planner.finish(|_, m| Some(cost(m)));
            let admitted =
                &planner.candidates[..policy().config.max_mip_transitions_per_frame as usize];
            assert!(admitted.len() == 1 && admitted[0].target == winner);
        }
    }
}

#[test]
fn equal_priority_order_is_canonical_for_both_phases() {
    let mut planner = Planner::default();
    let mut sorted = [
        targets()[0],
        targets()[1],
        MigrationTarget::Image(hash(2)),
        MigrationTarget::Array(array_key(1)),
    ];
    sorted.sort_unstable_by_key(|t| t.sort_key());
    for pressure in [MemoryPressureLevel::Nominal, MemoryPressureLevel::Critical] {
        for reverse in [false, true] {
            let mut input = sorted;
            if reverse {
                input.reverse();
            }
            let map: HashMap<_, _> = input.into_iter().enumerate().collect();
            planner.begin(64, 256);
            for &target in map.values() {
                planner.consider(
                    FramePolicy {
                        pressure,
                        ..policy()
                    },
                    resident(target, 1),
                    &mut DemandHistory::default(),
                    Some(ImageMipDemand::new(hash(1), 0, 5)),
                    |m| Some(cost(m)),
                );
            }
            planner.finish(|_, m| Some(cost(m)));
            assert!(planner.candidates.iter().map(|c| c.target).eq(sorted));
        }
    }
}

#[test]
fn coarse_demand_requires_consecutive_frames_outside_quarter_band() {
    for target in targets() {
        let mut history = DemandHistory::default();
        let mut planner = Planner::default();
        for (quarter, expected) in [
            (Some(6), 0),
            (None, 0),
            (Some(6), 0),
            (Some(5), 0),
            (Some(6), 0),
            (Some(6), 1),
        ] {
            planner.begin(64, 128);
            planner.consider(
                policy(),
                resident(target, 0),
                &mut history,
                quarter.map(|q| ImageMipDemand::from_quarter_mips(hash(1), q, 1)),
                |m| Some(cost(m)),
            );
            planner.finish(|_, m| Some(cost(m)));
            assert_eq!(planner.candidates.len(), expected);
        }
    }
}

#[test]
fn critical_and_forced_budget_bypass_grace_but_preserve_pins() {
    for target in targets() {
        for forced in [false, true] {
            let mut planner = Planner::default();
            planner.begin(64, if forced { 16 } else { 128 });
            let mut frame = policy();
            if !forced {
                frame.pressure = MemoryPressureLevel::Critical;
            }
            planner.consider(
                frame,
                resident(target, 0),
                &mut DemandHistory::default(),
                Some(ImageMipDemand::new(hash(1), 2, 1)),
                |m| Some(cost(m)),
            );
            planner.consider(
                frame,
                resident(MigrationTarget::Image(hash(3)), 0),
                &mut DemandHistory::default(),
                Some(ImageMipDemand::pinned(hash(3))),
                |m| Some(cost(m)),
            );
            planner.finish(|_, m| Some(cost(m)));
            assert_eq!(planner.candidates.len(), 1);
            assert_eq!(planner.candidates[0].forced_budget, forced);
            assert_eq!(planner.candidates[0].target_mip, if forced { 1 } else { 3 });
        }
    }
}

#[test]
fn weighted_victims_replace_promotions_and_deepen_demotions_once() {
    let mut planner = Planner::default();
    for excess in 1..=150 {
        planner.begin(160, 160 - excess);
        for i in (0..10).rev() {
            let target = if i % 2 == 0 {
                MigrationTarget::Image(hash(i))
            } else {
                MigrationTarget::Array(array_key(i))
            };
            planner.consider(
                policy(),
                resident(target, 1),
                &mut DemandHistory::default(),
                Some(ImageMipDemand::new(hash(i), 0, i.into())),
                |m| Some(cost(m)),
            );
        }
        planner.finish(|_, m| Some(cost(m)));
        assert_eq!(planner.candidates.len(), 10);
        let count = excess.div_ceil(15) as usize;
        for (index, c) in planner.candidates.iter().take(count).enumerate() {
            assert!(c.forced_budget);
            assert_eq!(c.priority, index as u32);
            assert_eq!(
                c.target_mip,
                if excess - index as u64 * 15 <= 12 {
                    2
                } else {
                    3
                }
            );
        }
        assert!(
            planner.candidates[count..]
                .iter()
                .all(MigrationCandidate::promotion)
        );
    }
    planner.begin(64, 1);
    planner.consider(
        policy(),
        resident(targets()[1], 0),
        &mut DemandHistory {
            coarse_demand_frames: 1,
            ..Default::default()
        },
        Some(ImageMipDemand::new(hash(2), 2, 2)),
        |m| Some(cost(m)),
    );
    planner.finish(|_, m| Some(cost(m)));
    assert_eq!(planner.candidates.len(), 1);
    assert!(planner.candidates[0].forced_budget);
    assert_eq!(planner.candidates[0].target_mip, 3);
}

#[test]
fn warmed_planner_reuses_demand_and_candidate_storage() {
    let mut state = MipStreamingState::default();
    let mut previous = None;
    for frame in 0..48 {
        let pressure = frame % 3 == 0;
        state.planner.begin(128, if pressure { 2 } else { 256 });
        if frame % 3 != 1 {
            state
                .demands
                .insert(hash(1), ImageMipDemand::new(hash(1), 0, 1));
            state
                .array_demands
                .insert(array_key(2), ImageMipDemand::new(hash(2), 0, 2));
        }
        for target in targets() {
            let demand = match target {
                MigrationTarget::Image(h) => state.demands.get(&h),
                MigrationTarget::Array(k) => state.array_demands.get(&k),
            };
            state.planner.consider(
                policy(),
                resident(target, 0),
                &mut DemandHistory::default(),
                demand.copied(),
                |m| Some(cost(m)),
            );
        }
        state.planner.finish(|_, m| Some(cost(m)));
        state.clear_demands();
        let p = &state.planner;
        assert_eq!(p.candidates.len(), if pressure { 2 } else { 0 });
        let storage = (
            state.demands.capacity(),
            state.array_demands.capacity(),
            p.candidates.capacity(),
            p.candidates.as_ptr(),
            p.victims.capacity(),
            p.victims.as_ptr(),
        );
        if let Some(old) = previous {
            assert_eq!(old, storage);
        }
        previous = Some(storage);
    }
}

#[test]
fn demand_beyond_tail_crosses_the_last_hysteresis_band() {
    for target in targets() {
        let mut history = DemandHistory::default();
        let mut planner = Planner::default();
        for count in [0, 1] {
            planner.begin(4, 128);
            planner.consider(
                policy(),
                resident(target, 2),
                &mut history,
                Some(ImageMipDemand::new(hash(1), 5, 1)),
                |m| Some(cost(m)),
            );
            planner.finish(|_, m| Some(cost(m)));
            assert_eq!(planner.candidates.len(), count);
        }
        assert_eq!(planner.candidates[0].target_mip, 3);
    }
}

#[test]
fn pressure_bias_releases_resident_bytes_and_recovers_at_constant_demand() {
    use MemoryPressureLevel::*;
    for target in targets() {
        let mut planner = Planner::default();
        let mut history = DemandHistory::default();
        let mut mip = 0;
        for (pressure, bytes) in [
            (Nominal, 64),
            (Elevated, 16),
            (Critical, 1),
            (Nominal, 64),
            (Nominal, 64),
        ] {
            planner.begin(cost(mip).1, 128);
            planner.consider(
                FramePolicy {
                    pressure,
                    ..policy()
                },
                resident(target, mip),
                &mut history,
                Some(ImageMipDemand::new(hash(1), 0, 1)),
                |m| Some(cost(m)),
            );
            planner.finish(|_, m| Some(cost(m)));
            assert_eq!(planner.candidates.len(), usize::from(bytes != cost(mip).1));
            if let Some(candidate) = planner.candidates.first() {
                mip = candidate.target_mip;
            }
            assert_eq!(cost(mip).1, bytes);
        }
    }
}

#[test]
fn sustained_elevated_pressure_keeps_the_biased_quarter_band() {
    let mut history = DemandHistory::default();
    let frame = FramePolicy {
        pressure: MemoryPressureLevel::Elevated,
        ..policy()
    };
    let demand = |q| Some(ImageMipDemand::from_quarter_mips(hash(1), q, 1));
    assert_eq!(frame.requested_mip(&mut history, demand(3), 0, 3), 1);
    for q in [4, 3].into_iter().cycle().take(30) {
        assert_eq!(frame.requested_mip(&mut history, demand(q), 1, 3), 1);
    }
    assert_eq!(frame.requested_mip(&mut history, demand(6), 1, 3), 1);
    assert_eq!(frame.requested_mip(&mut history, demand(6), 1, 3), 2);
}
