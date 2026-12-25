use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, Schema, TypeSchema};

use super::{Spline2d, Spline3d};

mod wire {
    use glam::{Vec2, Vec3};
    use nara_reflect::SchemaValue;

    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
    pub(super) enum CatmullRomKind {
        #[default]
        #[schema(discriminant = 0)]
        Centripetal,
        #[schema(discriminant = 1)]
        Uniform,
        #[schema(discriminant = 2)]
        Chordal,
    }

    #[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
    pub(super) struct BezierKnot2d {
        pub(super) position: Vec2,
        pub(super) handle_in: Vec2,
        pub(super) handle_out: Vec2,
    }

    #[derive(Debug, Clone, PartialEq, SchemaValue)]
    pub(super) enum SplineDef2d {
        #[schema(discriminant = 0)]
        CatmullRom {
            points: Vec<Vec2>,
            kind: CatmullRomKind,
            closed: bool,
        },
        #[schema(discriminant = 1)]
        Bezier {
            knots: Vec<BezierKnot2d>,
            closed: bool,
        },
    }

    #[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
    pub(super) struct BezierKnot3d {
        pub(super) position: Vec3,
        pub(super) handle_in: Vec3,
        pub(super) handle_out: Vec3,
    }

    #[derive(Debug, Clone, PartialEq, SchemaValue)]
    pub(super) enum SplineDef3d {
        #[schema(discriminant = 0)]
        CatmullRom {
            points: Vec<Vec3>,
            kind: CatmullRomKind,
            closed: bool,
            up_hint: Option<Vec3>,
        },
        #[schema(discriminant = 1)]
        Bezier {
            knots: Vec<BezierKnot3d>,
            closed: bool,
            up_hint: Option<Vec3>,
        },
    }

    impl From<nara_core::spline::CatmullRomKind> for CatmullRomKind {
        fn from(kind: nara_core::spline::CatmullRomKind) -> Self {
            match kind {
                nara_core::spline::CatmullRomKind::Centripetal => Self::Centripetal,
                nara_core::spline::CatmullRomKind::Uniform => Self::Uniform,
                nara_core::spline::CatmullRomKind::Chordal => Self::Chordal,
            }
        }
    }

    impl From<CatmullRomKind> for nara_core::spline::CatmullRomKind {
        fn from(kind: CatmullRomKind) -> Self {
            match kind {
                CatmullRomKind::Centripetal => Self::Centripetal,
                CatmullRomKind::Uniform => Self::Uniform,
                CatmullRomKind::Chordal => Self::Chordal,
            }
        }
    }

    impl From<nara_core::spline::BezierKnot2d> for BezierKnot2d {
        fn from(knot: nara_core::spline::BezierKnot2d) -> Self {
            Self {
                position: knot.position,
                handle_in: knot.handle_in,
                handle_out: knot.handle_out,
            }
        }
    }

    impl From<BezierKnot2d> for nara_core::spline::BezierKnot2d {
        fn from(knot: BezierKnot2d) -> Self {
            Self {
                position: knot.position,
                handle_in: knot.handle_in,
                handle_out: knot.handle_out,
            }
        }
    }

    impl From<&nara_core::spline::SplineDef2d> for SplineDef2d {
        fn from(definition: &nara_core::spline::SplineDef2d) -> Self {
            match definition {
                nara_core::spline::SplineDef2d::CatmullRom {
                    points,
                    kind,
                    closed,
                } => Self::CatmullRom {
                    points: points.clone(),
                    kind: (*kind).into(),
                    closed: *closed,
                },
                nara_core::spline::SplineDef2d::Bezier { knots, closed } => Self::Bezier {
                    knots: knots.iter().copied().map(Into::into).collect(),
                    closed: *closed,
                },
            }
        }
    }

    impl From<SplineDef2d> for nara_core::spline::SplineDef2d {
        fn from(definition: SplineDef2d) -> Self {
            match definition {
                SplineDef2d::CatmullRom {
                    points,
                    kind,
                    closed,
                } => Self::CatmullRom {
                    points,
                    kind: kind.into(),
                    closed,
                },
                SplineDef2d::Bezier { knots, closed } => Self::Bezier {
                    knots: knots.into_iter().map(Into::into).collect(),
                    closed,
                },
            }
        }
    }

    impl From<nara_core::spline::BezierKnot3d> for BezierKnot3d {
        fn from(knot: nara_core::spline::BezierKnot3d) -> Self {
            Self {
                position: knot.position,
                handle_in: knot.handle_in,
                handle_out: knot.handle_out,
            }
        }
    }

    impl From<BezierKnot3d> for nara_core::spline::BezierKnot3d {
        fn from(knot: BezierKnot3d) -> Self {
            Self {
                position: knot.position,
                handle_in: knot.handle_in,
                handle_out: knot.handle_out,
            }
        }
    }

    impl From<&nara_core::spline::SplineDef3d> for SplineDef3d {
        fn from(definition: &nara_core::spline::SplineDef3d) -> Self {
            match definition {
                nara_core::spline::SplineDef3d::CatmullRom {
                    points,
                    kind,
                    closed,
                    up_hint,
                } => Self::CatmullRom {
                    points: points.clone(),
                    kind: (*kind).into(),
                    closed: *closed,
                    up_hint: *up_hint,
                },
                nara_core::spline::SplineDef3d::Bezier {
                    knots,
                    closed,
                    up_hint,
                } => Self::Bezier {
                    knots: knots.iter().copied().map(Into::into).collect(),
                    closed: *closed,
                    up_hint: *up_hint,
                },
            }
        }
    }

    impl From<SplineDef3d> for nara_core::spline::SplineDef3d {
        fn from(definition: SplineDef3d) -> Self {
            match definition {
                SplineDef3d::CatmullRom {
                    points,
                    kind,
                    closed,
                    up_hint,
                } => Self::CatmullRom {
                    points,
                    kind: kind.into(),
                    closed,
                    up_hint,
                },
                SplineDef3d::Bezier {
                    knots,
                    closed,
                    up_hint,
                } => Self::Bezier {
                    knots: knots.into_iter().map(Into::into).collect(),
                    closed,
                    up_hint,
                },
            }
        }
    }
}

macro_rules! spline_schema {
    ($spline:ident, $core_definition:ty, $definition:ty, $codec:ident, $id:literal, $alias:literal) => {
        #[derive(Schema)]
        #[schema(id = $id, version = 1, alias = $alias, group = "Spatial", default, authoring_initial, validate = Self::validate)]
        struct $codec {
            definition: $definition,
        }

        impl Default for $codec {
            fn default() -> Self {
                Self {
                    definition: $spline::default().definition().into(),
                }
            }
        }

        impl $codec {
            fn validate(&self) -> Result<(), ComponentCodecError> {
                Self {
                    definition: self.definition.clone(),
                }
                .into_spline()
                .map(|_| ())
            }

            fn into_spline(self) -> Result<$spline, ComponentCodecError> {
                let definition: $core_definition = self.definition.into();
                $spline::try_from(definition)
                    .map_err(|error| ComponentCodecError::Message(error.to_string()))
            }
        }

        impl Schema for $spline {
            const COMPONENT_ID: &'static str = $id;

            fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
                $codec::type_schema()
            }

            fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
                $codec::decode_component(value)?.into_spline()
            }

            fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
                $codec {
                    definition: self.definition().into(),
                }
                .encode_component()
            }

            nara_reflect::__schema_postcard_methods! {
                fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
                    $codec { definition: self.definition().into() }.encode_postcard()
                }

                fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
                    $codec::decode_postcard(bytes)?.into_spline()
                }

                fn encode_postcard_with_limits(&self, limits: nara_reflect::PostcardLimits) -> Result<Vec<u8>, ComponentCodecError> {
                    $codec { definition: self.definition().into() }.encode_postcard_with_limits(limits)
                }

                fn decode_postcard_with_limits(bytes: &[u8], limits: nara_reflect::PostcardLimits) -> Result<Self, ComponentCodecError> {
                    $codec::decode_postcard_with_limits(bytes, limits)?.into_spline()
                }

                fn visit_postcard_references(
                    &self, _: &mut dyn FnMut(nara_reflect::PostcardReference),
                ) -> Result<(), ComponentCodecError> {
                    Ok(())
                }
            }
        }
    };
}

spline_schema!(
    Spline2d,
    super::SplineDef2d,
    wire::SplineDef2d,
    Spline2dCodec,
    "nara.Spline2d",
    "Spline2d"
);
spline_schema!(
    Spline3d,
    super::SplineDef3d,
    wire::SplineDef3d,
    Spline3dCodec,
    "nara.Spline3d",
    "Spline3d"
);

#[cfg(all(test, feature = "cooked"))]
#[test]
fn spline_postcard_limits_match_derived_codecs() {
    fn check<S: Schema + Default + PartialEq + std::fmt::Debug, C: Schema + Default>() {
        let tight = nara_reflect::PostcardLimits::new(1);
        let exact = nara_reflect::PostcardLimits::new(2);
        let spline = S::default();
        let codec = C::default();
        let bytes = codec.encode_postcard_with_limits(exact).unwrap();
        assert_eq!(spline.encode_postcard_with_limits(exact).unwrap(), bytes);
        assert_eq!(
            S::decode_postcard_with_limits(&bytes, exact).unwrap(),
            spline
        );
        assert_eq!(
            spline.encode_postcard_with_limits(tight).unwrap_err(),
            codec.encode_postcard_with_limits(tight).unwrap_err()
        );
        assert_eq!(
            S::decode_postcard_with_limits(&bytes, tight).unwrap_err(),
            C::decode_postcard_with_limits(&bytes, tight).err().unwrap()
        );
    }
    check::<Spline2d, Spline2dCodec>();
    check::<Spline3d, Spline3dCodec>();
}
