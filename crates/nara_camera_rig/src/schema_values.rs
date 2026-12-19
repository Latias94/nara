//! The scene, animation and rendering crates also install app services. Schema-only
//! builds need just these persisted values. Runtime tests compare their field shapes.

#[cfg(feature = "3d")]
pub(super) use nara_animation::PoseEntity3d;
#[cfg(feature = "3d")]
pub(super) use nara_render_data::Projection3d;
#[cfg(any(feature = "2d", feature = "3d"))]
pub(super) use nara_scene::Easing;
#[cfg(not(any(feature = "2d", feature = "3d")))]
pub(super) use wire::Easing;
#[cfg(all(feature = "schema-3d", not(feature = "3d")))]
pub(super) use wire::{PoseEntity3d, Projection3d};

mod wire {
    #[cfg(any(test, not(any(feature = "2d", feature = "3d"))))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, nara_reflect::SchemaValue)]
    pub enum Easing {
        #[schema(discriminant = 0)]
        Step,
        #[schema(discriminant = 1)]
        Linear,
        #[schema(discriminant = 2)]
        QuadIn,
        #[schema(discriminant = 3)]
        QuadOut,
        #[schema(discriminant = 4)]
        QuadInOut,
        #[schema(discriminant = 5)]
        CubicIn,
        #[schema(discriminant = 6)]
        CubicOut,
        #[schema(discriminant = 7)]
        CubicInOut,
        #[schema(discriminant = 8)]
        SineIn,
        #[schema(discriminant = 9)]
        SineOut,
        #[schema(discriminant = 10)]
        SineInOut,
        #[schema(discriminant = 11)]
        ExpoIn,
        #[schema(discriminant = 12)]
        ExpoOut,
        #[schema(discriminant = 13)]
        ExpoInOut,
        #[schema(discriminant = 14)]
        BackIn,
        #[schema(discriminant = 15)]
        BackOut,
        #[schema(discriminant = 16)]
        BackInOut,
        #[schema(discriminant = 17)]
        ElasticIn,
        #[schema(discriminant = 18)]
        ElasticOut,
        #[schema(discriminant = 19)]
        ElasticInOut,
        #[schema(discriminant = 20)]
        BounceIn,
        #[schema(discriminant = 21)]
        BounceOut,
        #[schema(discriminant = 22)]
        BounceInOut,
    }

    #[cfg(all(feature = "schema-3d", any(test, not(feature = "3d"))))]
    #[derive(Debug, Clone, Copy, PartialEq, nara_reflect::SchemaValue)]
    pub enum Projection3d {
        #[schema(discriminant = 0)]
        Perspective {
            fov_y: f32,
            near: f32,
            far: Option<f32>,
        },
        #[schema(discriminant = 1)]
        Orthographic {
            viewport_height: f32,
            near: f32,
            far: f32,
        },
    }

    #[cfg(all(feature = "schema-3d", any(test, not(feature = "3d"))))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, nara_reflect::SchemaValue)]
    pub struct PoseEntity3d {
        pub scene: Option<nara_core::EntityUuid>,
    }
}

#[cfg(all(test, any(feature = "2d", feature = "3d")))]
#[test]
fn persisted_shapes_match_runtime_types() {
    use nara_reflect::SchemaValue;

    assert_eq!(
        wire::Easing::value_shape().unwrap(),
        Easing::value_shape().unwrap()
    );
    #[cfg(feature = "3d")]
    {
        assert_eq!(
            wire::Projection3d::value_shape().unwrap(),
            Projection3d::value_shape().unwrap()
        );
        assert_eq!(
            wire::PoseEntity3d::value_shape().unwrap(),
            PoseEntity3d::value_shape().unwrap()
        );
    }
}
