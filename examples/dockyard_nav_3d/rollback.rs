//! One boundary for the solver, navigation history, AI pages and fixed ECS clock.
use crate::{
    DemoResult,
    sim::{State, Yard},
};
use nara::{
    ai::{AiRuntime, AiSnapshot},
    app::FixedTimelineSnapshot,
    input::replay::CanonicalDigest,
    nav::rollback::NavCheckpoint3d,
    physics3d::NetworkedSnapshot3d,
    prelude::*,
};

impl State {
    fn agents(&self) -> impl Iterator<Item = Entity> + '_ {
        self.routes
            .iter()
            .map(|r| r.entity)
            .chain(self.ferry.riders)
    }
}

struct Anchor {
    clock: FixedTimelineSnapshot,
    physics: Option<NetworkedSnapshot3d>,
    nav: NavCheckpoint3d,
    ai: AiSnapshot,
    agents: Vec<(Entity, Transform, NavAgent3d)>,
    cargo: [(Transform, Velocity3d, RigidBody3d, Transform, NavObstacle3d); 2],
    state: State,
}
impl Anchor {
    fn capture(y: &mut Yard) -> DemoResult<Self> {
        let mut physics = None;
        y.app
            .world_mut()?
            .resource_mut::<PhysicsWorld3d>()
            .capture_networked_into(&mut physics)?;
        let w = y.world();
        Ok(Self {
            // AiPlugin pins its CoW lease here. Keep a portable image to audit the restore.
            clock: y.app.capture_fixed_timeline()?,
            physics,
            ai: AiSnapshot::capture(w.resource())?,
            // The Nara checkpoint captures Hodox NavWorld plus steering and obstacle history.
            nav: NavCheckpoint3d::capture(w, |_| true),
            agents: y
                .state
                .agents()
                .map(|e| {
                    (
                        e,
                        *w.get::<Transform>(e).unwrap(),
                        w.get::<NavAgent3d>(e).unwrap().clone(),
                    )
                })
                .collect(),
            cargo: y.state.cargo.map(|c| {
                (
                    *w.get::<Transform>(c.body).unwrap(),
                    *w.get::<Velocity3d>(c.body).unwrap(),
                    *w.get::<RigidBody3d>(c.body).unwrap(),
                    *w.get::<Transform>(c.footprint).unwrap(),
                    *w.get::<NavObstacle3d>(c.footprint).unwrap(),
                )
            }),
            state: y.state,
        })
    }
    fn restore(mut self, y: &mut Yard) -> DemoResult {
        y.app.restore_fixed_timeline(&self.clock)?;
        let w = y.app.world_mut()?;
        if self.ai != AiSnapshot::capture(w.resource())? {
            return Err("AI page restore mismatch".into());
        }
        self.nav.restore(w);
        y.state = self.state;
        for (e, t, a) in self.agents {
            w.entity_mut(e).insert((t, a));
        }
        for (c, (t, v, b, p, o)) in self.state.cargo.into_iter().zip(self.cargo) {
            w.entity_mut(c.body).insert((t, v, b));
            w.entity_mut(c.footprint).insert((p, o));
        }
        let mut phys = w.resource_mut::<PhysicsWorld3d>();
        phys.restore_networked(self.physics.as_ref().unwrap())?;
        phys.recycle_networked_slot(&mut self.physics)?;
        Ok(())
    }
}
fn transform(h: &mut CanonicalDigest, t: &Transform) -> DemoResult {
    h.push_vec3(t.translation)?;
    h.push_quat(t.rotation)?;
    h.push_vec3(t.scale)?;
    Ok(())
}
const WINDOW: usize = 60;
type ReplayWindow = [[u8; 32]; WINDOW];

fn compare_window(tick: u64, first: &ReplayWindow, replay: &ReplayWindow) -> DemoResult {
    for (offset, (expected, actual)) in first.iter().zip(replay).enumerate() {
        if expected != actual {
            return Err(format!(
                "rollback divergence at tick {}: {expected:x?} vs {actual:x?}",
                tick + offset as u64 + 1
            )
            .into());
        }
    }
    Ok(())
}

#[test]
fn reports_the_first_transient_divergence_even_when_the_final_frame_matches() {
    let reference = [[0; 32]; WINDOW];
    let mut replay = reference;
    replay[14][7] = 1;
    replay[40][0] = 1;
    let error = compare_window(100, &reference, &replay).unwrap_err();
    assert!(error.to_string().contains("divergence at tick 115:"));
}

impl Yard {
    pub fn digest(&self) -> DemoResult<[u8; 32]> {
        let w = self.world();
        let mut h = CanonicalDigest::new("ironquay.v1");
        h.push_u64(self.tick());
        h.push_bool(self.state.pending.hazard);
        h.push_bool(self.state.pending.cargo);
        h.push_bool(self.state.pending.ferry);
        h.push_bool(self.state.hazard);
        h.push_bool(self.state.released);
        let ferry = self.state.ferry;
        h.push_u32(ferry.distance);
        h.push_bool(ferry.departing);
        h.push_bool(ferry.returning);
        h.push_bytes(&w.resource::<PhysicsWorld3d>().networked_full_digest()?);
        h.push_bytes(&self.nav().world_digest());
        let order = self
            .state
            .agents()
            .chain(self.state.cargo.map(|c| c.footprint))
            .collect::<Vec<_>>();
        NavCheckpoint3d::write_digest(
            w,
            |e| order.iter().position(|&id| id == e).map(|n| n as u64),
            &mut h,
        )?;
        h.push_bytes(&w.resource::<AiRuntime>().checkpoint()?.simulation_digest());
        for c in self.state.cargo {
            transform(&mut h, w.get(c.body).unwrap())?;
            let v = w.get::<Velocity3d>(c.body).unwrap();
            h.push_vec3(v.linear)?;
            h.push_vec3(v.angular)?;
            transform(&mut h, w.get(c.footprint).unwrap())?;
            w.get::<NavObstacle3d>(c.footprint)
                .unwrap()
                .write_checkpoint_digest(&mut h)?;
        }
        for e in self.state.agents() {
            transform(&mut h, w.get(e).unwrap())?;
            // Includes live corridor keys, cursor, plan generation, velocity and link progress.
            w.get::<NavAgent3d>(e).unwrap().write_checkpoint_digest(
                Some(self.nav()),
                None,
                &mut h,
            )?;
        }
        for c in self.state.crew {
            transform(&mut h, &c.pose)?;
            h.push_vec3(c.target)?;
            h.push_u64(c.revision);
        }
        Ok(h.finish())
    }
    fn advance_window(&mut self) -> DemoResult<ReplayWindow> {
        let mut frames = [[0; 32]; WINDOW];
        for (offset, digest) in frames.iter_mut().enumerate() {
            // Start the demonstration on an idle quay. Preserve any actions already in flight.
            if offset == 0 {
                if !self.state.released && !self.state.pending.cargo {
                    self.drop_or_reset();
                }
                if self.state.ferry.distance == 0 {
                    self.cycle_ferry();
                }
            }
            if offset == 6 && !self.state.hazard {
                self.hazard();
            }
            self.step()?;
            *digest = self.digest()?;
        }
        Ok(frames)
    }
    pub fn rollback(&mut self) -> DemoResult<[u8; 32]> {
        let tick = self.tick();
        let saved = Anchor::capture(self)?;
        let first = self.advance_window()?;
        saved.restore(self)?;
        let replay = self.advance_window()?;
        compare_window(tick, &first, &replay)?;
        if self.tick() != tick + WINDOW as u64 {
            return Err("rollback clock mismatch".into());
        }
        let replay = replay[WINDOW - 1];
        println!(
            "Ironquay T{tick} + 60 | CoW replay 0-bit difference | {}",
            blake3::Hash::from(replay)
        );
        Ok(replay)
    }
}
