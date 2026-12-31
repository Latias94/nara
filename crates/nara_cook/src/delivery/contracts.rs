//! Project-specific runtime readers for custom NPAK products.

use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetProductRef, CUSTOM_TAG_BIT, ImporterRegistry, NpakEntryKind,
    convex_hull::convex_collision_kind,
};
use nara_manifest::{CapabilityManifestError, TargetRole};
use thiserror::Error;

pub use super::ExportTarget as ProductContractTarget;

/// Only runtime dependencies actually referenced by authored or cooked data.
#[derive(Debug, Clone, Copy)]
pub enum DeliveryRequirement<'a> {
    Component {
        asset: &'a str,
        component_id: &'a str,
        version: u32,
        layout_fingerprint: [u8; 32],
    },
    Product {
        asset: &'a str,
        kind: &'a str,
        writer_version: u32,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TargetDeliveryError {
    #[error("{asset} -> target '{target}' -> {source}")]
    DuplicateReader {
        asset: String,
        target: String,
        source: CapabilityManifestError,
    },
    #[error("target '{target}' has an invalid capability manifest: {source}")]
    InvalidManifest {
        target: String,
        source: CapabilityManifestError,
    },
    #[error("{asset} -> {component_id}@{version} -> target '{target}' lacks reader")]
    MissingComponent {
        asset: String,
        component_id: String,
        version: u32,
        target: String,
    },
    #[error("{asset} -> {component_id}@{version} -> target '{target}' has version {found}")]
    ComponentVersion {
        asset: String,
        component_id: String,
        version: u32,
        target: String,
        found: u32,
    },
    #[error("{asset} -> {component_id}@{version} -> target '{target}' layout fingerprint differs")]
    Layout {
        asset: String,
        component_id: String,
        version: u32,
        target: String,
    },
    #[error(
        "{asset} -> product '{kind}' writer v{writer_version} -> target '{target}' lacks reader"
    )]
    MissingProduct {
        asset: String,
        kind: String,
        writer_version: u32,
        target: String,
    },
    #[error(
        "{asset} -> product '{kind}' writer v{writer_version} incompatible with target '{target}' reader v{reader_version}"
    )]
    ProductVersion {
        asset: String,
        kind: String,
        writer_version: u32,
        target: String,
        reader_version: u32,
    },
}

/// Check the selected target in consumption order. Payload validation remains
/// the responsibility of the registered ProductContract.
pub fn verify_target_delivery(
    manifest: &nara_manifest::TargetCapabilityManifest,
    requirements: &[DeliveryRequirement<'_>],
) -> Result<(), TargetDeliveryError> {
    let target = manifest.target.as_str();
    manifest.validate().map_err(|source| {
        let asset = requirements.iter().find_map(|&item| match (&source, item) {
            (
                CapabilityManifestError::DuplicateComponent {
                    role: TargetRole::Runtime,
                    component_id,
                    version,
                },
                DeliveryRequirement::Component {
                    asset,
                    component_id: id,
                    version: required,
                    ..
                },
            ) if component_id == id && *version == required => Some(asset),
            (
                CapabilityManifestError::DuplicateProduct {
                    target: profile,
                    kind,
                },
                DeliveryRequirement::Product {
                    asset, kind: id, ..
                },
            ) if profile == target && kind == id => Some(asset),
            _ => None,
        });
        match asset {
            Some(asset) => TargetDeliveryError::DuplicateReader {
                asset: asset.into(),
                target: target.into(),
                source,
            },
            None => TargetDeliveryError::InvalidManifest {
                target: target.into(),
                source,
            },
        }
    })?;
    for &requirement in requirements {
        match requirement {
            DeliveryRequirement::Component {
                asset,
                component_id,
                version,
                layout_fingerprint,
            } => {
                let reader = manifest
                    .runtime_components()
                    .filter(|c| c.component_id == component_id)
                    .min_by_key(|c| (c.version != version, c.version));
                let Some(reader) = reader else {
                    return Err(TargetDeliveryError::MissingComponent {
                        asset: asset.into(),
                        component_id: component_id.into(),
                        version,
                        target: target.into(),
                    });
                };
                if reader.version != version {
                    return Err(TargetDeliveryError::ComponentVersion {
                        asset: asset.into(),
                        component_id: component_id.into(),
                        version,
                        target: target.into(),
                        found: reader.version,
                    });
                }
                if reader.layout_fingerprint != layout_fingerprint {
                    return Err(TargetDeliveryError::Layout {
                        asset: asset.into(),
                        component_id: component_id.into(),
                        version,
                        target: target.into(),
                    });
                }
            }
            DeliveryRequirement::Product {
                asset,
                kind,
                writer_version,
            } => {
                let Some(reader) = manifest.target_products().find(|p| p.kind == kind) else {
                    return Err(TargetDeliveryError::MissingProduct {
                        asset: asset.into(),
                        kind: kind.into(),
                        writer_version,
                        target: target.into(),
                    });
                };
                if reader.reader_version != writer_version {
                    return Err(TargetDeliveryError::ProductVersion {
                        asset: asset.into(),
                        kind: kind.into(),
                        writer_version,
                        target: target.into(),
                        reader_version: reader.reader_version,
                    });
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use nara_manifest::{
        ComponentCapability, ProductCapability, SchemaProvider, TargetCapabilityManifest,
        TargetProfileId, TargetRole,
    };

    const SCENE: DeliveryRequirement<'static> = DeliveryRequirement::Component {
        asset: "vault.scene",
        component_id: "sample.loot.Entry",
        version: 1,
        layout_fingerprint: [7; 32],
    };
    const TABLE: DeliveryRequirement<'static> = DeliveryRequirement::Product {
        asset: "loot.bin",
        kind: "sample.loot.table",
        writer_version: 2,
    };

    fn web() -> TargetCapabilityManifest {
        let target = TargetProfileId::new("web-wasm").unwrap();
        TargetCapabilityManifest {
            host: "desktop".into(),
            source: "game".into(),
            purpose: TargetRole::Runtime,
            schema_providers: vec![SchemaProvider {
                owner: "sample".into(),
                components: vec![ComponentCapability {
                    component_id: "sample.loot.Entry".into(),
                    version: 1,
                    layout_fingerprint: [7; 32],
                    supported_roles: [TargetRole::Runtime].into(),
                }],
            }],
            products: vec![ProductCapability {
                kind: "sample.loot.table".into(),
                writer_version: 2,
                reader_version: 2,
                supported_targets: vec![target.clone()],
            }],
            target,
            tools: vec![],
        }
    }

    #[test]
    fn component_versions_coexist_but_conflicting_layouts_fail_in_either_order() {
        let mut manifest = web();
        let mut other = manifest.schema_providers[0].clone();
        other.owner = "other".into();
        other.components[0].version = 2;
        other.components[0].layout_fingerprint = [8; 32];
        manifest.schema_providers.push(other);
        verify_target_delivery(&manifest, &[SCENE]).unwrap();
        manifest.schema_providers.reverse();
        verify_target_delivery(&manifest, &[SCENE]).unwrap();

        manifest.schema_providers[0].components[0].version = 1;
        let error = verify_target_delivery(&manifest, &[TABLE, SCENE]).unwrap_err();
        assert_eq!(
            error,
            TargetDeliveryError::DuplicateReader {
                asset: "vault.scene".into(),
                target: "web-wasm".into(),
                source: CapabilityManifestError::DuplicateComponent {
                    role: TargetRole::Runtime,
                    component_id: "sample.loot.Entry".into(),
                    version: 1,
                },
            }
        );
        manifest.schema_providers.reverse();
        assert_eq!(
            verify_target_delivery(&manifest, &[TABLE, SCENE]),
            Err(error)
        );
    }

    #[test]
    fn conflicting_product_readers_fail_in_either_order() {
        let mut manifest = web();
        let mut other = manifest.products[0].clone();
        other.reader_version = 1;
        manifest.products.push(other);
        let error = verify_target_delivery(&manifest, &[SCENE, TABLE]).unwrap_err();
        assert_eq!(
            error,
            TargetDeliveryError::DuplicateReader {
                asset: "loot.bin".into(),
                target: "web-wasm".into(),
                source: CapabilityManifestError::DuplicateProduct {
                    target: "web-wasm".into(),
                    kind: "sample.loot.table".into(),
                },
            }
        );
        manifest.products.reverse();
        assert_eq!(
            verify_target_delivery(&manifest, &[SCENE, TABLE]),
            Err(error)
        );
    }

    #[test]
    fn first_missing_web_reader() {
        let mut manifest = web();
        manifest.schema_providers[0].components[0].supported_roles = [
            TargetRole::EditorUi,
            TargetRole::AuthoringTool,
            TargetRole::DevPlay,
        ]
        .into();
        manifest.products[0].supported_targets = vec![TargetProfileId::new("desktop").unwrap()];
        assert_eq!(
            verify_target_delivery(&manifest, &[SCENE, TABLE])
                .unwrap_err()
                .to_string(),
            "vault.scene -> sample.loot.Entry@1 -> target 'web-wasm' lacks reader"
        );
        assert!(matches!(
            verify_target_delivery(&manifest, &[TABLE]),
            Err(TargetDeliveryError::MissingProduct { .. })
        ));
    }

    #[test]
    fn checks_writer_version_and_schema_layout() {
        let mut manifest = web();
        manifest.products[0].reader_version = 1;
        assert_eq!(
            verify_target_delivery(&manifest, &[SCENE, TABLE])
                .unwrap_err()
                .to_string(),
            "loot.bin -> product 'sample.loot.table' writer v2 incompatible with target 'web-wasm' reader v1"
        );
        manifest.schema_providers[0].components[0].layout_fingerprint = [1; 32];
        assert!(matches!(
            verify_target_delivery(&manifest, &[SCENE]),
            Err(TargetDeliveryError::Layout { .. })
        ));
        manifest.schema_providers[0].components[0].version = 2;
        assert!(matches!(
            verify_target_delivery(&manifest, &[SCENE]),
            Err(TargetDeliveryError::ComponentVersion { .. })
        ));
    }

    #[test]
    fn pure_asset_pack() {
        let mut manifest = web();
        manifest.schema_providers.clear();
        manifest.products.clear();
        verify_target_delivery(&manifest, &[]).unwrap();
    }

    #[test]
    fn runtime_export_needs_no_editor_or_authoring_tools() {
        verify_target_delivery(&web(), &[SCENE, TABLE]).unwrap();
    }
}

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
            font_delivery: Default::default(),
            contracts: Some(self),
        }
    }
}

pub struct DeliveryImporters {
    pub(super) font_delivery: super::FontDeliveryPlan,
    pub(super) importers: ImporterRegistry,
    pub(super) contracts: Option<ProductContractRegistry>,
}

impl From<ImporterRegistry> for DeliveryImporters {
    fn from(importers: ImporterRegistry) -> Self {
        Self {
            importers,
            font_delivery: Default::default(),
            contracts: None,
        }
    }
}
