//! Native verification and unit tests exercise the same fixed world as the showcase.
use crate::{
    DemoResult,
    ferry::{self, SHIP},
    flow,
    sim::{HALF, LOCAL, NORTH, Yard},
};
use nara::{
    nav::hodox::{IslandPose3d, identity::TileCoord},
    prelude::*,
};

pub fn cargo() -> DemoResult {
    let mut y = Yard::new()?;
    y.step()?;
    y.drop_or_reset();
    for _ in 0..10 {
        y.step()?;
    }
    for c in y.state.cargo {
        let w = y.world();
        let t = w.get::<Transform>(c.body).unwrap();
        assert!(t.translation.y < c.hoist.translation.y && t.translation.y > HALF.y + 1.);
        assert!(w.get::<Velocity3d>(c.body).unwrap().linear.y < -1.);
        assert!(y.nav().project(t.translation.with_y(0.), 0.).is_some());
    }
    for _ in 0..30 {
        y.step()?;
    }
    carved(&y);
    y.drop_or_reset();
    y.step()?;
    for c in y.state.cargo {
        assert!(
            y.nav()
                .project(c.hoist.translation.with_y(0.), 0.)
                .is_some()
        );
        assert_eq!(
            y.world().get::<Transform>(c.body).unwrap().translation,
            c.hoist.translation
        );
    }
    Ok(())
}
fn carved(y: &Yard) {
    let nav = y.nav();
    assert_eq!(nav.view().dirty_tile_count(), 0);
    assert!(nav.view().masked_faces(TileCoord(0, 0)).is_empty());
    for c in y.state.cargo {
        let w = y.world();
        let t = w.get::<Transform>(c.body).unwrap();
        assert!(
            (t.translation.y - HALF.y).abs() < 0.01
                && t.rotation.dot(c.hoist.rotation).abs() > 0.999
        );
        let center = t.translation.with_y(0.);
        assert!(nav.project(center, 0.).is_none());
        for sign in [-1., 1.] {
            let diagonal = Vec3::new(1., 0., sign);
            let inside = c.hoist.rotation * Vec3::X;
            if inside.dot(diagonal).abs() > 1. {
                assert!(nav.project(center + diagonal, 0.).is_none());
            } else {
                assert!(nav.project(center + diagonal, 0.).is_some());
            }
        }
    }
}
fn cost(y: &Yard) -> u8 {
    let f = &flow::spatial(y.world()).flow;
    f.traversal_cost(f.local_to_cell(0, 3, 11).unwrap())
        .unwrap()
}
pub fn hazard() -> DemoResult {
    let mut y = Yard::new()?;
    for _ in 0..4 {
        y.step()?;
    }
    let topology = y.nav().view().topology_revision();
    let admission = y.nav().view().admission_revision();
    let detour = |y: &Yard| {
        y.world()
            .get::<NavAgent3d>(y.state.routes[0].entity)
            .unwrap()
            .remaining()
            .iter()
            .any(|p| p.z >= 10.)
    };
    assert!(!detour(&y));
    assert_eq!(cost(&y), 1);
    assert_eq!(flow::direction(y.world(), NORTH), Some(Vec3::X));
    for (edit, price) in [(1, 12), (2, 1)] {
        y.hazard();
        assert_eq!(
            y.nav().view().admission_revision().0,
            admission.0 + edit - 1
        );
        assert_ne!(cost(&y), price);
        let before = y.state.crew[0].pose.translation;
        y.step()?;
        assert_eq!(y.nav().view().admission_revision().0, admission.0 + edit);
        assert_eq!(y.nav().publications().back().unwrap().0, y.tick());
        assert_eq!(y.state.crew[0].pose.translation, before);
        assert_eq!(cost(&y), price);
        assert_eq!(flow::direction(y.world(), NORTH), None);
        assert_eq!(detour(&y), price == 12);
        y.step()?;
        assert_eq!(
            flow::direction(y.world(), NORTH),
            Some(if price == 12 { Vec3::Z } else { Vec3::X })
        );
        let movement = y.state.crew[0].pose.translation - before;
        if price == 12 {
            assert!(movement.z > 0.);
        } else {
            assert!(movement.x > 0.);
        }
        assert_eq!(y.nav().view().topology_revision(), topology);
        if price == 12 {
            for _ in 0..14 {
                y.step()?;
            }
            assert!(y.state.crew[0].pose.translation.z > y.state.crew[0].home.z);
        }
    }
    Ok(())
}

pub fn doorway() -> DemoResult {
    let mut y = Yard::new()?;
    y.step()?;
    let mut repaths = 0;
    let mut lateral = 0f32;
    let mut neighbors = 0;
    let face = |y: &Yard, e| {
        y.world()
            .get::<NavAgent3d>(e)
            .unwrap()
            .corridor_surfaces()
            .next()
            .unwrap()
    };
    let original = y.state.routes.map(|r| {
        y.world()
            .get::<NavAgent3d>(r.entity)
            .unwrap()
            .corridor_surfaces()
            .collect::<Vec<_>>()
    });
    let mut spliced = false;
    for _ in 0..88 {
        y.step()?;
        let w = y.world();
        let metrics = w.resource::<NavStepMetrics3d>();
        repaths += metrics.searches_performed;
        neighbors += metrics.submitted_neighbors;
        for (i, r) in y.state.routes.iter().enumerate().skip(LOCAL) {
            spliced |= !original[i].contains(&face(&y, r.entity));
            let t = w.get::<Transform>(r.entity).unwrap();
            assert!(y.nav().project(t.translation, 0.).is_some());
            lateral = lateral.max((t.translation.z - r.from.z).abs());
        }
    }
    assert!(neighbors > 0 && lateral > 0.5 && spliced);
    assert_eq!(repaths, 0);
    for (i, r) in y.state.routes.iter().enumerate().skip(LOCAL) {
        let x = y.world().get::<Transform>(r.entity).unwrap().translation.x;
        assert!((r.from.x - 23.) * (x - 23.) < 0.);
        assert_ne!(face(&y, r.entity), original[i][0]);
    }
    Ok(())
}
pub fn ferry() -> DemoResult {
    use OffMeshLinkPolicy::*;
    let mut y = Yard::new()?;
    y.step()?;
    y.step()?;
    let p = y.nav().view().island(SHIP).unwrap().pose;
    let jitter = IslandPose3d::new(p.translation, 0.00005).unwrap();
    assert!(
        !y.app
            .world_mut()?
            .resource_mut::<NavMesh3dQuery>()
            .set_island_pose(SHIP, jitter)
            .unwrap()
    );
    let mut history = vec![y.state.ferry.policy(y.world())];
    let mut crossing = [false; 4];
    let mut draining = false;
    y.cycle_ferry();
    for _ in 0..110 {
        y.step()?;
        let w = y.world();
        let f = y.state.ferry;
        let policy = f.policy(w);
        if history.last() != Some(&policy) {
            history.push(policy);
        }
        for (i, e) in f.riders.into_iter().enumerate() {
            let a = w.get::<NavAgent3d>(e).unwrap();
            if let Some(span) = a.active_off_mesh_link() {
                assert_eq!(span.id, f.plank);
                assert_ne!(policy, Closed);
                crossing[i] |= policy == Open;
                draining |= policy == DrainOnly;
            } else if policy == Closed {
                assert!(ferry::aboard(a));
            }
        }
    }
    assert_eq!(history, [Open, DrainOnly, Closed]);
    assert!(draining && crossing.into_iter().all(|v| v));
    let f = y.state.ferry;
    let t = f.transform(y.world());
    assert!(t.translation.x > 38.);
    for (i, e) in f.riders.into_iter().enumerate() {
        let p = y.world().get::<Transform>(e).unwrap().translation;
        assert!(p.distance(t.translation + t.rotation * ferry::seat(i)) < 0.01);
    }
    y.cycle_ferry();
    for _ in 0..60 {
        y.step()?;
    }
    assert_eq!(y.state.ferry.distance, 0);
    assert_eq!(y.state.ferry.policy(y.world()), Open);
    Ok(())
}
pub fn rollback() -> DemoResult<Yard> {
    let mut y = Yard::new()?;
    for _ in 0..5 {
        y.step()?;
    }
    let d = y.rollback()?;
    assert_eq!(y.tick(), 65);
    assert_eq!(d, y.digest()?);
    carved(&y);
    assert_eq!(cost(&y), 12);
    assert_eq!(y.state.ferry.policy(y.world()), OffMeshLinkPolicy::Closed);
    Ok(y)
}
