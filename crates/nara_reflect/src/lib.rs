#![forbid(unsafe_code)]

//! Component Schema metadata, dynamic field access, and typed codecs.
//!
//! The default `runtime` feature adds app registration, live access and actions.
//! Disable it to use the schema catalog and codecs without an app.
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
mod descriptors;
#[cfg(feature = "serde")]
mod format;
mod numeric_interval;
mod packed;
mod path;
#[cfg(feature = "runtime")]
mod plugin;
mod registry;
#[cfg(feature = "runtime")]
pub mod runtime_access;
#[cfg(feature = "runtime")]
pub mod runtime_actions;
#[cfg(any(feature = "serde", feature = "postcard"))]
pub mod runtime_wire;
pub mod schema;
mod schema_properties;
mod value;
mod value_ref;

pub use asset_reference::{decode_asset_reference_value, encode_asset_reference_value};
pub use authoring::{Schema, SchemaValue, same_representation};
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
#[cfg(feature = "runtime")]
pub use plugin::{
    COMPONENT_REGISTRY_PLUGIN_DECLARATION, COMPONENT_REGISTRY_PLUGIN_ID, ComponentRegistryPlugin,
    RegisterSchema, SchemaRegistrationError, component_registry,
};
#[cfg(all(feature = "runtime", feature = "serde"))]
pub use plugin::{SchemaExportError, schema_json};
pub use registry::{ComponentRegistryError, validate_component_value};
#[cfg(feature = "runtime")]
pub use runtime_access::{
    FieldScope, RegisterRuntimeAccess, RuntimeAccessError, RuntimeAccessOperation,
    RuntimeAccessRegistrationError, RuntimeCapabilities, RuntimeComponentCapability,
    RuntimeComponentPermissions, RuntimeTransaction, RuntimeTransactionError, RuntimeUndo,
};
#[cfg(feature = "runtime")]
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
    ComponentTypeIdError, ComponentValueKind, ComponentValueShape, InsertAnchor, KeyedListInsert,
    KeyedListPatch, KeyedListPatchError, KeyedListReorder, MAX_KEYED_LIST_PATCH_OPS,
    SchemaChangeKind, SchemaDiff, SchemaHash, SetPatch, TypeSchema, same_set_members,
    sort_set_items, validate_bitmask_registry_name,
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
        PostcardElementBudget, PostcardField, PostcardLimits, PostcardReference, WriteField,
        WritePostcardField, check_postcard_choice, encode_postcard_fields, finish_postcard,
        read_postcard_field, read_postcard_field_with_budget, read_tuple_field,
        visit_postcard_field_references, visit_postcard_field_references_with_demand,
        write_postcard_field, write_postcard_field_with_budget,
    };
    pub use crate::descriptors::*;
    pub use crate::registry::validate_component_structure;
    pub use crate::schema::ValidatedShape;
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
    // A handwritten single-field codec can wrap the decoded field in a validated
    // native type. Keep the conversion intact and budget the field as a whole.
    (
        fn encode_postcard(&$this:ident) -> $encoded:ty {
            let mut $out:ident = $init:expr;
            nara_reflect::__macro_support::write_postcard_field(&mut $dest:ident, $value:expr, $field:literal)?;
            Ok($result:ident)
        }
        fn decode_postcard(mut $bytes:ident: &[u8]) -> $decoded:ty {
            let $item:ident $(: $ty:ty)? = nara_reflect::__macro_support::read_postcard_field(&mut $src:ident, $name:literal)?;
            $($finish:tt)*
        }
        $($rest:item)*
    ) => {
        fn encode_postcard(&$this) -> $encoded {
            <Self as $crate::Schema>::encode_postcard_with_limits($this, $crate::PostcardLimits::default())
        }
        fn decode_postcard($bytes: &[u8]) -> $decoded {
            <Self as $crate::Schema>::decode_postcard_with_limits($bytes, $crate::PostcardLimits::default())
        }
        fn encode_postcard_with_limits(&$this, limits: $crate::PostcardLimits) -> $encoded {
            let mut $out = $init;
            let mut budget = $crate::PostcardElementBudget::with_limit(limits.max_elements);
            $crate::__macro_support::write_postcard_field_with_budget(&mut $dest, $value, $field, &mut budget)?;
            Ok($result)
        }
        fn decode_postcard_with_limits(mut $bytes: &[u8], limits: $crate::PostcardLimits) -> $decoded {
            let mut budget = $crate::PostcardElementBudget::with_limit(limits.max_elements);
            let $item $(: $ty)? = $crate::__macro_support::read_postcard_field_with_budget(&mut $src, $name, &mut budget)?;
            $($finish)*
        }
        $($rest)*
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
    #[cfg(feature = "runtime")]
    pub use crate::RegisterSchema;
    pub use crate::{
        ComponentCapability, ComponentFieldEditorHint, ComponentFieldSchema, ComponentSchema,
        ComponentSchemaCatalog, ComponentValue, ComponentValueRef, ComponentValueShape, FieldPath,
        Schema, SchemaValue, TypeSchema,
    };
}
