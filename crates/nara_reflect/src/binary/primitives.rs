//! Typed Postcard representations of scalars, math types and references.

use super::{
    PostcardElementBudget, PostcardField, PostcardReference, WriteField, read_tuple_field,
    referenced_product,
};
use crate::ComponentCodecError;
use nara_core::source::{AssetProductRef, AssetRef, ImportedProductId};
use nara_core::{
    Aabb3d, Affine3A, AssetId, BoundingSphere, CollisionLayerMask, Color, EntityUuid, IVec3,
    InputSeatId, LinearRgb, Mat3, Mat4, Quat, Ray3d, RenderLayerMask, UVec3, Vec2, Vec3, Vec4,
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{SeqAccess, Visitor},
    ser::SerializeTuple,
};
use std::{fmt, marker::PhantomData};
use uuid::Uuid;

impl PostcardField for CollisionLayerMask {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        u64::from(self.0).write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let raw = u64::read(deserializer, depth, budget)?;
        let value = crate::ComponentValue::U64(raw);
        <Self as crate::SchemaValue>::decode((&value).into(), "<bitmask>")
            .map_err(serde::de::Error::custom)
    }
}

impl PostcardField for InputSeatId {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.get().write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        u32::read(deserializer, depth, budget).map(Self::new)
    }
}

impl PostcardField for RenderLayerMask {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        self.bits().write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        u64::read(deserializer, depth, budget).map(Self::from_bits)
    }
}

macro_rules! native_field {
    ($($native:ty),+) => {$(
        impl PostcardField for $native {
            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                self.serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                Self::deserialize(deserializer)
            }
        }
    )+};
}

native_field!(bool, String, i8, i16, i32, i64, u8, u16, u32, u64);

macro_rules! finite_float {
    ($($native:ty),+) => {$(
        impl PostcardField for $native {
            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                if !self.is_finite() {
                    return Err(serde::ser::Error::custom("expected a finite float"));
                }
                self.serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                let value = Self::deserialize(deserializer)?;
                if value.is_finite() {
                    Ok(value)
                } else {
                    Err(serde::de::Error::custom("expected a finite float"))
                }
            }
        }
    )+};
}

finite_float!(f32, f64);

macro_rules! math_field {
    ($native:ty, $new:ident, $count:literal, $($channel:ident),+) => {
        impl PostcardField for $native {
            fn write<S: Serializer>(
                &self,
                serializer: S,
                _depth: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<S::Ok, S::Error> {
                let mut tuple = serializer.serialize_tuple($count)?;
                $(tuple.serialize_element(&WriteField::new(&self.$channel, 0, budget))?;)+
                tuple.end()
            }

            fn read<'de, D: Deserializer<'de>>(
                deserializer: D,
                _depth: usize,
                budget: &mut PostcardElementBudget,
            ) -> Result<Self, D::Error> {
                struct ReadMath<'a>(&'a mut PostcardElementBudget);

                impl<'de> Visitor<'de> for ReadMath<'_> {
                    type Value = $native;

                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str(stringify!($native))
                    }

                    fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
                        $(let $channel = read_tuple_field(&mut source, 0, self.0, stringify!($channel))?;)+
                        Ok(<$native>::$new($($channel),+))
                    }
                }

                deserializer.deserialize_tuple($count, ReadMath(budget))
            }
        }
    };
}

math_field!(Vec2, new, 2, x, y);
math_field!(Vec3, new, 3, x, y, z);
math_field!(Vec4, new, 4, x, y, z, w);
math_field!(Color, rgba, 4, r, g, b, a);
math_field!(LinearRgb, new, 3, r, g, b);
math_field!(IVec3, new, 3, x, y, z);
math_field!(UVec3, new, 3, x, y, z);
math_field!(Quat, from_xyzw, 4, x, y, z, w);
math_field!(Mat3, from_cols, 3, x_axis, y_axis, z_axis);
math_field!(Mat4, from_cols, 4, x_axis, y_axis, z_axis, w_axis);

fn write_pair<S: Serializer>(
    serializer: S,
    budget: &mut PostcardElementBudget,
    first: &impl PostcardField,
    second: &impl PostcardField,
) -> Result<S::Ok, S::Error> {
    let mut tuple = serializer.serialize_tuple(2)?;
    tuple.serialize_element(&WriteField::new(first, 0, budget))?;
    tuple.serialize_element(&WriteField::new(second, 0, budget))?;
    tuple.end()
}

fn read_pair<'de, A: PostcardField, B: PostcardField, D: Deserializer<'de>>(
    deserializer: D,
    budget: &mut PostcardElementBudget,
    first_name: &'static str,
    second_name: &'static str,
) -> Result<(A, B), D::Error> {
    struct ReadPair<'a, A, B>(
        &'a mut PostcardElementBudget,
        &'static str,
        &'static str,
        PhantomData<(A, B)>,
    );

    impl<'de, A: PostcardField, B: PostcardField> Visitor<'de> for ReadPair<'_, A, B> {
        type Value = (A, B);

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a two-field Postcard geometry record")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut source: S) -> Result<Self::Value, S::Error> {
            let first = read_tuple_field(&mut source, 0, self.0, self.1)?;
            let second = read_tuple_field(&mut source, 0, self.0, self.2)?;
            Ok((first, second))
        }
    }

    deserializer.deserialize_tuple(2, ReadPair(budget, first_name, second_name, PhantomData))
}

impl PostcardField for Affine3A {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(
            serializer,
            budget,
            &Mat3::from(self.matrix3),
            &Vec3::from(self.translation),
        )
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (linear, translation) = read_pair(deserializer, budget, "linear", "translation")?;
        Ok(Self::from_mat3_translation(linear, translation))
    }
}

impl PostcardField for Ray3d {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.origin(), &self.direction())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (origin, direction) = read_pair(deserializer, budget, "origin", "direction")?;
        Self::new(origin, direction)
            .ok_or_else(|| serde::de::Error::custom("expected a ray with nonzero direction"))
    }
}

impl PostcardField for Aabb3d {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.min(), &self.max())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (min, max) = read_pair(deserializer, budget, "min", "max")?;
        Self::new(min, max)
            .ok_or_else(|| serde::de::Error::custom("expected ordered bounding box corners"))
    }
}

impl PostcardField for BoundingSphere {
    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        write_pair(serializer, budget, &self.center(), &self.radius())
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        let (center, radius) = read_pair(deserializer, budget, "center", "radius")?;
        Self::new(center, radius)
            .ok_or_else(|| serde::de::Error::custom("expected a nonnegative sphere radius"))
    }
}

macro_rules! uuid_field {
    ($($native:ty => $reference:expr),+) => {$(
        impl PostcardField for $native {
            const HAS_REFERENCES: bool = true;

            fn write<S: Serializer>(&self, serializer: S, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<S::Ok, S::Error> {
                self.as_uuid().as_bytes().serialize(serializer)
            }

            fn read<'de, D: Deserializer<'de>>(deserializer: D, _depth: usize, _budget: &mut PostcardElementBudget) -> Result<Self, D::Error> {
                let bytes = <[u8; 16]>::deserialize(deserializer)?;
                Self::try_from_uuid(Uuid::from_bytes(bytes)).map_err(serde::de::Error::custom)
            }

            fn visit_references(
                &self,
                visit: &mut dyn FnMut(PostcardReference),
            ) -> Result<(), ComponentCodecError> {
                visit(($reference)(*self));
                Ok(())
            }
        }
    )+};
}

uuid_field!(
    AssetId => |id| PostcardReference::immediate_asset(AssetProductRef::primary(id)),
    EntityUuid => PostcardReference::Entity
);

#[derive(Deserialize, Serialize)]
enum AssetLocator<'a> {
    Path(&'a str),
    StableId([u8; 16]),
    Product([u8; 16], Option<[u8; 16]>),
}

impl PostcardField for AssetRef {
    const HAS_REFERENCES: bool = true;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        let locator = match self {
            Self::Path(path) => AssetLocator::Path(path.as_str()),
            Self::StableId(id) => AssetLocator::StableId(*id.as_uuid().as_bytes()),
            Self::Product(reference) => AssetLocator::Product(
                *reference.source_id().as_uuid().as_bytes(),
                reference
                    .product()
                    .as_subproduct()
                    .map(|uuid| *uuid.as_bytes()),
            ),
        };
        locator.serialize(serializer)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        _depth: usize,
        _budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        match AssetLocator::deserialize(deserializer)? {
            AssetLocator::Path(path) => Self::path(path).map_err(serde::de::Error::custom),
            AssetLocator::StableId(bytes) => AssetId::try_from_uuid(Uuid::from_bytes(bytes))
                .map(Self::StableId)
                .map_err(serde::de::Error::custom),
            AssetLocator::Product(source, product) => {
                let product = match product {
                    Some(bytes) => ImportedProductId::subproduct(Uuid::from_bytes(bytes))
                        .map_err(serde::de::Error::custom)?,
                    None => ImportedProductId::PRIMARY,
                };
                let source = AssetId::try_from_uuid(Uuid::from_bytes(source))
                    .map_err(serde::de::Error::custom)?;
                Ok(Self::product(AssetProductRef::new(source, product)))
            }
        }
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        visit(PostcardReference::immediate_asset(referenced_product(
            self,
            "<asset-ref>",
        )?));
        Ok(())
    }
}

impl PostcardField for AssetProductRef {
    const HAS_REFERENCES: bool = true;

    fn write<S: Serializer>(
        &self,
        serializer: S,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<S::Ok, S::Error> {
        let reference = if self.is_primary() {
            AssetRef::StableId(self.source_id())
        } else {
            AssetRef::Product(*self)
        };
        reference.write(serializer, depth, budget)
    }

    fn read<'de, D: Deserializer<'de>>(
        deserializer: D,
        depth: usize,
        budget: &mut PostcardElementBudget,
    ) -> Result<Self, D::Error> {
        referenced_product(
            &AssetRef::read(deserializer, depth, budget)?,
            "<asset-product>",
        )
        .map_err(serde::de::Error::custom)
    }

    fn visit_references(
        &self,
        visit: &mut dyn FnMut(PostcardReference),
    ) -> Result<(), ComponentCodecError> {
        visit(PostcardReference::immediate_asset(*self));
        Ok(())
    }
}
