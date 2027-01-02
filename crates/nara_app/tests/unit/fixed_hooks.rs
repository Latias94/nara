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

#[derive(Resource, Default)]
struct SharedAssetProbe(AtomicUsize);

fn encode_shared_asset(world: &World, out: &mut FixedBytes<'_>) {
    out.cached_asset_bytes(AssetDigestKey::new::<SharedAssetProbe>(1, 5), |out| {
        world
            .resource::<SharedAssetProbe>()
            .0
            .fetch_add(1, Ordering::Relaxed);
        out.bytes(b"one shared asset");
    });
}

#[derive(Component, Clone)]
struct AssetRow;

impl FixedCheckpoint for AssetRow {
    const KEY: &'static str = "test.asset-row";

    fn same_fixed_state(&self, _: &Self) -> bool {
        true
    }
    fn fixed(&self) -> bool {
        true
    }
    fn encode(&self, world: &World, _: Entity, out: &mut FixedBytes<'_>) {
        encode_shared_asset(world, out);
    }
}

impl FixedResourceCheckpoint for SharedAssetProbe {
    const KEY: &'static str = "test.shared-asset";

    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        Ok(FixedCapturedResource {
            preflight: None,
            restore: Box::new(|_, _| Ok(())),
        })
    }

    fn encode(&self, world: &World, out: &mut FixedBytes<'_>) {
        encode_shared_asset(world, out);
    }
}

#[test]
fn descriptor_leaves_are_exact_slices_and_share_the_root_asset_cache() {
    let mut app = App::new();
    app.init_resource::<SharedAssetProbe>().unwrap();
    app.register_fixed_checkpoint::<AssetRow>().unwrap();
    app.register_resource_checkpoint::<SharedAssetProbe>()
        .unwrap();
    let entity = app.world_mut().unwrap().spawn(AssetRow).id();
    let mut with_leaves = FixedBytes::new(&|_| Some(7));
    with_leaves.tag(42);
    let mut visited = Vec::new();
    app.encode_fixed_checkpoints_with_leaves(&[entity], &mut with_leaves, |key, bytes| {
        visited.push((key, bytes.to_vec()));
    });
    let encodes = &app.world().resource::<SharedAssetProbe>().0;
    assert_eq!(encodes.load(Ordering::Relaxed), 1);
    assert_eq!(
        visited.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        [AssetRow::KEY, SharedAssetProbe::KEY]
    );
    let mut row = FixedBytes::new(&|_| Some(7));
    row.text(AssetRow::KEY);
    row.flag(true);
    row.entity(entity);
    row.bytes(b"one shared asset");
    row.flag(false);
    assert_eq!(visited[0].1, row.finish());
    let mut resource = FixedBytes::new(&|_| None);
    resource.text(SharedAssetProbe::KEY);
    resource.flag(false);
    resource.bytes(b"one shared asset");
    assert_eq!(visited[1].1, resource.finish());
    assert_eq!(
        visited
            .into_iter()
            .flat_map(|(_, bytes)| bytes)
            .collect::<Vec<_>>(),
        &with_leaves.as_bytes()[1..]
    );

    let mut plain = FixedBytes::new(&|_| Some(7));
    plain.tag(42);
    app.encode_fixed_checkpoints(&[entity], &mut plain);
    assert_eq!(encodes.load(Ordering::Relaxed), 2);
    assert_eq!(
        with_leaves.try_finish().unwrap(),
        plain.try_finish().unwrap()
    );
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
    #[derive(Clone, Component)]
    struct ExternalCheckpoint;
    impl FixedCheckpoint for ExternalCheckpoint {
        const KEY: &'static str = "test.external_checkpoint";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(true);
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
            app.register_fixed_checkpoint_for_plugin::<ExternalCheckpoint>(PluginId::new(
                "test.external",
            ))
            .unwrap();
        }
        let report = app.rollback_admission();
        assert!(!report.admitted);
        assert_eq!(report.registered_checkpoints, if unknown { 1 } else { 2 });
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
fn plugin_checkpoint_rejects_uninstalled_cross_plugin_and_hijacked_claims() {
    use crate::{
        CheckpointRegistrationError, Plugin, PluginCategory, PluginDeclaration, PluginError,
        PluginId, RollbackCompatibility,
    };
    const A_ID: PluginId = PluginId::new("test.owner_a");
    const B_ID: PluginId = PluginId::new("test.owner_b");
    #[derive(Clone, Component)]
    struct CheckpointA;
    impl FixedCheckpoint for CheckpointA {
        const KEY: &'static str = "test.owner_a.cp";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(true);
        }
    }
    struct PluginA;
    impl Plugin for PluginA {
        fn declaration() -> &'static PluginDeclaration {
            static DECL: PluginDeclaration = PluginDeclaration::new(A_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &DECL
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            // Cannot claim coverage for another plugin from inside A's build hook.
            assert!(matches!(
                app.register_fixed_checkpoint_for_plugin::<CheckpointA>(B_ID),
                Err(CheckpointRegistrationError::PluginNotInstalled { .. })
            ));
            app.register_fixed_checkpoint_for_plugin::<CheckpointA>(A_ID)
                .unwrap();
            Ok(())
        }
    }
    struct PluginB;
    impl Plugin for PluginB {
        fn declaration() -> &'static PluginDeclaration {
            static DECL: PluginDeclaration = PluginDeclaration::new(B_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &DECL
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            assert_eq!(
                app.register_fixed_checkpoint_for_plugin::<Required>(A_ID)
                    .err(),
                Some(CheckpointRegistrationError::WrongPluginContext {
                    active: B_ID,
                    attempted: A_ID,
                })
            );
            Ok(())
        }
    }
    let mut app = App::new();
    // Uninstalled plugin cannot be pre-claimed.
    assert_eq!(
        app.register_fixed_checkpoint_for_plugin::<CheckpointA>(A_ID)
            .err(),
        Some(CheckpointRegistrationError::PluginNotInstalled { plugin: A_ID })
    );
    app.register_fixed_checkpoint::<Required>().unwrap();
    app.add_plugin(PluginA).unwrap();
    app.add_plugin(PluginB).unwrap();
    // Cannot hijack PluginA's checkpoint or an unowned bare checkpoint for PluginB.
    assert_eq!(
        app.register_fixed_checkpoint_for_plugin::<CheckpointA>(B_ID)
            .err(),
        Some(CheckpointRegistrationError::CheckpointOwnerConflict {
            key: CheckpointA::KEY,
            existing: Some(A_ID),
            attempted: B_ID,
        })
    );
    assert_eq!(
        app.register_fixed_checkpoint_for_plugin::<Required>(B_ID)
            .err(),
        Some(CheckpointRegistrationError::CheckpointOwnerConflict {
            key: Required::KEY,
            existing: None,
            attempted: B_ID,
        })
    );
    let report = app.rollback_admission();
    assert!(!report.admitted);
    assert_eq!(report.uncovered_checkpointable_plugins, [B_ID]);
}

#[test]
fn fallible_capture_and_restore_preflight_do_not_taint_world() {
    use crate::{FixedCapturedComponents, FixedCheckpointError, FixedTime};
    use nara_ecs::Resource;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    #[derive(Resource)]
    struct FailCapture(Arc<AtomicBool>);
    #[derive(Resource)]
    struct FailPreflight(Arc<AtomicBool>);
    #[derive(Clone, Component)]
    struct Fallible;
    impl FixedCheckpoint for Fallible {
        const KEY: &'static str = "test.fallible";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(true);
        }
        fn try_capture_components(
            world: &World,
            owners: &[Entity],
        ) -> Result<FixedCapturedComponents, FixedCheckpointError> {
            if world
                .get_resource::<FailCapture>()
                .is_some_and(|f| f.0.load(Ordering::Relaxed))
            {
                return Err(FixedCheckpointError::CaptureFailed {
                    component: Self::KEY,
                    reason: "unpublished",
                });
            }
            Ok(FixedCapturedComponents {
                preflight: Some(Box::new(|world| {
                    if world
                        .get_resource::<FailPreflight>()
                        .is_some_and(|f| f.0.load(Ordering::Relaxed))
                    {
                        return Err(FixedCheckpointError::ComponentRestoreMismatch {
                            entity: Entity::PLACEHOLDER,
                            component: Self::KEY,
                        });
                    }
                    Ok(())
                })),
                restore: Self::capture_components(world, owners),
            })
        }
    }
    let fail_capture = Arc::new(AtomicBool::new(true));
    let fail_preflight = Arc::new(AtomicBool::new(false));
    let mut app = App::new();
    app.insert_resource(FailCapture(fail_capture.clone()))
        .unwrap()
        .insert_resource(FailPreflight(fail_preflight.clone()))
        .unwrap()
        .register_fixed_checkpoint::<Fallible>()
        .unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.capture_fixed_timeline().err(),
        Some(FixedCheckpointError::CaptureFailed {
            component: Fallible::KEY,
            reason: "unpublished",
        })
    );
    assert!(!app.is_checkpoint_tainted());

    fail_capture.store(false, Ordering::Relaxed);
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let tick_before = app.world().resource::<FixedTime>().tick();
    fail_preflight.store(true, Ordering::Relaxed);
    assert!(matches!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::ComponentRestoreMismatch { .. })
    ));
    // Preflight failed before clock or world mutation, so world stays clean and untainted.
    assert!(!app.is_checkpoint_tainted());
    assert_eq!(app.world().resource::<FixedTime>().tick(), tick_before);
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

#[derive(Resource, Default)]
struct Score {
    value: u64,
    reject: bool,
    phases: Vec<FixedRestorePhase>,
}

impl FixedResourceCheckpoint for Score {
    const KEY: &'static str = "test.score";
    fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let value = self.value;
        let mismatch = FixedCheckpointError::ResourceRestoreMismatch {
            resource: Self::KEY,
            reason: "unavailable score",
        };
        Ok(FixedCapturedResource {
            preflight: Some(Box::new(move |world| {
                world
                    .get_resource::<Self>()
                    .filter(|s| !s.reject)
                    .map(|_| ())
                    .ok_or(mismatch)
            })),
            restore: Box::new(move |world, phase| {
                let mut score = world.get_resource_mut::<Self>().ok_or(mismatch)?;
                score.phases.push(phase);
                if phase == FixedRestorePhase::Write {
                    score.value = value;
                }
                Ok(())
            }),
        })
    }
    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        out.u64(self.value);
    }
}

fn digest(app: &App) -> Vec<u8> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    assert!(entities.is_empty());
    let mut out = FixedBytes::new(&|_| None);
    app.encode_fixed_checkpoints(&entities, &mut out);
    out.try_finish().unwrap()
}

#[test]
fn resource_checkpoint_preflights_before_clock_changes_and_restores_in_phase_order() {
    use crate::RuntimeTimeSettings;
    let mut app = App::new();
    app.register_resource_checkpoint::<Score>()
        .unwrap()
        .register_resource_checkpoint::<Score>()
        .unwrap();
    assert_eq!(app.rollback_admission().registered_checkpoints, 1);
    assert!(matches!(
        app.capture_fixed_timeline(),
        Err(FixedCheckpointError::ResourceCaptureFailed {
            resource: Score::KEY,
            ..
        })
    ));
    app.world_mut().unwrap().init_resource::<Score>();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let before = digest(&app);
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().pause();
    let mut score = world.resource_mut::<Score>();
    score.value = 99;
    score.reject = true;
    assert_ne!(digest(&app), before);
    assert!(matches!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::ResourceRestoreMismatch {
            resource: Score::KEY,
            ..
        })
    ));
    assert!(
        app.world()
            .resource::<RuntimeTimeSettings>()
            .explicit_paused()
    );
    let score = app.world().resource::<Score>();
    assert_eq!(score.value, 99);
    assert!(score.phases.is_empty());
    app.world_mut().unwrap().resource_mut::<Score>().reject = false;
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(digest(&app), before);
    assert_eq!(
        app.world().resource::<Score>().phases,
        [
            FixedRestorePhase::Write,
            FixedRestorePhase::Prune,
            FixedRestorePhase::Finalize
        ]
    );
}

#[test]
fn resource_coverage_requires_an_installed_owner_and_cannot_be_claimed_retroactively() {
    use crate::{Plugin, PluginCategory, PluginDeclaration, PluginError, RollbackCompatibility};
    const ID: PluginId = PluginId::new("test.score_plugin");
    struct Scores;
    impl Plugin for Scores {
        fn declaration() -> &'static PluginDeclaration {
            static DECLARATION: PluginDeclaration =
                PluginDeclaration::new(ID, PluginCategory::Runtime)
                    .with_rollback_compatibility(RollbackCompatibility::Checkpointable);
            &DECLARATION
        }
        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.world_mut()?.init_resource::<Score>();
            Ok(())
        }
    }
    for claimed in [false, true] {
        let mut app = App::new();
        assert!(matches!(
            app.register_plugin_resource_checkpoint::<Score>(ID),
            Err(CheckpointRegistrationError::PluginNotInstalled { .. })
        ));
        app.add_plugin(Scores).unwrap();
        if claimed {
            app.register_plugin_resource_checkpoint::<Score>(ID)
                .unwrap();
            app.register_plugin_resource_checkpoint::<Score>(ID)
                .unwrap();
        } else {
            app.register_resource_checkpoint::<Score>().unwrap();
            assert!(matches!(
                app.register_plugin_resource_checkpoint::<Score>(ID),
                Err(CheckpointRegistrationError::CheckpointOwnerConflict { .. })
            ));
        }
        let report = app.rollback_admission();
        assert_eq!(report.registered_checkpoints, 1);
        assert_eq!(report.admitted, claimed);
        assert_eq!(report.uncovered_checkpointable_plugins.is_empty(), claimed);
    }
}

#[test]
fn local_time_restore_preserves_live_policy_and_host_clamp() {
    use crate::{PauseOwnerId, PauseReason, PauseReasonSet, RuntimeTimeSettings};
    for paused in [false, true] {
        let mut app = App::new();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PauseReasonSet>()
            .set(PauseReason::UserMenu, PauseOwnerId(1), !paused);
        crate::pause::project(world);
        let mut time = world.resource_mut::<RuntimeTimeSettings>();
        time.set_paused(paused);
        time.set_time_scale(0.5).unwrap();
        let snapshot = app.capture_fixed_timeline().unwrap();
        assert_eq!(app.rollback_admission().registered_checkpoints, 0);
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PauseReasonSet>()
            .set(PauseReason::UserMenu, PauseOwnerId(1), paused);
        crate::pause::project(world);
        let mut time = world.resource_mut::<RuntimeTimeSettings>();
        time.set_paused(!paused);
        time.set_time_scale(2.0).unwrap();
        time.set_max_delta(Duration::from_millis(50)).unwrap();
        app.restore_fixed_timeline(&snapshot).unwrap();
        let time = app.world().resource::<RuntimeTimeSettings>();
        assert_eq!(time.explicit_paused(), paused);
        assert_eq!(time.policy_paused(), paused);
        assert_eq!(time.time_scale(), 0.5);
        assert_eq!(time.max_delta(), Duration::from_millis(50));
        assert_eq!(
            app.world()
                .resource::<PauseReasonSet>()
                .contains(PauseReason::UserMenu),
            paused
        );
    }
}

#[test]
fn presentation_resource_restores_without_attesting_simulation_coverage() {
    let mut app = App::new();
    let empty = digest(&app);
    app.init_resource::<Score>()
        .unwrap()
        .register_presentation_resource_checkpoint::<Score>()
        .unwrap();
    assert_eq!(app.fixed_checkpoint_count(), 0);
    assert_eq!(app.rollback_admission().registered_checkpoints, 0);
    assert!(matches!(
        app.register_resource_checkpoint::<Score>(),
        Err(CheckpointRegistrationError::DescriptorKindConflict { .. })
    ));
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.world_mut().unwrap().resource_mut::<Score>().value = 99;
    assert_eq!(digest(&app), empty);
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert_eq!(app.world().resource::<Score>().value, 0);
}

#[test]
fn peer_digest_excludes_local_time_scale() {
    let peer = |scale| {
        let mut app = App::new();
        app.register_resource_checkpoint::<Score>().unwrap();
        let world = app.world_mut().unwrap();
        world.init_resource::<Score>();
        world
            .resource_mut::<crate::RuntimeTimeSettings>()
            .set_time_scale(scale)
            .unwrap();
        app.step_fixed_simulation(Duration::from_millis(16))
            .unwrap();
        (
            app.world().resource::<crate::FixedTime>().tick(),
            digest(&app),
        )
    };
    assert_eq!(peer(0.5), peer(1.0));
}

#[test]
fn descriptor_identity_includes_kind_even_for_the_same_resource_type() {
    #[derive(Resource, Clone)]
    struct Dual;
    impl FixedCheckpoint for Dual {
        const KEY: &'static str = "test.dual";
        fn encode(&self, _: &World, _: Entity, _: &mut FixedBytes<'_>) {}
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
    }
    impl FixedResourceCheckpoint for Dual {
        const KEY: &'static str = <Self as FixedCheckpoint>::KEY;
        fn capture(&self, _: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
            Ok(FixedCapturedResource {
                preflight: None,
                restore: Box::new(|_, _| Ok(())),
            })
        }
        fn encode(&self, _: &World, _: &mut FixedBytes<'_>) {}
    }
    for resource_first in [true, false] {
        let mut app = App::new();
        let error = if resource_first {
            app.register_resource_checkpoint::<Dual>()
                .unwrap()
                .register_resource_checkpoint::<Dual>()
                .unwrap();
            app.register_fixed_checkpoint::<Dual>().err()
        } else {
            app.register_fixed_checkpoint::<Dual>()
                .unwrap()
                .register_fixed_checkpoint::<Dual>()
                .unwrap();
            app.register_resource_checkpoint::<Dual>().err()
        };
        assert!(
            matches!(error,Some(CheckpointRegistrationError::DescriptorKindConflict{key:"test.dual", existing, attempted}) if existing != attempted)
        );
        assert_eq!(app.fixed_checkpoint_keys().count(), 1);
    }
}

#[test]
fn update_display_frame_advances_presentation_without_mutating_fixed_clock() {
    use crate::{CoreStage, FixedTime, RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
    use nara_ecs::{DetectChanges, Res, ResMut};
    use std::time::Duration;

    #[derive(Resource, Default)]
    struct FixedChangedCount(u32);

    let mut app = App::new();
    app.init_resource::<FixedChangedCount>().unwrap();
    app.add_systems(
        CoreStage::Update,
        |fixed: Res<FixedTime>, mut count: ResMut<FixedChangedCount>| {
            if fixed.is_changed() {
                count.0 += 1;
            }
        },
    )
    .unwrap();
    let step = Duration::from_millis(16);
    app.step_fixed(step).unwrap();
    let fixed_before = app.capture_fixed_clock().unwrap();

    let display = app.update_display_frame(step, false).unwrap();
    assert_eq!(display.status.fixed_steps, 0);
    assert_eq!(display.status.real_delta, step);
    assert_eq!(display.status.virtual_delta, step);
    assert_eq!(app.capture_fixed_clock().unwrap(), fixed_before);
    assert_eq!(app.world().resource::<RealTime>().delta, step);
    assert_eq!(app.world().resource::<VirtualTime>().delta, step);
    assert_eq!(
        app.world()
            .resource::<RenderTime>()
            .fixed()
            .steps_this_frame(),
        0
    );
    assert_eq!(
        app.world().resource::<RenderTime>().fixed().delta(),
        Duration::ZERO
    );
    let changed_after_first = app.world().resource::<FixedChangedCount>().0;

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    let scaled = app.update_display_frame(step, false).unwrap();
    assert_eq!(scaled.status.fixed_steps, 0);
    assert_eq!(scaled.status.virtual_delta, Duration::from_millis(8));
    assert_eq!(app.capture_fixed_clock().unwrap(), fixed_before);
    assert_eq!(
        app.world().resource::<FixedChangedCount>().0,
        changed_after_first,
        "presentation frames must not mark FixedTime as changed"
    );

    // Sub-nanosecond fractional remainder accumulates across split display frames and pauses.
    let virtual_before_frac = app.world().resource::<VirtualTime>().elapsed;
    let half_a = app
        .update_display_frame(Duration::from_nanos(1), false)
        .unwrap();
    assert_eq!(half_a.status.virtual_delta, Duration::ZERO);
    let paused = app.update_display_frame(step, true).unwrap();
    assert_eq!(paused.status.fixed_steps, 0);
    assert_eq!(paused.status.virtual_delta, Duration::ZERO);
    assert!(paused.status.simulation_paused);
    let half_b = app
        .update_display_frame(Duration::from_nanos(1), false)
        .unwrap();
    assert_eq!(half_b.status.virtual_delta, Duration::from_nanos(1));
    assert_eq!(
        app.world().resource::<VirtualTime>().elapsed,
        virtual_before_frac + Duration::from_nanos(1)
    );
    assert_eq!(app.capture_fixed_clock().unwrap(), fixed_before);

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    let policy_paused = app.update_display_frame(step, false).unwrap();
    assert_eq!(policy_paused.status.fixed_steps, 0);
    assert_eq!(policy_paused.status.virtual_delta, Duration::ZERO);
    assert!(policy_paused.status.simulation_paused);
    assert_eq!(app.capture_fixed_clock().unwrap(), fixed_before);
    assert_eq!(
        app.world().resource::<FixedChangedCount>().0,
        changed_after_first
    );
}

#[test]
fn later_finalizer_cannot_remove_an_earlier_fixed_component() {
    #[derive(Component, Clone)]
    struct Late;
    impl FixedCheckpoint for Late {
        const KEY: &'static str = "test.z";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, _: &mut FixedBytes<'_>) {}
        fn capture_related_restore(_: &World, owners: &[Entity]) -> FixedComponentRestore {
            let owner = owners[0];
            Box::new(move |world, phase, _| {
                if phase == FixedRestorePhase::Finalize {
                    world.entity_mut(owner).remove::<Required>();
                }
                Ok(())
            })
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Late>()
        .unwrap()
        .register_fixed_checkpoint::<Required>()
        .unwrap();
    let owner = app.world_mut().unwrap().spawn((Required(42), Late)).id();
    let generation = app
        .world()
        .get_resource::<crate::FixedRestoreGeneration>()
        .copied();
    let snapshot = app.capture_fixed_timeline().unwrap();
    assert_eq!(
        app.restore_fixed_timeline(&snapshot),
        Err(FixedCheckpointError::ComponentRestoreMismatch {
            entity: owner,
            component: type_name::<Required>()
        })
    );
    assert!(app.is_checkpoint_tainted());
    assert_eq!(
        app.world()
            .get_resource::<crate::FixedRestoreGeneration>()
            .copied(),
        generation
    );
}

#[test]
fn verification_distinguishes_missing_optional_rows_from_lost_fixed_scope() {
    #[derive(Component, Clone)]
    struct Mixed(bool);
    impl FixedCheckpoint for Mixed {
        const KEY: &'static str = "test.mixed";
        fn fixed(&self) -> bool {
            self.0
        }
        fn same_fixed_state(&self, saved: &Self) -> bool {
            self.0 == saved.0
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.flag(self.0);
        }
        fn restore_missing(&self) -> Option<Self> {
            None
        }
        fn prune(&mut self) -> bool {
            self.0 = false;
            true
        }
        fn capture_related_restore(_: &World, owners: &[Entity]) -> FixedComponentRestore {
            let owner = owners[0];
            Box::new(move |world, phase, _| {
                if phase == FixedRestorePhase::Finalize
                    && let Some(mut row) = world.get_mut::<Mixed>(owner)
                {
                    row.0 = false;
                }
                Ok(())
            })
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Mixed>().unwrap();
    let owner = app.world_mut().unwrap().spawn(Mixed(true)).id();
    let saved = app.capture_fixed_timeline().unwrap();
    let extra = app.world_mut().unwrap().spawn(Mixed(true)).id();
    app.world_mut().unwrap().entity_mut(owner).remove::<Mixed>();
    app.restore_fixed_timeline(&saved).unwrap();
    assert!(app.world().get::<Mixed>(owner).is_none());
    assert!(!app.world().get::<Mixed>(extra).unwrap().fixed());
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(Mixed(true));
    assert_eq!(
        app.restore_fixed_timeline(&saved),
        Err(FixedCheckpointError::ComponentRestoreMismatch {
            entity: owner,
            component: type_name::<Mixed>()
        })
    );
    assert!(app.is_checkpoint_tainted());
}

#[derive(nara_ecs::bevy_ecs::message::Message, Clone)]
struct RollbackEvent;

fn verify_late_corruption(corrupt: fn(&mut World, Entity)) -> FixedCheckpointError {
    #[derive(Component, Clone)]
    struct Late(fn(&mut World, Entity));
    impl FixedCheckpoint for Late {
        const KEY: &'static str = "test.z";
        fn same_fixed_state(&self, _: &Self) -> bool {
            true
        }
        fn encode(&self, _: &World, _: Entity, _: &mut FixedBytes<'_>) {}
        fn capture_related_restore(world: &World, owners: &[Entity]) -> FixedComponentRestore {
            let owner = owners[0];
            let corrupt = world.get::<Self>(owner).unwrap().0;
            Box::new(move |world, phase, _| {
                if phase == FixedRestorePhase::Finalize {
                    corrupt(world, owner);
                }
                Ok(())
            })
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Required>()
        .unwrap()
        .register_resource_checkpoint::<Score>()
        .unwrap()
        .register_fixed_checkpoint::<Late>()
        .unwrap()
        .add_rollback_message::<RollbackEvent>()
        .unwrap()
        .init_resource::<Score>()
        .unwrap();
    app.world_mut()
        .unwrap()
        .spawn((Required(42), Late(corrupt)));
    let saved = app.capture_fixed_timeline().unwrap();
    let generation = app
        .world()
        .get_resource::<crate::FixedRestoreGeneration>()
        .copied();
    let error = app.restore_fixed_timeline(&saved).unwrap_err();
    assert!(app.is_checkpoint_tainted());
    assert_eq!(
        generation,
        app.world()
            .get_resource::<crate::FixedRestoreGeneration>()
            .copied()
    );
    assert_eq!(
        app.restore_fixed_timeline(&saved),
        Err(FixedCheckpointError::TaintedWorld)
    );
    error
}

#[test]
fn late_finalize_overwriting_fixed_value_taints_restore() {
    let error =
        verify_late_corruption(|world, owner| world.get_mut::<Required>(owner).unwrap().0 = 99);
    assert!(matches!(
        error,
        FixedCheckpointError::ComponentRestoreMismatch { .. }
    ));
}

#[test]
fn late_finalize_removing_required_resource_taints_restore() {
    let error = verify_late_corruption(|world, _| {
        world.remove_resource::<Score>();
    });
    assert!(matches!(
        error,
        FixedCheckpointError::ResourceRestoreMismatch { .. }
    ));
}

#[test]
fn late_finalize_removing_rollback_log_taints_restore() {
    for corrupt in [
        (|world: &mut World, _| {
            world.remove_resource::<crate::FixedEventLog<RollbackEvent>>();
        }) as fn(&mut World, Entity),
        |world, _| {
            world.remove_resource::<nara_ecs::bevy_ecs::message::Messages<RollbackEvent>>();
        },
    ] {
        assert!(matches!(
            verify_late_corruption(corrupt),
            FixedCheckpointError::MissingMessageBuffer { .. }
        ));
    }
}

#[test]
fn late_finalize_breaking_resource_contract_taints_restore() {
    let error = verify_late_corruption(|world, _| world.resource_mut::<Score>().reject = true);
    assert!(matches!(
        error,
        FixedCheckpointError::ResourceRestoreMismatch { .. }
    ));
}

#[test]
fn late_finalize_replacing_log_from_a_different_tick_taints_restore() {
    let error = verify_late_corruption(|world, _| {
        let mut other = App::new();
        other.add_rollback_message::<RollbackEvent>().unwrap();
        other
            .step_fixed(crate::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        world.insert_resource(
            other
                .world()
                .resource::<crate::FixedEventLog<RollbackEvent>>()
                .clone(),
        );
    });
    assert!(matches!(
        error,
        FixedCheckpointError::InvalidClockSnapshot(_)
    ));
}

#[test]
fn capture_clones_each_owner_once_and_checks_clocks_first() {
    #[derive(Component)]
    struct Counted(Arc<AtomicUsize>);
    impl Clone for Counted {
        fn clone(&self) -> Self {
            self.0.fetch_add(1, Ordering::Relaxed);
            Self(self.0.clone())
        }
    }
    impl FixedCheckpoint for Counted {
        const KEY: &'static str = "test.clone-count";
        fn encode(&self, _: &World, _: Entity, _: &mut FixedBytes<'_>) {}
        fn same_fixed_state(&self, saved: &Self) -> bool {
            Arc::ptr_eq(&self.0, &saved.0)
        }
    }
    let mut app = App::new();
    app.register_fixed_checkpoint::<Counted>().unwrap();
    let counts = [Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0))];
    for count in &counts {
        app.world_mut().unwrap().spawn(Counted(count.clone()));
    }
    let time = app
        .world_mut()
        .unwrap()
        .remove_resource::<crate::FixedTime>()
        .unwrap();
    assert_eq!(
        app.capture_fixed_timeline().err(),
        Some(FixedCheckpointError::MissingClock)
    );
    app.insert_resource(time).unwrap();
    let settings = app
        .world_mut()
        .unwrap()
        .remove_resource::<crate::RuntimeTimeSettings>()
        .unwrap();
    assert!(matches!(
        app.capture_fixed_timeline(),
        Err(FixedCheckpointError::ResourceCaptureFailed { .. })
    ));
    app.insert_resource(settings).unwrap();
    let snapshot = app.capture_fixed_timeline().unwrap();
    app.restore_fixed_timeline(&snapshot).unwrap();
    for count in counts {
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn late_registration_rejects_before_any_writes_without_taint() {
    #[derive(Clone, nara_ecs::bevy_ecs::message::Message)]
    struct Late;
    for message in [false, true] {
        let mut app = App::new();
        if message {
            app.add_fixed_message::<Late>().unwrap();
        }
        let old = app.capture_fixed_timeline().unwrap();
        if message {
            app.add_rollback_message::<Late>().unwrap();
        } else {
            app.register_fixed_checkpoint::<Conflict>().unwrap();
        }
        app.step_fixed_simulation(crate::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        let current = app.capture_fixed_timeline().unwrap();
        assert_eq!(
            app.restore_fixed_timeline(&old),
            Err(FixedCheckpointError::RegistrationsChanged)
        );
        assert_eq!(app.world().resource::<crate::FixedTime>().tick(), 1);
        assert!(!app.is_checkpoint_tainted());
        app.restore_fixed_timeline(&current).unwrap();
    }
}

#[test]
fn panicking_restore_prune_or_verify_taints_world_fail_closed() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[derive(Component, Clone)]
    struct PanicOnPrune(u32);
    impl FixedCheckpoint for PanicOnPrune {
        const KEY: &'static str = "test.panic_on_prune";
        fn same_fixed_state(&self, saved: &Self) -> bool {
            self.0 == saved.0
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.u64(u64::from(self.0));
        }
        fn prune(&mut self) -> bool {
            panic!("simulated panic during Prune phase");
        }
    }

    #[derive(Component, Clone)]
    struct PanicOnVerify {
        value: u32,
        calls: Arc<AtomicUsize>,
    }
    impl FixedCheckpoint for PanicOnVerify {
        const KEY: &'static str = "test.panic_on_verify";
        fn same_fixed_state(&self, saved: &Self) -> bool {
            // 1st call happens in Write; 2nd call happens in post-restore verify.
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            if n == 1 {
                panic!("simulated panic during post-restore verify");
            }
            self.value == saved.value
        }
        fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
            out.u64(u64::from(self.value));
        }
    }

    // Case 1: panic during FixedRestorePhase::Prune leaves world fail-closed tainted.
    {
        let mut app = App::new();
        app.register_fixed_checkpoint::<PanicOnPrune>().unwrap();
        app.world_mut().unwrap().spawn(PanicOnPrune(1));
        let snapshot = app.capture_fixed_timeline().unwrap();
        app.step_fixed_simulation(crate::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        app.world_mut().unwrap().spawn(PanicOnPrune(2));
        let unwound = catch_unwind(AssertUnwindSafe(|| app.restore_fixed_timeline(&snapshot)));
        assert!(unwound.is_err());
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

    // Case 2: panic during post-restore verify pass leaves world fail-closed tainted.
    {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut app = App::new();
        app.register_fixed_checkpoint::<PanicOnVerify>().unwrap();
        let owner = app
            .world_mut()
            .unwrap()
            .spawn(PanicOnVerify {
                value: 1,
                calls: calls.clone(),
            })
            .id();
        let snapshot = app.capture_fixed_timeline().unwrap();
        app.step_fixed_simulation(crate::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<PanicOnVerify>(owner)
            .unwrap()
            .value = 99;
        let unwound = catch_unwind(AssertUnwindSafe(|| app.restore_fixed_timeline(&snapshot)));
        assert!(unwound.is_err());
        // Confirm Write ran (1st call) and verify triggered the panic (2nd call).
        assert_eq!(calls.load(Ordering::Relaxed), 2);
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
}
