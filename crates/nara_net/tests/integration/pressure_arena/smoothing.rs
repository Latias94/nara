use super::{fixture::*, spatial::Transform};
use nara_core::Vec3;
use nara_net::{presentation::*, reelback_core::*};
use nara_physics3d::Velocity3d;

pub fn sample(hz: u64) -> Vec<[u8; 32]> {
    let (r, ids) = runner(|_| {});
    let mut sim = Sim::new(r).unwrap();
    let e = ids[PLAYER];
    let mut epoch = VisualEpoch {
        entity: key(PLAYER),
        teleport_epoch: 1,
        resync_generation: 0,
    };
    let mut track = VisualSmoothing3d::new(epoch);
    let mut log = vec![];
    let mut samples = 0;
    let mut smoothed = false;
    for i in 0..TICKS {
        sim.step_standalone(BeforeFrame(i), &script(i)).unwrap();
        let w = world(&sim);
        let tf = w.get::<Transform>(e).unwrap();
        let v = w.get::<Velocity3d>(e).unwrap().linear;
        let pose = Pose3d {
            position: tf.translation,
            rotation: tf.rotation,
        };
        if hz > 0 {
            if i == 179 {
                epoch.teleport_epoch += 1;
            }
            let delta = ReconcileDelta {
                transaction: i + 1,
                epoch,
                old: (
                    CompletedTick(i),
                    Pose3d {
                        position: pose.position + Vec3::X * 0.1,
                        ..pose
                    },
                ),
                corrected: (CompletedTick(i), pose),
            };
            assert_eq!(track.consume_reconcile_delta(delta), i != 179);
            assert!(!track.consume_reconcile_delta(delta));
            while samples < (i + 1) * hz / 60 {
                let visual = track.sample(pose, v, 1. / hz as f32);
                samples += 1;
                if i == 179 {
                    assert_eq!(visual.position, pose.position);
                    assert_eq!(visual.rotation, pose.rotation);
                } else {
                    smoothed |= visual.position != pose.position;
                }
            }
        }
        log.push(sim.state_digest().unwrap());
    }
    assert_eq!(samples, 6 * hz);
    assert_eq!(smoothed, hz != 0);
    log
}
