//! Exercise derives through the same public ECS and Postcard features as the motor.
use nara_ecs::{
    bevy_ecs::{
        system::{
            Deferred, ParamBuilder, SystemBuffer, SystemMeta, SystemParamBuilder, SystemState,
        },
        world::{DeferredWorld, FromWorld},
    },
    prelude::*,
};
use nara_reflect::SchemaValue;

type A = u32;
#[derive(SchemaValue)]
struct ReadValue {
    count: A,
}

#[derive(Default, Resource)]
struct Order(Vec<usize>);
struct Marker<const N: usize> {
    index: usize,
}
impl<const N: usize> FromWorld for Marker<N> {
    fn from_world(world: &mut World) -> Self {
        world.resource_mut::<Order>().0.push(N);
        Self { index: N }
    }
}
impl<const N: usize> SystemBuffer for Marker<N> {
    fn queue(&mut self, _: &SystemMeta, mut world: DeferredWorld) {
        world.resource_mut::<Order>().0.push(self.index);
    }
}

macro_rules! lifecycle {
    ($test:ident, $($index:tt),+) => {
        #[test]
        fn $test() {
            #[derive(SystemParam)]
            #[system_param(builder)]
            struct Fields<'s>($(Deferred<'s, Marker<$index>>,)+);
            let mut world = World::new();
            world.init_resource::<Order>();
            let check = |world: &mut World| {
                assert_eq!(std::mem::take(&mut world.resource_mut::<Order>().0), [$($index),+]);
            };
            let mut state = SystemState::<Fields>::new(&mut world);
            check(&mut world);
            let params = state.get(&world).unwrap();
            assert_eq!([$(params.$index.index),+], [$($index),+]);
            state.apply(&mut world);
            check(&mut world);
            let builder = FieldsBuilder($(ParamBuilder::of::<Deferred<Marker<$index>>>()),+);
            let mut built = builder.build(&mut world);
            check(&mut world);
            Fields::queue(&mut built, state.meta(), (&mut world).into());
            check(&mut world);
        }
    };
}
lifecycle!(
    fields_16, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
);
lifecycle!(
    fields_17, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16
);
lifecycle!(
    fields_32, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
    23, 24, 25, 26, 27, 28, 29, 30, 31
);
lifecycle!(
    fields_33, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
    23, 24, 25, 26, 27, 28, 29, 30, 31, 32
);

#[test]
fn fetch_lifetime_predicates_and_user_codec_names_resolve() {
    trait Fetch<'s> {}
    impl Fetch<'_> for u32 {}
    #[derive(SystemParam)]
    #[system_param(builder)]
    struct Scratch<'s, T>(Local<'s, T>)
    where
        T: Send + FromWorld + 'static + 's + Fetch<'s>;
    let mut world = World::new();
    let mut state: SystemState<Scratch<u32>> =
        ScratchBuilder(ParamBuilder::local::<u32>()).build_state(&mut world);
    assert_eq!(*state.get(&world).unwrap().0, 0);
    assert!(ReadValue { count: 3 }.encode().is_ok());
}
