//! The scene, animation and rendering crates also install app services. Schema-only
//! builds need just these persisted values. Runtime tests compare their field shapes.

#[cfg(feature = "3d")]
pub(super) use nara_animation::PoseEntity3d;
#[cfg(feature = "runtime")]
pub(super) use nara_render_data::CameraProjection;
#[cfg(feature = "runtime")]
pub(super) use nara_scene::Easing;
#[cfg(not(feature = "runtime"))]
pub(super) use wire::CameraProjection;
#[cfg(not(feature = "runtime"))]
pub(super) use wire::Easing;
#[cfg(not(feature = "3d"))]
pub(super) use wire::PoseEntity3d;

mod wire {
    #[cfg(any(test, not(feature = "runtime")))]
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

    #[cfg(any(test, not(feature = "runtime")))]
    #[derive(Debug, Clone, Copy, PartialEq, nara_reflect::SchemaValue)]
    pub enum CameraProjection {
        #[schema(discriminant = 0)]
        Perspective {
            fov_y: f32,
            near: f32,
            far: Option<f32>,
        },
        #[schema(discriminant = 1)]
        Orthographic {
            height: f32,
            zoom: f32,
            near: f32,
            far: f32,
        },
    }

    #[cfg(any(test, not(feature = "3d")))]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, nara_reflect::SchemaValue)]
    pub struct PoseEntity3d {
        pub scene: Option<nara_core::EntityUuid>,
    }
}

#[cfg(all(feature = "runtime", not(feature = "3d")))]
impl PoseEntity3d {
    pub(crate) fn live_entity(self) -> Option<nara_ecs::Entity> {
        None
    }
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;
    use nara_reflect::{Schema, SchemaValue};
    macro_rules! compare {
        ($wire:ty,$live:ty,$a:expr,$b:expr) => {{
            macro_rules! encoded {
                ($ty:ty,$value:expr) => {{
                    #[derive(Schema)]
                    #[schema(id = "test.Parity", version = 1, group = "Parity")]
                    struct Probe {
                        value: $ty,
                    }
                    (
                        Probe::type_schema().unwrap(),
                        Probe { value: $value }.encode_postcard().unwrap(),
                    )
                }};
            }
            assert_eq!(
                <$wire>::value_shape().unwrap(),
                <$live>::value_shape().unwrap()
            );
            let (a, left) = encoded!($wire, $a);
            let (b, right) = encoded!($live, $b);
            assert_eq!(a.schema_hash(), b.schema_hash(), "{a:?} != {b:?}");
            assert_eq!(a.postcard_schema_hash(), b.postcard_schema_hash());
            assert_eq!(left, right);
        }};
    }
    #[test]
    fn easing_wire_parity() {
        macro_rules! variants {($($v:ident),*)=>{[$((wire::Easing::$v,Easing::$v)),*]};}
        for (a, b) in variants!(
            Step,
            Linear,
            QuadIn,
            QuadOut,
            QuadInOut,
            CubicIn,
            CubicOut,
            CubicInOut,
            SineIn,
            SineOut,
            SineInOut,
            ExpoIn,
            ExpoOut,
            ExpoInOut,
            BackIn,
            BackOut,
            BackInOut,
            ElasticIn,
            ElasticOut,
            ElasticInOut,
            BounceIn,
            BounceOut,
            BounceInOut
        ) {
            compare!(wire::Easing, Easing, a, b)
        }
    }
    #[test]
    fn projection_wire_parity() {
        for far in [None, Some(110.)] {
            compare!(
                wire::CameraProjection,
                CameraProjection,
                wire::CameraProjection::Perspective {
                    fov_y: 1.,
                    near: 0.1,
                    far
                },
                CameraProjection::Perspective {
                    fov_y: 1.,
                    near: 0.1,
                    far
                }
            )
        }
        compare!(
            wire::CameraProjection,
            CameraProjection,
            wire::CameraProjection::Orthographic {
                height: 420.,
                zoom: 2.,
                near: 0.,
                far: 1000.
            },
            CameraProjection::Orthographic {
                height: 420.,
                zoom: 2.,
                near: 0.,
                far: 1000.
            }
        );
    }
    #[test]
    fn pose_reference_wire_bytes() {
        let id: nara_core::EntityUuid = "01234567-89ab-4def-8abc-0123456789ab".parse().unwrap();
        for scene in [None, Some(id)] {
            let a = wire::PoseEntity3d { scene };
            let bytes = a.encode_value_postcard().unwrap();
            assert_eq!(bytes[0], u8::from(scene.is_some()));
            assert_eq!(
                wire::PoseEntity3d::decode_value_postcard(&bytes).unwrap(),
                a
            );
            #[cfg(feature = "3d")]
            compare!(
                wire::PoseEntity3d,
                PoseEntity3d,
                a,
                scene.map(PoseEntity3d::from).unwrap_or_default()
            );
        }
    }
}
