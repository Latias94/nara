use crate::{AssetProductRef, NpakEntryKind};

/// Exact product lookup. A missing auxiliary never falls back to the source primary.
pub trait ResolveProduct {
    type Entry;
    fn lookup_product(&self, key: AssetProductRef) -> Option<(&Self::Entry, NpakEntryKind)>;

    fn resolve_product(
        &self,
        key: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<&Self::Entry, ResolveProductError> {
        let (entry, actual) = self
            .lookup_product(key)
            .ok_or(ResolveProductError::Missing(key))?;
        if actual != expected {
            return Err(ResolveProductError::WrongKind {
                key,
                expected,
                actual,
            });
        }
        Ok(entry)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResolveProductError {
    #[error("missing product {0}")]
    Missing(AssetProductRef),
    #[error("product {key} has kind {actual:?}, expected {expected:?}")]
    WrongKind {
        key: AssetProductRef,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
}

#[cfg(feature = "authoring")]
impl ResolveProduct for crate::ImportedBundle {
    type Entry = crate::ImportedProduct;
    fn lookup_product(&self, key: AssetProductRef) -> Option<(&Self::Entry, NpakEntryKind)> {
        self.get(key).map(|product| (product, product.kind))
    }
}

#[cfg(feature = "cooked-portable")]
impl ResolveProduct for crate::cooked::NpakArchive {
    type Entry = crate::cooked::NpakEntry;
    fn lookup_product(&self, key: AssetProductRef) -> Option<(&Self::Entry, NpakEntryKind)> {
        self.entry_product(key).map(|entry| (entry, entry.kind))
    }
}
