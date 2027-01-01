use nara_ecs::{bevy_ecs, prelude::*};

#[derive(Component)]
struct Value(u32);

#[derive(Bundle)]
struct Values {
    value: Value,
}

#[derive(Default, Resource)]
struct Total(u32);

#[derive(SystemParam)]
struct Accumulate<'w, 's> {
    values: Query<'w, 's, &'static Value>,
    total: ResMut<'w, Total>,
    calls: Local<'s, u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, ScheduleLabel)]
struct Tick;

#[derive(Clone, Debug, PartialEq, Eq, Hash, SystemSet)]
struct Accumulation;

fn accumulate(mut params: Accumulate) {
    *params.calls += 1;
    params.total.0 += params.values.iter().map(|value| value.0).sum::<u32>() * *params.calls;
}

#[test]
fn ordinary_authoring_and_bevy_ecs_share_the_native_system_model() {
    let mut world: World = bevy_ecs::world::World::new();
    world.init_resource::<Total>();
    world.spawn(Values { value: Value(3) });

    let mut schedule: Schedule = bevy_ecs::schedule::Schedule::new(Tick);
    schedule.add_systems(accumulate.in_set(Accumulation));
    schedule.run(&mut world);
    schedule.run(&mut world);

    let native_total: bevy_ecs::change_detection::Ref<Total> = world.resource_ref::<Total>();
    assert_eq!(native_total.0, 9);
}

#[test]
fn nested_bundle_applies_child_effect_once() {
    use bevy_ecs::{
        hierarchy::{ChildOf, Children},
        spawn::{SpawnOneRelated, SpawnRelated},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    #[derive(Component)]
    struct CountDrop(Arc<AtomicUsize>);
    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    #[derive(Bundle)]
    #[bundle(ignore_from_components)]
    struct Family {
        parent: Value,
        #[bundle(ignore)]
        ignored: CountDrop,
        child: SpawnOneRelated<ChildOf, CountDrop>,
    }
    let mut world = World::new();
    let ignored = Arc::new(AtomicUsize::new(0));
    let child = Arc::new(AtomicUsize::new(0));
    let parent = world
        .spawn(Family {
            parent: Value(1),
            ignored: CountDrop(ignored.clone()),
            child: Children::spawn_one(CountDrop(child.clone())),
        })
        .id();
    assert_eq!(ignored.load(Ordering::SeqCst), 1);
    let children = world.get::<Children>(parent).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(world.get::<ChildOf>(children[0]).unwrap().parent(), parent);
    assert_eq!(child.load(Ordering::SeqCst), 0);
    world.despawn(parent);
    assert_eq!(child.load(Ordering::SeqCst), 1);
}

#[test]
fn bundle_reserves_raw_and_suffixed_generic_names() {
    #[derive(Bundle)]
    struct Raw<r#__T: Component, __TX: Component, r#__F: Component>(r#__T, __TX, r#__F);
    #[derive(Component)]
    struct A;
    #[derive(Component)]
    struct B;
    let mut world = World::new();
    let mut entity = world.spawn(Raw(Value(4), A, B));
    assert_eq!(entity.take::<Raw<Value, A, B>>().unwrap().0.0, 4);
}

#[test]
fn read_only_params_do_not_capture_unused_fetch_lifetimes() {
    use bevy_ecs::system::ReadOnlySystemParam;
    trait Bound<'a> {}
    impl Bound<'_> for Total {}
    #[derive(SystemParam)]
    struct Read<'w, T: Resource + for<'s> Bound<'s>> {
        _read: Res<'w, T>,
    }
    #[derive(SystemParam)]
    struct State<'s, T: Resource + Default + for<'w> Bound<'w>> {
        _state: Local<'s, T>,
    }
    #[derive(SystemParam)]
    struct Both<'w, 's, T: Resource + Default + for<'a> Bound<'a>> {
        _read: Res<'w, T>,
        _state: Local<'s, T>,
    }
    fn check<P: ReadOnlySystemParam>() {}
    check::<Read<Total>>();
    check::<State<Total>>();
    check::<Both<Total>>();
}

#[test]
fn wide_effect_free_bundle_remains_batchable() {
    #[derive(Bundle, Default)]
    struct Wide(
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
        (),
    );
    let mut world = World::new();
    assert_eq!(world.spawn_batch([Wide::default()]).count(), 1);
}
