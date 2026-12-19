use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Component, Clone)]
struct Original(u8);
#[derive(Component, Clone)]
struct Conflict;

static CAPTURES: AtomicUsize = AtomicUsize::new(0);
impl FixedCheckpoint for Original {
    const KEY: &'static str = "test.original";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.0 == saved.0
    }
    fn fixed(&self) -> bool {
        true
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.tag(self.0);
    }
    fn capture_related(_: &World, _: &[Entity]) -> FixedRestore {
        CAPTURES.fetch_add(1, Ordering::Relaxed);
        Box::new(|_| {})
    }
}
impl FixedCheckpoint for Conflict {
    const KEY: &'static str = Original::KEY;
    fn same_fixed_state(&self, _saved: &Self) -> bool {
        true
    }
    fn fixed(&self) -> bool {
        true
    }
    fn encode(&self, _: &World, _: Entity, _: &mut FixedBytes<'_>) {
        panic!("conflicting hook installed")
    }
}

#[test]
fn duplicate_and_conflicting_registrations_preserve_one_complete_descriptor() {
    let mut app = App::new();
    app.register_fixed_checkpoint::<Original>()
        .unwrap()
        .register_fixed_checkpoint::<Original>()
        .unwrap();
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((Original(42), Conflict))
        .id();
    assert_eq!(
        app.register_fixed_checkpoint::<Conflict>().err(),
        Some(CheckpointRegistrationError::KeyConflict {
            key: Original::KEY,
            existing: TypeId::of::<Original>(),
            attempted: TypeId::of::<Conflict>(),
        })
    );
    let snapshot = app.capture_fixed_timeline().unwrap();
    assert_eq!(CAPTURES.load(Ordering::Relaxed), 1);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Original>();
    app.restore_fixed_timeline(&snapshot).unwrap();
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    assert_eq!(entities, [owner]);
    let mut out = FixedBytes::new(&|_| Some(7));
    app.encode_fixed_checkpoints(&entities, &mut out);
    let mut expected = FixedBytes::new(&|_| None);
    expected.text(Original::KEY);
    expected.flag(true);
    expected.u64(7);
    expected.tag(42);
    expected.flag(false);
    assert_eq!(out.finish(), expected.finish());
}

#[test]
fn asset_cache_distinguishes_kinds_ids_revisions_and_digest_lifetimes() {
    let mut count = 0;
    for _ in 0..2 {
        let mut out = FixedBytes::new(&|_| None);
        for key in [
            AssetDigestKey::new::<Original>(1, 1),
            AssetDigestKey::new::<Original>(1, 1),
            AssetDigestKey::new::<Original>(1, 2),
            AssetDigestKey::new::<Original>(2, 1),
            AssetDigestKey::new::<Conflict>(1, 1),
        ] {
            out.cached_asset_bytes(key, |out| {
                count += 1;
                out.tag(count);
            });
        }
        assert_eq!(
            out.finish(),
            [count - 3, count - 3, count - 2, count - 1, count]
        );
    }
    assert_eq!(count, 8);
}

#[derive(Clone, Component, Default)]
struct Required(u8);

#[derive(Clone, Component)]
#[require(Required)]
struct Requiring(u8);

impl FixedCheckpoint for Required {
    const KEY: &'static str = "test.A";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.0 == saved.0
    }

    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.tag(self.0);
    }
}

impl FixedCheckpoint for Requiring {
    const KEY: &'static str = "test.Z";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.0 == saved.0
    }

    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.tag(self.0);
    }
}

#[test]
fn restore_prunes_required_components_after_all_descriptors_write() {
    let mut app = App::new();
    app.register_fixed_checkpoint::<Requiring>()
        .unwrap()
        .register_fixed_checkpoint::<Required>()
        .unwrap();
    let world = app.world_mut().unwrap();
    let owner = world.spawn(Requiring(33)).id();
    assert!(world.get::<Required>(owner).is_some());
    world.entity_mut(owner).remove::<Required>();
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Requiring>();

    for _ in 0..2 {
        app.restore_fixed_timeline(&snapshot).unwrap();
        assert_eq!(app.world().get::<Requiring>(owner).unwrap().0, 33);
        assert!(app.world().get::<Required>(owner).is_none());
    }
}
