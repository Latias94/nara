#![no_implicit_prelude]

use ::nara_ecs::{Bundle, Component, Entity, EntityEvent, Event, Message, Resource, World};

struct Option;
struct Result;
struct Vec;
struct Default;

trait Shadow {
    fn chain(&self, _: impl ::core::iter::Iterator) {}
    fn clone(&self) {}
}
impl<T> Shadow for T {}

#[derive(Component)]
struct First(u32);
#[derive(Component)]
struct Second(u32);

#[derive(Bundle)]
struct Pair<__T: Component, __F: Component> {
    r#type: __T,
    other: __F,
    #[bundle(ignore)]
    ignored: u8,
}

#[test]
fn bundle_round_trips_in_order_with_shadowed_traits_and_generics() {
    (Option, Result, Vec, Default).chain(::core::iter::empty::<()>());
    Shadow::clone(&First(0));
    let mut world = World::new();
    let mut entity = world.spawn(Pair {
        r#type: First(3),
        other: Second(5),
        ignored: 8,
    });
    let pair = entity.take::<Pair<First, Second>>().unwrap();
    ::core::assert_eq!((pair.r#type.0, pair.other.0, pair.ignored), (3, 5, 0));
}

#[derive(Message)]
struct Damage<T>(T);

#[derive(EntityEvent)]
#[nara_ecs(crate = ::nara_ecs)]
#[entity_event(auto_propagate)]
struct Hit {
    r#entity: Entity,
}

#[derive(Resource)]
struct Score;
#[derive(Event)]
struct Start;

#[derive(
    ::core::clone::Clone,
    ::core::fmt::Debug,
    ::core::cmp::PartialEq,
    ::core::cmp::Eq,
    ::core::hash::Hash,
    ::nara_ecs::ScheduleLabel,
    ::nara_ecs::SystemSet,
)]
struct Label;

#[test]
fn facade_derives_work_without_the_prelude() {
    fn message<T: Message>(_: T) {}
    message(Damage(7));
    let mut world = World::new();
    world.insert_resource(Score);
    world.trigger(Start);
    let entity = world.spawn_empty().id();
    ::core::assert_eq!(Hit { r#entity }.event_target(), entity);
    let _ = ::nara_ecs::Schedule::new(Label);
}

mod params {
    use ::nara_ecs::{Local, SystemParam};

    #[derive(SystemParam)]
    #[system_param(builder)]
    pub struct Named<'s> {
        #[system_param(validation_message = ::core::concat!("bad", " value"),)]
        pub value: Local<'s, u32>,
    }

    #[derive(SystemParam)]
    #[system_param(builder)]
    pub struct Tuple<'s>(pub(super) Local<'s, u32>);
}

#[test]
fn builders_preserve_named_and_tuple_field_visibility_across_modules() {
    use ::nara_ecs::bevy_ecs::system::{LocalBuilder, RunSystemOnce, SystemParamBuilder};
    let mut world = World::new();
    let system = (
        params::NamedBuilder {
            value: LocalBuilder(3_u32),
        },
        params::TupleBuilder(LocalBuilder(4_u32)),
    )
        .build_state(&mut world)
        .build_system(|a: params::Named, b: params::Tuple| *a.value + *b.0);
    ::core::assert_eq!(world.run_system_once(system).unwrap(), 7);
}

#[test]
fn inclusive_query_reads_builtin_and_multiple_custom_disabled_entities() {
    use ::nara_ecs::bevy_ecs::system::RunSystemOnce;
    #[derive(Component)]
    struct HiddenA;
    #[derive(Component)]
    struct HiddenB;
    #[derive(Component)]
    struct Tag(u32);

    let mut world = World::new();
    world.register_disabling_component::<HiddenA>();
    world.register_disabling_component::<HiddenB>();
    let live = world.spawn(Tag(1)).id();
    let disabled = world.spawn((Tag(2), ::nara_ecs::Disabled)).id();
    let hidden_a = world.spawn((Tag(3), HiddenA)).id();
    let hidden_b = world.spawn((Tag(4), HiddenB)).id();

    let (default_count, inclusive_sum) = world
        .run_system_once(
            move |standard: ::nara_ecs::Query<&Tag>,
                  inclusive: ::nara_ecs::InclusiveQuery<&Tag>| {
                let sum = inclusive.get(live).unwrap().0
                    + inclusive.get(disabled).unwrap().0
                    + inclusive.get(hidden_a).unwrap().0
                    + inclusive.get(hidden_b).unwrap().0;
                (standard.count(), sum)
            },
        )
        .unwrap();
    ::core::assert_eq!(default_count, 1);
    ::core::assert_eq!(inclusive_sum, 10);
}
