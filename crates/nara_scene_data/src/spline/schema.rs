use nara_reflect::{ComponentCodecError, ComponentValue, ComponentValueRef, Schema, TypeSchema};

use super::{Spline2d, Spline3d, SplineDef2d, SplineDef3d};

macro_rules! spline_schema {
    ($spline:ident, $definition:ty, $codec:ident, $id:literal, $alias:literal) => {
        #[derive(Schema)]
        #[schema(id = $id, version = 1, alias = $alias, group = "Spatial", default, authoring_initial, validate = Self::validate)]
        struct $codec {
            definition: $definition,
        }

        impl Default for $codec {
            fn default() -> Self {
                Self {
                    definition: $spline::default().definition().clone(),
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
                $spline::try_from(self.definition)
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
                    definition: self.definition().clone(),
                }
                .encode_component()
            }

            nara_reflect::__schema_postcard_methods! {
                fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
                    $codec { definition: self.definition().clone() }.encode_postcard()
                }

                fn decode_postcard(bytes: &[u8]) -> Result<Self, ComponentCodecError> {
                    $codec::decode_postcard(bytes)?.into_spline()
                }

                fn encode_postcard_with_limits(&self, limits: nara_reflect::PostcardLimits) -> Result<Vec<u8>, ComponentCodecError> {
                    $codec { definition: self.definition().clone() }.encode_postcard_with_limits(limits)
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
    SplineDef2d,
    Spline2dCodec,
    "nara.Spline2d",
    "Spline2d"
);
spline_schema!(
    Spline3d,
    SplineDef3d,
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
