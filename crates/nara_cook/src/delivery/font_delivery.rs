//! Explicit project font corpora. The import cache holds source SFNTs. Build
//! corpus-specific products after cache lookup and before the product walk.
#![forbid(unsafe_code)]

use super::{DeliveryError, DeliveryImporters, check_stop};
use crate::font_subset::{
    FONT_SUBSET_SETTINGS_VERSION, FontRunSpec, FontSubsetError, FontSubsetSettings,
    cook_font_subsets,
};
use nara_asset::{AssetProductRef, ImportedBundle, ImportedProduct, NpakEntryKind};
use nara_asset_formats::font::{FontContainer, FontFace};
use nara_core::AssetId;
use std::collections::BTreeMap;

/// Shard roots and the exact companions that travel with each root. A normal
/// weak edge says nothing about exclusivity. BOOT is implicit in each lease set.
#[derive(Clone, Debug, Default)]
pub struct DeliveryPolicy {
    pub isolated_fonts: BTreeMap<AssetProductRef, Vec<AssetProductRef>>,
    pub co_resident: Vec<Vec<AssetProductRef>>,
}

#[derive(Clone, Debug, Default)]
pub struct FontDeliveryPlan {
    pub fonts: BTreeMap<AssetId, FontShardPlan>,
    pub co_resident: Vec<Vec<AssetProductRef>>,
}

/// The primary subset follows the source's normal activation rules. Each
/// deferred key is the exact stable name passed to AssetProductRef::named.
#[derive(Clone, Debug, Default)]
pub struct FontShardPlan {
    pub face_index: u32,
    pub fallbacks: Vec<(AssetId, u32)>,
    pub primary: Vec<FontRunSpec>,
    pub deferred: BTreeMap<String, Vec<FontRunSpec>>,
    pub settings: FontSubsetSettings,
}

impl DeliveryImporters {
    #[must_use]
    pub fn with_font_delivery(mut self, plan: FontDeliveryPlan) -> Self {
        self.font_delivery = plan;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FontDeliveryError {
    #[error("expected a single SFNT source product for {0}")]
    Source(AssetId),
    #[error("invalid or empty font shard for {0}")]
    Empty(AssetId),
    #[error("font shard {product} failed qualification: {source}")]
    Subset {
        product: AssetProductRef,
        source: FontSubsetError,
    },
    #[error("cannot encode font metadata: {0}")]
    Metadata(#[from] serde_json::Error),
}

#[derive(serde::Serialize)]
struct InstanceMetadata {
    product: [u8; 32],
    face_index: usize,
    source_face_id: [u8; 32],
    instance_id: [u8; 32],
    subset_digest: [u8; 32],
    glyph_remap: BTreeMap<u32, u32>,
}

#[derive(serde::Serialize)]
struct ShardMetadata<'a> {
    version: u32,
    shard: Option<&'a str>,
    settings_digest: [u8; 32],
    instances: Vec<InstanceMetadata>,
}

impl FontShardPlan {
    /// Stable Raw companion key for a primary or named shard.
    pub fn metadata_product(root: AssetProductRef) -> AssetProductRef {
        AssetProductRef::named(
            root.source_id(),
            &format!("font/{}/metadata", root.product()),
        )
        .expect("nonempty metadata name")
    }

    pub(super) fn cook(
        &self,
        bundle: ImportedBundle,
        policy: &mut DeliveryPolicy,
        mut fallback: impl FnMut(AssetId) -> Result<Vec<u8>, DeliveryError>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<ImportedBundle, DeliveryError> {
        let id = bundle.source_id();
        if !bundle.subproducts().is_empty()
            || bundle.primary().kind != NpakEntryKind::Font
            || !bundle.primary().dependencies.is_empty()
        {
            return Err(FontDeliveryError::Source(id).into());
        }
        let primary = bundle.into_products().next().expect("bundle primary");
        let mut containers = BTreeMap::from([(
            id,
            FontContainer::from_bytes(primary.bytes).map_err(|_| FontDeliveryError::Source(id))?,
        )]);
        let mut faces = Vec::<FontFace>::new();
        let mut settings = self.settings;
        settings.limits.max_unrendered_clusters = 0;
        for (source, index) in
            std::iter::once((id, self.face_index)).chain(self.fallbacks.iter().copied())
        {
            check_stop(stop)?;
            if faces.len() >= settings.limits.max_instances {
                return Err(FontDeliveryError::Subset {
                    product: primary.reference,
                    source: FontSubsetError::LimitExceeded {
                        resource: "instances",
                        limit: settings.limits.max_instances,
                    },
                }
                .into());
            }
            if let std::collections::btree_map::Entry::Vacant(entry) = containers.entry(source) {
                entry.insert(
                    FontContainer::from_bytes(fallback(source)?)
                        .map_err(|_| FontDeliveryError::Source(source))?,
                );
            }
            faces.push(
                containers[&source]
                    .face(index)
                    .map_err(|_| FontDeliveryError::Source(source))?,
            );
        }
        let mut products = Vec::new();
        let shards = std::iter::once((None, &self.primary)).chain(
            self.deferred
                .iter()
                .map(|(name, runs)| (Some(name.as_str()), runs)),
        );
        for (name, runs) in shards {
            check_stop(stop)?;
            let root = match name {
                None => primary.reference,
                Some(name) => {
                    AssetProductRef::named(id, name).ok_or(FontDeliveryError::Empty(id))?
                }
            };
            let cooked = cook_font_subsets(&faces, runs, settings).map_err(|source| {
                FontDeliveryError::Subset {
                    product: root,
                    source,
                }
            })?;
            if cooked.artifacts.is_empty() {
                return Err(FontDeliveryError::Empty(id).into());
            }
            settings.limits.max_runs -= runs.len();
            settings.limits.max_corpus_bytes -= runs.iter().map(|r| r.text.len()).sum::<usize>();
            let mut metadata = ShardMetadata {
                version: FONT_SUBSET_SETTINGS_VERSION,
                shard: name,
                settings_digest: settings.settings_digest(),
                instances: Vec::new(),
            };
            let start = products.len();
            for ((face_index, _), artifact) in cooked.artifacts {
                let key = if products.len() == start {
                    root
                } else {
                    AssetProductRef::named(
                        id,
                        &format!(
                            "font/{}/{}",
                            root.product(),
                            blake3::Hash::from_bytes(*artifact.instance_id.as_bytes())
                        ),
                    )
                    .expect("nonempty instance name")
                };
                metadata.instances.push(InstanceMetadata {
                    product: key.to_bytes(),
                    face_index,
                    source_face_id: *artifact.source_face_id.as_bytes(),
                    instance_id: *artifact.instance_id.as_bytes(),
                    subset_digest: artifact.subset_digest,
                    glyph_remap: artifact.glyph_remap,
                });
                settings.limits.max_output_bytes -= artifact.subset_bytes.len();
                products.push(ImportedProduct::new(
                    key,
                    NpakEntryKind::Font,
                    artifact.subset_bytes.to_vec(),
                    vec![],
                ));
            }
            let bytes = serde_json::to_vec(&metadata).map_err(FontDeliveryError::Metadata)?;
            products.push(ImportedProduct::new(
                Self::metadata_product(root),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ));
            let companions: Vec<_> = products[start + 1..].iter().map(|p| p.reference).collect();
            if name.is_some() {
                policy.isolated_fonts.insert(root, companions.clone());
            }
            products[start].dependencies = companions;
        }
        Ok(ImportedBundle::new(products.swap_remove(0), products)?)
    }
}
