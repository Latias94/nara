use std::sync::Arc;

use crate::{Asset, AssetId, AssetProductRef, Handle};

/// An authored asset product, a runtime slot, or shared immutable data supplied by code.
/// Equality compares product references, handles, and shared allocation identities.
#[derive(Debug)]
pub enum AssetSlot<T: Asset> {
    Product(AssetProductRef),
    Handle(Handle<T>),
    Inline(Arc<T>),
}

impl<T: Asset> AssetSlot<T> {
    pub const fn product(reference: AssetProductRef) -> Self {
        Self::Product(reference)
    }

    pub const fn handle(handle: Handle<T>) -> Self {
        Self::Handle(handle)
    }

    pub fn inline(value: impl Into<Arc<T>>) -> Self {
        Self::Inline(value.into())
    }

    pub const fn product_ref(&self) -> Option<AssetProductRef> {
        match self {
            Self::Product(reference) => Some(*reference),
            _ => None,
        }
    }

    pub const fn inline_asset(&self) -> Option<&Arc<T>> {
        match self {
            Self::Inline(asset) => Some(asset),
            Self::Product(_) | Self::Handle(_) => None,
        }
    }

    #[must_use]
    pub const fn handle_ref(&self) -> Option<Handle<T>> {
        match self {
            Self::Handle(handle) => Some(*handle),
            Self::Product(_) | Self::Inline(_) => None,
        }
    }

    #[must_use]
    pub const fn is_inline(&self) -> bool {
        matches!(self, Self::Inline(_))
    }
}

impl<T: Asset> Clone for AssetSlot<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Product(reference) => Self::Product(*reference),
            Self::Handle(handle) => Self::Handle(*handle),
            Self::Inline(value) => Self::Inline(Arc::clone(value)),
        }
    }
}

impl<T: Asset> PartialEq for AssetSlot<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Product(a), Self::Product(b)) => a == b,
            (Self::Handle(a), Self::Handle(b)) => a == b,
            (Self::Inline(a), Self::Inline(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl<T: Asset> Eq for AssetSlot<T> {}

#[cfg(feature = "serde")]
impl<T: Asset> serde::Serialize for AssetSlot<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.product_ref()
            .ok_or_else(|| serde::ser::Error::custom("expected an authored product reference"))?
            .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, T: Asset> serde::Deserialize<'de> for AssetSlot<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AssetProductRef::deserialize(deserializer).map(Self::Product)
    }
}

impl<T: Asset> From<AssetProductRef> for AssetSlot<T> {
    fn from(reference: AssetProductRef) -> Self {
        Self::product(reference)
    }
}

impl<T: Asset> From<AssetId> for AssetSlot<T> {
    fn from(id: AssetId) -> Self {
        Self::product(AssetProductRef::primary(id))
    }
}

impl<T: Asset> From<Handle<T>> for AssetSlot<T> {
    fn from(handle: Handle<T>) -> Self {
        Self::handle(handle)
    }
}

impl<T: Asset> From<Arc<T>> for AssetSlot<T> {
    fn from(value: Arc<T>) -> Self {
        Self::Inline(value)
    }
}

// AssetProductRef also satisfies the blanket Asset bound, so owned conversions are concrete.
macro_rules! owned_slots {
    ($($asset:ty),* $(,)?) => {$(
        impl From<$asset> for AssetSlot<$asset> {
            fn from(value: $asset) -> Self {
                Self::inline(value)
            }
        }
    )*};
}

owned_slots!(
    crate::image::ImageAsset,
    crate::model::MeshAsset,
    crate::model::Material3dAsset
);

#[cfg(feature = "reflect")]
mod reflect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetResolutionState {
    Absent,
    Pending,
    Ready,
    /// The most recently published value remains usable during or after a failed refresh.
    Stale,
    Failed,
}

#[derive(Debug)]
pub struct AssetResolution<'a, T: Asset> {
    pub state: AssetResolutionState,
    pub value: Option<&'a T>,
    pub handle: Option<Handle<T>>,
}

#[cfg(feature = "runtime")]
mod resolver;
#[cfg(feature = "runtime")]
pub use resolver::{AssetResolver, AssetSnapshots};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_slot_conversions_keep_the_three_storage_kinds_distinct() {
        let id: AssetId = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
        let product = AssetSlot::<u32>::from(id);
        assert_eq!(product.product_ref(), Some(AssetProductRef::primary(id)));
        assert_eq!(product.handle_ref(), None);
        assert!(!product.is_inline());

        let handle = Handle::new(crate::AssetHandleId::from_raw(1));
        let resident = AssetSlot::<u32>::from(handle);
        assert_eq!(resident.handle_ref(), Some(handle));
        assert!(!resident.is_inline());

        let inline = AssetSlot::<u32>::inline(5);
        assert_eq!(inline.handle_ref(), None);
        assert!(inline.is_inline());
    }
}
