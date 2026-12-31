//! Render extraction only. Each track belongs to one entity incarnation.
use nara_core::{Quat, Vec2, Vec3};
use reelback_core::{
    CompletedTick, EntityInterpTrack, EntityKey, InterpConfig, InterpOutput, InterpTransformSample,
    PresentationSmoother, RenderTime,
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
    remote: EntityInterpTrack,
    config: InterpConfig,
    extrapolation_ticks: f32,
}
impl VisualSmoothing3d {
    pub fn new(epoch: VisualEpoch) -> Self {
        Self::build(epoch, InterpConfig::default(), 8.)
    }
    fn build(epoch: VisualEpoch, config: InterpConfig, extrapolation_ticks: f32) -> Self {
        Self {
            epoch,
            last: None,
            offset: Default::default(),
            remote: EntityInterpTrack::new(config.ring_capacity),
            config,
            extrapolation_ticks,
        }
    }
    /// Reelback applies the interpolation delay once. The fractional ceiling
    /// can tighten its integer extrapolation limit for sensitive tracks.
    pub fn with_remote_config(
        epoch: VisualEpoch,
        config: InterpConfig,
        extrapolation_ticks: f32,
    ) -> Result<Self, crate::NetError> {
        if !(0.0..=8.0).contains(&extrapolation_ticks) || config.ring_capacity < 2 {
            return Err(crate::NetError::InvalidConfig(
                "invalid interpolation window",
            ));
        }
        Ok(Self::build(epoch, config, extrapolation_ticks))
    }
    pub fn snap(&mut self, epoch: VisualEpoch) {
        *self = Self::build(epoch, self.config, self.extrapolation_ticks);
    }
    /// Transactions must increase even when re-patching the same tick.
    pub fn consume_reconcile_delta(&mut self, d: ReconcileDelta<Pose3d>) -> bool {
        let (a, b) = (d.old.1, d.corrected.1);
        if [a, b].iter().any(|p| {
            !p.position.is_finite()
                || !p.rotation.length_squared().is_finite()
                || p.rotation.length_squared() <= f32::MIN_POSITIVE
        }) {
            return false;
        }
        if d.old.0 != d.corrected.0
            || d.epoch.entity.network_id != self.epoch.entity.network_id
            || d.epoch.resync_generation < self.epoch.resync_generation
            || (d.epoch.resync_generation == self.epoch.resync_generation
                && (d.epoch.entity.spawn_incarnation < self.epoch.entity.spawn_incarnation
                    || (d.epoch.entity == self.epoch.entity
                        && d.epoch.teleport_epoch < self.epoch.teleport_epoch)))
        {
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
        let rendered =
            a.position.as_dvec3() + Vec3::from_array(self.offset.visual_offset).as_dvec3();
        let jump = (rendered - b.position.as_dvec3()).as_vec3();
        if jump.length_squared() > self.offset.teleport_snap_m.powi(2) {
            self.offset.visual_offset = [0.; 3];
            self.offset.visual_rot_offset = Quat::IDENTITY.to_array();
            return true;
        }
        self.offset.on_post_replay_jump(
            a.position.as_dvec3().to_array(),
            a.rotation.to_array(),
            b.position.as_dvec3().to_array(),
            b.rotation.to_array(),
        );
        true
    }
    pub fn sample(&mut self, sim: Pose3d, velocity: Vec3, dt: f32) -> Pose3d {
        self.offset.step_visual(dt, velocity.to_array());
        // Preserve the exact simulation pose on a snap, including its quaternion bits.
        if self.offset.visual_offset == [0.; 3]
            && self.offset.visual_rot_offset == Quat::IDENTITY.to_array()
        {
            return sim;
        }
        let (position, rotation) = self
            .offset
            .apply_to_pose(sim.position.as_dvec3().to_array(), sim.rotation.to_array());
        Pose3d {
            position: Vec3::from_array(position.map(|v| v as f32)),
            rotation: Quat::from_array(rotation),
        }
    }
    pub fn push_remote(&mut self, s: InterpTransformSample) -> bool {
        if s.teleport_epoch < self.epoch.teleport_epoch {
            return false;
        }
        if s.teleport_epoch != self.epoch.teleport_epoch {
            let mut candidate = EntityInterpTrack::new(self.config.ring_capacity);
            if !candidate.push(s) {
                return false;
            }
            self.epoch.teleport_epoch = s.teleport_epoch;
            self.offset = Default::default();
            self.remote = candidate;
            return true;
        }
        self.remote.push(s)
    }
    pub fn remote(&self, tick: u64, fraction: f32, dt: f32) -> Option<InterpOutput> {
        if !fraction.is_finite() {
            return None;
        }
        let ceiling = self
            .remote
            .latest_tick()?
            .get()
            .saturating_add(u64::from(self.config.interpolation_delay_ticks))
            .saturating_add(self.extrapolation_ticks as u64);
        let fraction = match tick.cmp(&ceiling) {
            std::cmp::Ordering::Less => fraction,
            std::cmp::Ordering::Equal => fraction.min(self.extrapolation_ticks.fract()),
            std::cmp::Ordering::Greater => self.extrapolation_ticks.fract(),
        };
        self.remote.sample(
            RenderTime {
                whole: CompletedTick(tick.min(ceiling)),
                fraction,
            },
            dt,
            &self.config,
        )
    }
}
pub struct VisualSmoothing2d(VisualSmoothing3d);
impl VisualSmoothing2d {
    pub fn new(epoch: VisualEpoch) -> Self {
        Self(VisualSmoothing3d::new(epoch))
    }
    pub fn with_remote_config(
        epoch: VisualEpoch,
        config: InterpConfig,
        extrapolation_ticks: f32,
    ) -> Result<Self, crate::NetError> {
        VisualSmoothing3d::with_remote_config(epoch, config, extrapolation_ticks).map(Self)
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
fn same_epoch_teleport_snaps_the_entire_rendered_pose() {
    let epoch = VisualEpoch {
        entity: EntityKey::try_from_raw(1, 1).unwrap(),
        teleport_epoch: 0,
        resync_generation: 0,
    };
    for residual in [0., 2.] {
        let mut track = VisualSmoothing3d::new(epoch);
        let start = Pose3d {
            position: Vec3::ZERO,
            rotation: Quat::IDENTITY,
        };
        let old = Pose3d {
            position: Vec3::X * residual,
            ..start
        };
        let corrected = Pose3d {
            position: Vec3::X * 4.,
            rotation: Quat::from_rotation_z(0.5),
        };
        let delta = |transaction, a, b| ReconcileDelta {
            epoch,
            transaction,
            old: (CompletedTick(3), a),
            corrected: (CompletedTick(3), b),
        };
        assert!(track.consume_reconcile_delta(delta(1, start, old)));
        let teleport = delta(2, old, corrected);
        assert!(track.consume_reconcile_delta(teleport));
        let sampled = track.sample(corrected, Vec3::ZERO, 0.);
        assert_eq!(sampled.position, corrected.position);
        assert_eq!(sampled.rotation, corrected.rotation);
        assert!(!track.consume_reconcile_delta(teleport));
    }
}

#[test]
fn sampling_is_presentation_only() {
    let epoch = VisualEpoch {
        entity: EntityKey::try_from_raw(1, 1).unwrap(),
        teleport_epoch: 0,
        resync_generation: 0,
    };
    let mut track = VisualSmoothing3d::new(epoch);
    let pose = Pose3d {
        position: Vec3::ZERO,
        rotation: Quat::IDENTITY,
    };
    for value in [0., f32::NAN, f32::INFINITY] {
        assert!(!track.consume_reconcile_delta(ReconcileDelta {
            transaction: 1,
            epoch,
            old: (
                CompletedTick(0),
                Pose3d {
                    rotation: Quat::from_array([value; 4]),
                    ..pose
                }
            ),
            corrected: (CompletedTick(0), pose)
        }));
        assert!(track.sample(pose, Vec3::ZERO, 0.).rotation.is_finite());
    }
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
    assert!(!track.push_remote(InterpTransformSample {
        teleport_epoch: 1,
        position_f64: [f64::NAN; 3],
        ..old
    }));
    assert_eq!(track.remote(5, 0., 0.01).unwrap().position_f64, [0.; 3]);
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
#[test]
fn late_corrections_cannot_reset_a_newer_track() {
    let epoch = VisualEpoch {
        entity: EntityKey::try_from_raw(12, 2).unwrap(),
        teleport_epoch: 3,
        resync_generation: 4,
    };
    let parent = Pose3d {
        position: Vec3::X,
        rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
    };
    let local = Pose3d {
        position: Vec3::X,
        rotation: Quat::IDENTITY,
    };
    let before = local.world(parent, Vec3::Z);
    assert!(before.position.abs_diff_eq(Vec3::ONE, 1e-5));
    let corrected = Pose3d {
        position: before.position + Vec3::Y * 0.25,
        rotation: Quat::from_rotation_z(1.3),
    };
    let tick = CompletedTick(8);
    let delta = ReconcileDelta {
        transaction: 10,
        epoch,
        old: (tick, before),
        corrected: (tick, corrected),
    };
    let mut track = VisualSmoothing3d::new(epoch);
    assert!(track.consume_reconcile_delta(delta));
    for stale in [
        VisualEpoch {
            entity: EntityKey::try_from_raw(12, 1).unwrap(),
            ..epoch
        },
        VisualEpoch {
            teleport_epoch: 2,
            ..epoch
        },
        VisualEpoch {
            resync_generation: 3,
            ..epoch
        },
    ] {
        assert!(!track.consume_reconcile_delta(ReconcileDelta {
            transaction: 11,
            epoch: stale,
            ..delta
        }));
    }
    assert!(!track.consume_reconcile_delta(ReconcileDelta {
        transaction: 11,
        corrected: (CompletedTick(9), corrected),
        ..delta
    }));
    let visual = track.sample(corrected, Vec3::ZERO, 0.);
    assert!(visual.position.abs_diff_eq(before.position, 1e-5));
    assert!(visual.rotation.dot(before.rotation).abs() > 0.99999);
    let respawn = ReconcileDelta {
        transaction: 11,
        epoch: VisualEpoch {
            entity: EntityKey::try_from_raw(12, 3).unwrap(),
            teleport_epoch: 0,
            ..epoch
        },
        ..delta
    };
    assert!(!track.consume_reconcile_delta(respawn));
    assert!(!track.consume_reconcile_delta(delta));
    assert_eq!(
        track.sample(corrected, Vec3::ZERO, 0.).position,
        corrected.position
    );
}
