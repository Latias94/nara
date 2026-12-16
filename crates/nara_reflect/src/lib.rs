//! Component Schema metadata, dynamic field access, and typed codecs.
//!
//! Derive [`Schema`] for persisted values, and add `Component` for values stored in ECS. A
//! schema supplies a stable `id` and a nonzero
//! `version`. Fields use their Rust names unless given an explicit `id`. Exported fields retain
//! declaration order.
//!
//! ```
//! use nara_core::Vec2;
//! use nara_ecs::Component;
//! use nara_reflect::{ComponentValue, FieldPath, Schema};
//!
//! #[derive(Component, Default, Schema)]
//! #[schema(id = "game.Motion", version = 1, group = "Gameplay", default)]
//! struct Motion {
//!     direction: Vec2,
//!     #[schema(range = 0.0..=400.0, step = 0.5, unit = "px/s", default = 160.0)]
//!     speed: f32,
//!     #[schema(skip)]
//!     elapsed: f32,
//! }
//!
//! let schema = Motion::type_schema()?;
//! let value = schema.with_defaults(ComponentValue::Map(Default::default()))?;
//! let mut motion = Motion::decode_component((&value).into())?;
//! let speed: FieldPath = "speed".parse()?;
//! motion.set_field(&speed, ComponentValue::f64(200.0)?)?;
//! assert_eq!(motion.speed, 200.0);
//! assert_eq!(motion.elapsed, 0.0);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Component-level `default` uses the component's `Default` for omitted fields. Field-level
//! `default` uses the field type's `Default`, and `default = expression` supplies a typed override.
//! Without an explicit default, `Option<T>` defaults to `None`. `skip` omits a field from all
//! codecs and initializes it from a field default when constructing a component. Dynamic edits
//! preserve the existing skipped field. `read_only` keeps a field in the codecs and blocks
//! dynamic writes. `range` and `choices` validate authored values. `step`, `unit`, `tooltip`, and
//! `color_srgb` provide editor metadata. Color channels remain linear.
//!
//! Use the [`PackedU16`], [`PackedU32`], [`PackedI32`], [`PackedF32`], and [`Bytes`] field types for
//! dense data. Ordinary `Vec<T>` keeps its list schema. Core `AssetId` and `EntityUuid` fields
//! carry stable UUIDs. With the `postcard` feature, derived components serialize typed fields in
//! declaration order and decode directly into Rust values. The enclosing format owns component
//! framing and schema hash checks.

extern crate self as nara_reflect;

mod asset_reference;
mod authoring;
#[cfg(feature = "postcard")]
mod binary;
mod codec;
#[cfg(feature = "serde")]
mod format;
mod numeric_interval;
mod packed;
mod path;
mod plugin;
mod registry;
pub mod runtime_access;
pub mod runtime_actions;
#[cfg(any(feature = "serde", feature = "postcard"))]
pub mod runtime_wire;
pub mod schema;
mod schema_properties;
mod value;
mod value_ref;

pub use asset_reference::{decode_asset_reference_value, encode_asset_reference_value};
pub use authoring::{Schema, SchemaValue};
#[cfg(feature = "postcard")]
pub use binary::{
    DEFAULT_MAX_POSTCARD_ELEMENTS, PostcardElementBudget, PostcardField, PostcardLimits,
    PostcardReference,
};
pub use codec::ComponentCodecError;
#[cfg(feature = "serde")]
pub use format::{ComponentCatalogFileError, ComponentCatalogFileLimits};
pub use nara_core::source::AssetReferenceDemand;
pub use nara_reflect_derive::{Schema, SchemaValue};
pub use numeric_interval::{ComponentNumericBound, ComponentNumericInterval};
pub use packed::{Bytes, PackedF32, PackedI32, PackedU16, PackedU32};
/// A path relative to a component's stable ID.
pub use path::ComponentFieldPath as FieldPath;
pub use path::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathParseError,
    ComponentFieldPathSegment, ComponentVariantMismatch, MAX_COMPONENT_FIELD_PATH_SEGMENTS,
};
pub use plugin::{
    COMPONENT_REGISTRY_PLUGIN_DECLARATION, COMPONENT_REGISTRY_PLUGIN_ID, ComponentRegistryPlugin,
    RegisterSchema, SchemaRegistrationError, component_registry,
};
#[cfg(feature = "serde")]
pub use plugin::{SchemaExportError, schema_json};
pub use registry::{ComponentRegistryError, validate_component_value};
pub use runtime_access::{
    FieldScope, RegisterRuntimeAccess, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeAccessRegistrationError, RuntimeCapabilities, RuntimeComponentCapability,
    RuntimeComponentPermissions,
};
pub use runtime_actions::{
    ActionDescriptor, ActionParamSchema, RegisterRuntimeAction, RuntimeActionError,
    RuntimeActionId, RuntimeActionIdError, RuntimeActionQueue, RuntimeActionRegistrationError,
    RuntimeActionRegistry, drain_runtime_action_queue,
};
pub use schema::{
    AliasError, BitmaskPatch, CatalogFingerprint, CatalogFingerprintParseError,
    ComponentCapability, ComponentEnumVariant, ComponentFieldEditorHint, ComponentFieldId,
    ComponentFieldIdError, ComponentFieldSchema, ComponentMemberPath, ComponentMemberPathError,
    ComponentMemberPathSegment, ComponentNumericDomain, ComponentPropertyKey,
    ComponentRecordSchema, ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
    ComponentShapeError, ComponentShapeErrorKind, ComponentShapeMember, ComponentTypeId,
    ComponentTypeIdError, ComponentValueKind, ComponentValueShape, SchemaHash, SetPatch,
    TypeSchema, same_set_members, sort_set_items, validate_bitmask_registry_name,
};
pub use schema_properties::{SchemaPropertyError, SchemaPropertyOps, SchemaPropertyValues};
#[cfg(any(feature = "serde", feature = "postcard"))]
pub use value::ComponentValueDecodeBudget;
pub use value::{ComponentFloat, ComponentValue, ComponentValueError};
pub use value_ref::{
    ComponentListIter, ComponentListRef, ComponentMapIter, ComponentMapRef, ComponentValueRef,
};

#[doc(hidden)]
pub mod __macro_support {
    pub use crate::__schema_postcard_methods;
    #[cfg(feature = "postcard")]
    pub use crate::binary::{
        PostcardElementBudget, PostcardField, PostcardReference, WriteField, check_postcard_choice,
        finish_postcard, read_postcard_field, read_postcard_field_with_budget, read_tuple_field,
        visit_postcard_field_references, visit_postcard_field_references_with_demand,
        write_postcard_field, write_postcard_field_with_budget,
    };
    pub use crate::{
        AssetReferenceDemand, ComponentCapability, ComponentCodecError, ComponentEnumVariant,
        ComponentFieldEditorHint, ComponentFieldId, ComponentFieldPath, ComponentFieldPathSegment,
        ComponentFieldSchema, ComponentFloat, ComponentNumericBound, ComponentRecordSchema,
        ComponentSchemaVersion, ComponentShapeMember, ComponentTypeId, ComponentValue,
        ComponentValueRef, ComponentValueShape, Schema, SchemaValue, TypeSchema,
        authoring::{
            BitmaskStorage, PersistentNumericField, PreparedValueWrite, decode_persistent_field,
            decode_record_cell, decode_record_member, encode_persistent_field,
            read_persistent_field, split_field_path, update_schema_field, validate_bitmask,
        },
        validate_component_value,
    };
    #[cfg(feature = "postcard")]
    pub use serde as postcard_serde;
}

#[cfg(feature = "postcard")]
#[doc(hidden)]
#[macro_export]
macro_rules! __schema_postcard_methods {
    // Bind the budgets in the derive's field codec locally. Validation and nested
    // calls to other schemas must never inherit the caller's collection limit.
    (
        fn encode_postcard(&$this:ident) -> $encoded:ty { $($write:tt)* }
        fn decode_postcard(mut $bytes:ident: &[u8]) -> $decoded:ty {
            let mut $budget:ident = $default:expr;
            $($read:tt)*
        }
        $($rest:item)*
    ) => {
        $crate::__schema_postcard_methods!(@defaults);
        fn encode_postcard_with_limits(&$this, limits: $crate::PostcardLimits) -> $encoded {
            $crate::__schema_postcard_methods!(@write limits [] $($write)*)
        }
        fn decode_postcard_with_limits(mut $bytes: &[u8], limits: $crate::PostcardLimits) -> $decoded {
            let mut $budget = $crate::PostcardElementBudget::with_limit(limits.max_elements);
            $($read)*
        }
        $($rest)*
    };
    // Keep the derive's range, choice and component checks before the field writes.
    (@write $limits:ident [$($checks:tt)*] $($field:block)* let mut $bytes:ident = $init:expr;
        let mut $budget:ident = $default:expr; $($fields:tt)*) => {{
        $($checks)*
        $($field)*
        let mut $bytes = $init;
        let mut $budget = $crate::PostcardElementBudget::with_limit($limits.max_elements);
        $($fields)*
    }};
    (@write $limits:ident [$($checks:tt)*] $check:tt $($tail:tt)*) => {
        $crate::__schema_postcard_methods!(@write $limits [$($checks)* $check] $($tail)*)
    };
    // Transparent and value schemas have one root field.
    (
        fn encode_postcard(&$this:ident) -> $encoded:ty {
            <$codec:ty as $schema:path>::encode_value_postcard($receiver:expr)
        }
        fn decode_postcard($bytes:ident: &[u8]) -> $decoded:ty {
            let $value:ident = <$ty:ty as $trait:path>::decode_value_postcard($input:ident)?;
            $($wrap:tt)*
        }
        $($rest:item)*
    ) => {
        $crate::__schema_postcard_methods!(@defaults);
        fn encode_postcard_with_limits(&$this, limits: $crate::PostcardLimits) -> $encoded {
            let mut bytes = ::std::vec::Vec::new();
            let mut budget = $crate::PostcardElementBudget::with_limit(limits.max_elements);
            $crate::__macro_support::write_postcard_field_with_budget(&mut bytes, $receiver, "<root>", &mut budget)?;
            ::core::result::Result::Ok(bytes)
        }
        fn decode_postcard_with_limits(mut $bytes: &[u8], limits: $crate::PostcardLimits) -> $decoded {
            let mut budget = $crate::PostcardElementBudget::with_limit(limits.max_elements);
            let $value: $ty = $crate::__macro_support::read_postcard_field_with_budget(&mut $bytes, "<root>", &mut budget)?;
            $crate::__macro_support::finish_postcard($bytes)?;
            $($wrap)*
        }
        $($rest)*
    };
    (@defaults) => {
        fn encode_postcard(&self) -> ::core::result::Result<::std::vec::Vec<u8>, $crate::ComponentCodecError> {
            <Self as $crate::Schema>::encode_postcard_with_limits(self, $crate::PostcardLimits::default())
        }
        fn decode_postcard(bytes: &[u8]) -> ::core::result::Result<Self, $crate::ComponentCodecError> {
            <Self as $crate::Schema>::decode_postcard_with_limits(bytes, $crate::PostcardLimits::default())
        }
    };
    ($($items:item)*) => { $($items)* };
}

#[cfg(not(feature = "postcard"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __schema_postcard_methods {
    ($($items:item)*) => {};
}

pub mod prelude {
    #[cfg(feature = "postcard")]
    pub use crate::PostcardLimits;
    pub use crate::{
        ComponentCapability, ComponentFieldEditorHint, ComponentFieldSchema, ComponentSchema,
        ComponentSchemaCatalog, ComponentValue, ComponentValueRef, ComponentValueShape, FieldPath,
        RegisterSchema, Schema, SchemaValue, TypeSchema,
    };
}
