//! Render extraction only. Each track belongs to one entity incarnation.
use nara_core::{Quat, Vec2, Vec3};
use reelback_core::{
    CompletedTick, EntityKey, InterpOutput, InterpTransformSample, PresentationSmoother,
    SnapshotInterpolationBuffer,
};
#[derive(Clone, Copy, Debug)]
pub struct Pose3d {
    pub position: Vec3,
    pub rotation: Quat,
}
impl Pose3d {
    /// Put both anchors into the same world space before measuring correction.
    pub fn world(self, parent: Self, origin: Vec3) -> Self {
        Self {
            position: origin + parent.position + parent.rotation * self.position,
            rotation: parent.rotation * self.rotation,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Pose2d {
    pub position: Vec2,
    pub angle: f32,
}
impl Pose2d {
    pub fn world(self, parent: Self, origin: Vec2) -> Self {
        Self {
            position: origin
                + parent.position
                + Vec2::from_angle(parent.angle).rotate(self.position),
            angle: self.angle + parent.angle,
        }
    }
}
impl From<Pose2d> for Pose3d {
    fn from(p: Pose2d) -> Self {
        Self {
            position: p.position.extend(0.),
            rotation: Quat::from_rotation_z(p.angle),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualEpoch {
    pub entity: EntityKey,
    pub teleport_epoch: u32,
    pub resync_generation: u64,
}
#[derive(Clone, Copy)]
pub struct ReconcileDelta<P> {
    pub transaction: u64,
    pub epoch: VisualEpoch,
    pub old: (CompletedTick, P),
    pub corrected: (CompletedTick, P),
}
pub struct VisualSmoothing3d {
    epoch: VisualEpoch,
    last: Option<u64>,
    offset: PresentationSmoother,
    rotation: Quat,
    remote: SnapshotInterpolationBuffer,
}
impl VisualSmoothing3d {
    pub fn new(epoch: VisualEpoch) -> Self {
        Self {
            epoch,
            last: None,
            offset: Default::default(),
            rotation: Quat::IDENTITY,
            remote: SnapshotInterpolationBuffer::new(Default::default()),
        }
    }
    pub fn snap(&mut self, epoch: VisualEpoch) {
        *self = Self::new(epoch)
    }
    /// Transactions must increase even when re-patching the same tick.
    pub fn consume_reconcile_delta(&mut self, d: ReconcileDelta<Pose3d>) -> bool {
        if d.old.0 != d.corrected.0 {
            return false;
        }
        if self.epoch != d.epoch {
            self.snap(d.epoch);
            self.last = Some(d.transaction);
            return false;
        }
        if self.last.is_some_and(|i| d.transaction <= i) {
            return false;
        }
        self.last = Some(d.transaction);
        let (a, b) = (d.old.1, d.corrected.1);
        let delta = a.position - b.position;
        self.offset.on_simulation_correction(delta.to_array());
        self.rotation = if delta.length() > self.offset.teleport_snap_m {
            Quat::IDENTITY
        } else {
            (self.rotation * a.rotation * b.rotation.inverse()).normalize()
        };
        true
    }
    pub fn sample(&mut self, sim: Pose3d, velocity: Vec3, dt: f32) -> Pose3d {
        self.offset.step_visual(dt, velocity.to_array());
        let weight = 1. - (-self.offset.base_decay_rate * dt.max(0.)).exp();
        self.rotation = self.rotation.slerp(Quat::IDENTITY, weight);
        Pose3d {
            position: sim.position + Vec3::from_array(self.offset.visual_offset),
            rotation: self.rotation * sim.rotation,
        }
    }
    pub fn push_remote(&mut self, s: InterpTransformSample) -> bool {
        if s.teleport_epoch < self.epoch.teleport_epoch {
            return false;
        }
        if s.teleport_epoch != self.epoch.teleport_epoch {
            self.snap(VisualEpoch {
                teleport_epoch: s.teleport_epoch,
                ..self.epoch
            })
        }
        self.remote.push_sample(self.epoch.entity, s)
    }
    pub fn remote(&self, tick: u64, fraction: f32, dt: f32) -> Option<InterpOutput> {
        self.remote.sample_at(self.epoch.entity, tick, fraction, dt)
    }
}
pub struct VisualSmoothing2d(VisualSmoothing3d);
impl VisualSmoothing2d {
    pub fn new(epoch: VisualEpoch) -> Self {
        Self(VisualSmoothing3d::new(epoch))
    }
    pub fn snap(&mut self, epoch: VisualEpoch) {
        self.0.snap(epoch)
    }
    pub fn consume_reconcile_delta(&mut self, d: ReconcileDelta<Pose2d>) -> bool {
        self.0.consume_reconcile_delta(ReconcileDelta {
            transaction: d.transaction,
            epoch: d.epoch,
            old: (d.old.0, d.old.1.into()),
            corrected: (d.corrected.0, d.corrected.1.into()),
        })
    }
    pub fn sample(&mut self, sim: Pose2d, velocity: Vec2, dt: f32) -> Pose2d {
        let p = self.0.sample(sim.into(), velocity.extend(0.), dt);
        Pose2d {
            position: p.position.truncate(),
            angle: (p.rotation * Vec3::X).truncate().to_angle(),
        }
    }
    pub fn push_remote(&mut self, s: InterpTransformSample) -> bool {
        self.0.push_remote(s)
    }
    pub fn remote(&self, tick: u64, fraction: f32, dt: f32) -> Option<InterpOutput> {
        self.0.remote(tick, fraction, dt)
    }
}
#[test]
fn sampling_is_presentation_only() {
    let epoch = VisualEpoch {
        entity: EntityKey::try_from_raw(1, 1).unwrap(),
        teleport_epoch: 0,
        resync_generation: 0,
    };
    let run = |hz: u32| {
        let mut track = VisualSmoothing2d::new(epoch);
        let mut sim = Pose2d {
            position: Vec2::ZERO,
            angle: 3.13,
        };
        for i in 1..=60 {
            sim.position.x += 0.25;
            if i == 10 {
                let old = sim;
                sim.position.y += 1.;
                sim.angle = -3.13;
                let d = ReconcileDelta {
                    transaction: 1,
                    epoch,
                    old: (CompletedTick(i), old),
                    corrected: (CompletedTick(i), sim),
                };
                assert!(track.consume_reconcile_delta(d));
                assert!(!track.consume_reconcile_delta(d));
                assert!(track.sample(sim, Vec2::ZERO, 0.).angle > 3.1);
                assert!(track.consume_reconcile_delta(ReconcileDelta {
                    transaction: 2,
                    ..d
                }))
            }
            for _ in ((i - 1) * hz as u64 / 60)..(i * hz as u64 / 60) {
                let _ = track.sample(sim, Vec2::X, 1. / hz as f32);
            }
        }
        (sim.position, sim.angle)
    };
    for hz in [30, 60, 144] {
        assert_eq!(run(hz), run(0))
    }
}
#[test]
fn teleport_and_respawn_forget_remote_samples() {
    let epoch = VisualEpoch {
        entity: EntityKey::try_from_raw(4, 0).unwrap(),
        teleport_epoch: 0,
        resync_generation: 0,
    };
    let mut track = VisualSmoothing3d::new(epoch);
    let old = InterpTransformSample {
        tick: CompletedTick(5),
        ..Default::default()
    };
    assert!(track.push_remote(old));
    assert!(track.push_remote(InterpTransformSample {
        tick: CompletedTick(6),
        position_f64: [100.; 3],
        teleport_epoch: 1,
        ..old
    }));
    assert!(!track.push_remote(old));
    assert_eq!(track.remote(5, 0., 0.01).unwrap().position_f64, [100.; 3]);
    track.snap(VisualEpoch {
        entity: EntityKey::try_from_raw(4, 1).unwrap(),
        ..epoch
    });
    assert!(track.remote(6, 0., 0.01).is_none())
}
