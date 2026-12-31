//! Asset identity, in-memory storage, source catalogues and dependency contracts.

mod assets;
pub mod classification;
mod database;
pub mod dependency;
mod identity;
mod kind;
mod load_state;
mod product;
pub use product::{ImportError, ImportedBundle, ImportedProduct};
#[cfg(feature = "runtime")]
mod asset_set;
pub mod authoring_refs;
mod reference;
mod residency;
pub mod revision;
mod server;
#[cfg(feature = "runtime")]
mod world_view;
#[cfg(feature = "runtime")]
pub use world_view::AssetWorldView;
pub mod source;
pub mod texture;
pub use texture::*;

#[cfg(feature = "runtime")]
pub use asset_set::*;
pub use assets::{Asset, AssetSlotRevision, Assets, Handle, allocate_anonymous_handle};
pub use classification::*;
pub use database::*;
pub use identity::AssetHandleId;
pub use kind::*;
pub use load_state::*;
pub use reference::{AssetRefError, AssetRefExportPolicy, AssetRefExt};
pub use residency::*;
pub use server::{AssetError, AssetIdentityAccess, AssetServer};

pub use dependency::{
    AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind, AssetLease,
    AssetLeaseReadGuard, AssetLeaseRegistry,
};
pub use nara_core::source::{
    AssetId, AssetPath, AssetPathError, AssetPathScope, AssetProductIdentityError, AssetProductRef,
    AssetRef, AssetReferenceDemand, AssetSourcePath, ImportedProductId,
};
#[cfg(test)]
#[path = "../tests/unit/asset_core.rs"]
mod tests;
