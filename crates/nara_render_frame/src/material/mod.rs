//! Shared material parameter types, encase encoding, and WGSL contract helpers.

mod binding_error;
mod bindings;
mod declaration;
mod parameters;
pub mod shader;

pub use declaration::MaterialDeclarationError;
pub use glam::{Vec2, Vec3, Vec4};
pub use nara_material_derive::{MaterialBindings, MaterialParameters};
pub use parameters::{
    MAX_MATERIAL_PARAMETERS, MAX_MATERIAL_UNIFORM_BYTES, MaterialParameterKind,
    MaterialParameterLayout, MaterialParameterValue, MaterialParameterValues, MaterialParameters,
    MaterialUniformField,
};

#[doc(hidden)]
pub use declaration::{validate_id, validate_name};

#[doc(hidden)]
pub mod __macro_support {
    pub use super::MaterialDeclarationError;
    pub use super::bindings::{MaterialBindings, MaterialTextureField};
    pub use super::parameters::*;
    pub use encase;
    pub use nara_asset_formats::TextureRef;
}
pub use binding_error::MaterialBindingError;
pub use bindings::{MaterialBindings, MaterialTextureField};
