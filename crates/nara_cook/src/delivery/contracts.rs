//! Project-specific runtime readers for custom NPAK products.

use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetProductRef, CUSTOM_TAG_BIT, ImporterRegistry, NpakEntryKind,
    convex_hull::convex_collision_kind,
};
use thiserror::Error;

pub use super::ExportTarget as ProductContractTarget;

pub type ProductPayloadValidator = dyn Fn(&[u8]) -> Result<(), String> + Send + Sync;

#[derive(Clone)]
pub struct ProductContract {
    pub stable_kind: String,
    pub tag: [u8; 4],
    /// Reader version. The validator checks any version embedded in the payload.
    pub version: u32,
    pub supported_targets: Vec<ProductContractTarget>,
    pub validate_payload: Arc<ProductPayloadValidator>,
}

impl ProductContract {
    /// Places the four discriminator bytes in the low end of NPAK's little-endian extension tag.
    pub fn entry_kind(&self) -> NpakEntryKind {
        NpakEntryKind::Custom(CUSTOM_TAG_BIT | u64::from(u32::from_le_bytes(self.tag)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductValidationOutcome {
    /// The existing delivery codec owns validation, including NCVX collision products.
    BuiltIn,
    MetadataOnlyUnverified,
    FullContractVerified,
}

#[derive(Debug, Error)]
pub enum ProductContractError {
    #[error("duplicate or reserved custom product tag {0}")]
    DuplicateTag(NpakEntryKind),
    #[error("duplicate custom product kind '{0}'")]
    DuplicateStableKind(String),
    #[error("invalid custom product kind '{0}'")]
    InvalidStableKind(String),
    #[error("{source_label}: product {product} has unregistered tag {kind} for {target:?}")]
    Unregistered {
        source_label: String,
        product: AssetProductRef,
        kind: NpakEntryKind,
        target: ProductContractTarget,
    },
    #[error("{source_label}: product {product} '{stable_kind}' tag {} ({kind}): {target:?} lacks reader, supported targets {supported_targets:?}", String::from_utf8_lossy(.tag.as_slice()))]
    UnsupportedTarget {
        source_label: Box<str>,
        product: AssetProductRef,
        stable_kind: Box<str>,
        tag: [u8; 4],
        kind: NpakEntryKind,
        target: ProductContractTarget,
        supported_targets: Vec<ProductContractTarget>,
    },
    #[error(
        "{source_label}: product {product} '{stable_kind}' v{version} ({kind}) failed validation for {target:?}: {reason}"
    )]
    InvalidPayload {
        source_label: Box<str>,
        product: AssetProductRef,
        stable_kind: Box<str>,
        version: u32,
        kind: NpakEntryKind,
        target: ProductContractTarget,
        reason: String,
    },
}

/// Supplying a registry requires a reader for every project-defined product.
#[derive(Clone, Default)]
pub struct ProductContractRegistry {
    by_tag: BTreeMap<u64, Arc<ProductContract>>,
}

impl ProductContractRegistry {
    pub fn register(&mut self, contract: ProductContract) -> Result<(), ProductContractError> {
        let named = NpakEntryKind::custom(&contract.stable_kind)
            .map_err(|_| ProductContractError::InvalidStableKind(contract.stable_kind.clone()))?;
        if self
            .by_tag
            .get(&named.to_wire())
            .is_some_and(|existing| existing.stable_kind == contract.stable_kind)
        {
            return Err(ProductContractError::DuplicateStableKind(
                contract.stable_kind,
            ));
        }
        // Accept both the explicit four-byte discriminator and existing named importers.
        let kinds = [contract.entry_kind(), named];
        for kind in kinds {
            if kind == convex_collision_kind() || self.by_tag.contains_key(&kind.to_wire()) {
                return Err(ProductContractError::DuplicateTag(kind));
            }
        }
        let contract = Arc::new(contract);
        for kind in kinds {
            self.by_tag.insert(kind.to_wire(), Arc::clone(&contract));
        }
        Ok(())
    }

    /// Pass `None` only for metadata scans. An empty payload is still subject to validation.
    pub fn validate_product(
        &self,
        source_label: &str,
        product: AssetProductRef,
        kind: NpakEntryKind,
        payload: Option<&[u8]>,
        target: ProductContractTarget,
    ) -> Result<ProductValidationOutcome, ProductContractError> {
        if !matches!(kind, NpakEntryKind::Custom(_)) || kind == convex_collision_kind() {
            return Ok(ProductValidationOutcome::BuiltIn);
        }
        let contract =
            self.by_tag
                .get(&kind.to_wire())
                .ok_or_else(|| ProductContractError::Unregistered {
                    source_label: source_label.to_owned(),
                    product,
                    kind,
                    target,
                })?;
        if !contract.supported_targets.contains(&target) {
            return Err(ProductContractError::UnsupportedTarget {
                source_label: source_label.into(),
                product,
                stable_kind: contract.stable_kind.as_str().into(),
                tag: contract.tag,
                kind,
                target,
                supported_targets: contract.supported_targets.clone(),
            });
        }
        let Some(bytes) = payload else {
            return Ok(ProductValidationOutcome::MetadataOnlyUnverified);
        };
        (contract.validate_payload)(bytes).map_err(|reason| {
            ProductContractError::InvalidPayload {
                source_label: source_label.into(),
                product,
                stable_kind: contract.stable_kind.as_str().into(),
                version: contract.version,
                kind,
                target,
                reason,
            }
        })?;
        Ok(ProductValidationOutcome::FullContractVerified)
    }

    /// Attach these contracts to either delivery entry point accepting importers.
    pub fn with_importers(self, importers: ImporterRegistry) -> DeliveryImporters {
        DeliveryImporters {
            importers,
            contracts: Some(self),
        }
    }
}

pub struct DeliveryImporters {
    pub(super) importers: ImporterRegistry,
    pub(super) contracts: Option<ProductContractRegistry>,
}

impl From<ImporterRegistry> for DeliveryImporters {
    fn from(importers: ImporterRegistry) -> Self {
        Self {
            importers,
            contracts: None,
        }
    }
}
