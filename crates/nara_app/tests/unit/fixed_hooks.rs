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

#[test]
fn rollback_requires_checkpoints_and_known_compatible_plugins() {
    use crate::{
        Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
    };
    struct External<const UNKNOWN: bool>;
    impl<const UNKNOWN: bool> Plugin for External<UNKNOWN> {
        fn declaration() -> &'static PluginDeclaration {
            static UNKNOWN_PLUGIN: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.unknown"), PluginCategory::Runtime);
            static EXTERNAL: PluginDeclaration =
                PluginDeclaration::new(PluginId::new("test.external"), PluginCategory::Runtime)
                    .with_rollback_compatibility(RollbackCompatibility::Incompatible {
                        reason: "external input",
                    });
            if UNKNOWN { &UNKNOWN_PLUGIN } else { &EXTERNAL }
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
    for unknown in [true, false] {
        let mut app = App::new();
        let empty = app.rollback_admission();
        assert!(!empty.admitted);
        assert_eq!(empty.registered_checkpoints, 0);
        app.register_fixed_checkpoint::<Required>().unwrap();
        assert!(app.rollback_admission().admitted);
        if unknown {
            app.add_plugin(External::<true>).unwrap();
        } else {
            app.add_plugin(External::<false>).unwrap();
            app.register_fixed_checkpoint_for_plugin::<Required>(PluginId::new("test.external"))
                .unwrap();
        }
        let report = app.rollback_admission();
        assert!(!report.admitted);
        assert_eq!(report.registered_checkpoints, 1);
        if unknown {
            assert_eq!(report.unknown_plugins, [PluginId::new("test.unknown")]);
        } else {
            assert_eq!(
                report.incompatible_plugins,
                [(PluginId::new("test.external"), "external input")]
            );
        }
    }
}

#[test]
fn checkpointable_plugin_needs_coverage_even_with_registered_components() {
    use crate::{
        Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
    };
    struct History;
    const ID: PluginId = PluginId::new("test.history");
    impl Plugin for History {
        fn declaration() -> &'static PluginDeclaration {
            static DECLARATION: PluginDeclaration =
                PluginDeclaration::new(ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &DECLARATION
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Required>().unwrap();
    assert!(app.rollback_admission().admitted);
    app.add_plugin(History).unwrap();
    let report = app.rollback_admission();
    assert!(!report.admitted);
    assert_eq!(report.uncovered_checkpointable_plugins, [ID]);

    app.register_fixed_checkpoint::<Original>().unwrap();
    assert!(
        app.register_fixed_checkpoint_for_plugin::<Conflict>(ID)
            .is_err()
    );
    assert_eq!(
        app.rollback_admission().uncovered_checkpointable_plugins,
        [ID]
    );
}

#[test]
fn plugin_checkpoint_covers_only_its_declared_owner() {
    use crate::{Plugin, PluginCategory, PluginDeclaration, PluginError, RollbackCompatibility};
    const ID: PluginId = PluginId::new("test.covered");
    struct Covered;
    impl Plugin for Covered {
        fn declaration() -> &'static PluginDeclaration {
            static DECLARATION: PluginDeclaration =
                PluginDeclaration::new(ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &DECLARATION
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.register_fixed_checkpoint_for_plugin::<Required>(ID)
                .unwrap();
            Ok(())
        }
    }
    let mut app = App::new();
    app.add_plugin(Covered).unwrap();
    app.register_fixed_checkpoint_for_plugin::<Required>(ID)
        .unwrap();
    let report = app.rollback_admission();
    assert!(report.admitted);
    assert_eq!(report.registered_checkpoints, 1);
    assert!(report.uncovered_checkpointable_plugins.is_empty());
    assert_eq!(
        app.rollback_compatibility_report()
            .covered_checkpointable_plugins()
            .collect::<Vec<_>>(),
        [ID]
    );
}

#[test]
fn related_restore_despawning_a_captured_owner_taints_the_world() {
    #[derive(Clone, Component)]
    struct Destructive;
    impl FixedCheckpoint for Destructive {
        const KEY: &'static str = "test.destructive";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(true);
        }
        fn capture_related_restore(_: &World, owners: &[Entity]) -> FixedComponentRestore {
            let owner = owners[0];
            Box::new(move |world, phase, _| {
                if phase == FixedRestorePhase::Finalize {
                    world.entity_mut(owner).despawn();
                }
                Ok(())
            })
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Destructive>().unwrap();
    let owner = app.world_mut().unwrap().spawn(Destructive).id();
    let snapshot = app.capture_fixed_timeline().unwrap();
    assert_eq!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::DespawnedEntity {
            entity: owner,
            component: std::any::type_name::<Destructive>()
        })
    );
    assert!(app.is_checkpoint_tainted());
}

#[test]
fn despawned_owner_rejects_before_rewinding_clock_or_clearing_messages() {
    use crate::FixedTime;
    use nara_ecs::{Message, Messages};
    #[derive(Message, Clone)]
    struct Input;
    let mut app = App::new();
    app.register_fixed_checkpoint::<Required>()
        .unwrap()
        .add_rollback_message::<Input>()
        .unwrap();
    let owner = app.world_mut().unwrap().spawn(Required(7)).id();
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
        .unwrap();
    let world = app.world_mut().unwrap();
    world.write_message(Input).unwrap();
    world.entity_mut(owner).despawn();
    assert_eq!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::DespawnedEntity {
            entity: owner,
            component: std::any::type_name::<Required>()
        })
    );
    assert_eq!(app.world().resource::<FixedTime>().tick(), 1);
    assert_eq!(app.world().resource::<Messages<Input>>().len(), 1);
    assert!(!app.is_checkpoint_tainted());
}

#[test]
fn failed_finalize_taints_all_future_checkpoint_operations() {
    #[derive(Component, Clone)]
    struct Persistent;
    impl FixedCheckpoint for Persistent {
        const KEY: &'static str = "test.persistent";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(true);
        }
        fn prune(&mut self) -> bool {
            true
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Persistent>().unwrap();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let extra = app.world_mut().unwrap().spawn(Persistent).id();
    assert_eq!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::ComponentRestoreMismatch {
            entity: extra,
            component: std::any::type_name::<Persistent>()
        })
    );
    assert!(app.is_checkpoint_tainted());
    assert!(!app.rollback_admission().admitted);
    assert_eq!(
        app.capture_fixed_timeline().err(),
        Some(FixedCheckpointError::TaintedWorld)
    );
    assert_eq!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::TaintedWorld)
    );
}
