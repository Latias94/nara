//! Web residency, dependency closure, encoded input and decode budgets.

use crate::delivery::DeliveryPolicy;
use nara_asset::cooked::{AssetSegmentDescriptor, NpakArchive, NpakError};
use nara_asset_formats::font::FontContainer;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Seek},
};

use nara_asset::{
    AssetProductRef, NpakEntryKind,
    cooked::{AssetBuildManifest, MAX_ASSET_BUILD_MANIFEST_BYTES, SegmentBudgetConfig, SegmentId},
};
use nara_core::MemoryCeilingProfile;
use nara_scene::cooked::boot::{BOOT_INDEX_PRODUCT, encode_boot_index};

use super::{DeliveryError, Grouping, Pack, SegmentedDeliveryReport};

#[derive(Debug, thiserror::Error)]
pub enum WebIntegrityError {
    #[error("deferred font {0} is reachable from Web BOOT")]
    EagerFont(AssetProductRef),
    #[error("Web segment {0:?} does not match its immutable content address")]
    Digest(SegmentId),
    #[error("Web segment directory does not match product {0}")]
    Directory(AssetProductRef),
    #[error("product {0} is not a directly readable SFNT font")]
    Font(AssetProductRef),
    #[error("isolated font {font} shares a segment or load closure with {other}")]
    ShardMerged {
        font: AssetProductRef,
        other: AssetProductRef,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSegmentLimit {
    Encoded,
    Decode,
    Resident,
    Closure,
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Web segment {} exceeds its {budget:?} budget ({bytes} bytes required, {limit} bytes allowed). Largest contributors: {largest}. Split the scene into independently requested segments, defer shared dependencies or reduce cooked asset sizes", .segment.0
)]
pub struct WebSegmentBudgetError {
    pub segment: SegmentId,
    pub budget: WebSegmentLimit,
    pub bytes: u64,
    pub limit: u64,
    pub largest: String,
}

impl DeliveryError {
    /// Returns the structured budget failure from a staged Web pack.
    pub fn web_segment_budget(&self) -> Option<&WebSegmentBudgetError> {
        let Self::Io(error) = self else { return None };
        error.get_ref()?.downcast_ref()
    }
}

impl SegmentedDeliveryReport {
    /// Requalify a published build using the resolved delivery policy. When
    /// inspecting an external build, supply its expected policy on the report.
    pub fn qualify_web(&self, profile: MemoryCeilingProfile) -> Result<(), DeliveryError> {
        let budget = match profile {
            MemoryCeilingProfile::WasmStandard => SegmentBudgetConfig::wasm_standard(),
            MemoryCeilingProfile::WasmConstrained => SegmentBudgetConfig::wasm_constrained(),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "expected a Web memory profile",
                )
                .into());
            }
        };
        let mut bytes = Vec::new();
        std::fs::File::open(&self.manifest)?
            .take(MAX_ASSET_BUILD_MANIFEST_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        let manifest = AssetBuildManifest::decode(&bytes)?;
        let packs = super::SourceDirectory::open_root(&self.packs)?;
        let mut charges = Vec::new();
        let mut font_segments = Vec::new();
        let mut links = Vec::new();
        for (position, descriptor) in std::iter::once(manifest.boot())
            .chain(manifest.segments())
            .enumerate()
        {
            let id = SegmentId(position as u32);
            let mut file = verified_file(&packs, id, descriptor)?;
            let mut fonts = Vec::new();
            let mut products = Vec::new();
            let mut mismatch = None;
            validate_web_input(
                None,
                id,
                &mut file,
                descriptor.byte_len,
                descriptor.product_count,
                budget,
                |entry| {
                    let key = entry.reference();
                    if !manifest
                        .index()
                        .get(&key)
                        .is_some_and(|p| p.kind == entry.kind && p.segment == id)
                    {
                        mismatch = Some(key);
                    }
                    if entry.kind == NpakEntryKind::Font {
                        fonts.push(key);
                    }
                    products.push((
                        SegmentBudgetConfig::web_resident_product_bytes(entry.uncompressed_len),
                        key,
                    ));
                },
            )
            .map_err(|error| match error {
                DeliveryError::Archive(NpakError::DecompressZstd { reference, .. })
                    if manifest
                        .index()
                        .get(&reference)
                        .is_some_and(|p| p.kind == NpakEntryKind::Font) =>
                {
                    WebIntegrityError::Font(reference).into()
                }
                other => other,
            })?;
            if !fonts.is_empty() {
                font_segments.push((id, descriptor, fonts));
            }
            if let Some(key) = mismatch {
                return Err(WebIntegrityError::Directory(key).into());
            }
            charges.push(products);
            links.push(descriptor.dependencies.clone());
        }
        validate_residency(None, budget, charges, &links, &self.policy, |key| {
            manifest.index().get(&key).map(|p| (p.segment, p.kind))
        })?;
        // Decode one font at a time only after all input, decode and residency
        // budgets pass. Recheck the address on the actual handle used for reads.
        for (id, descriptor, fonts) in font_segments {
            let archive = NpakArchive::from_file(verified_file(&packs, id, descriptor)?)
                .map_err(|_| WebIntegrityError::Directory(fonts[0]))?;
            for key in fonts {
                let bytes = archive
                    .read_product_kind(key, NpakEntryKind::Font)
                    .map_err(|_| WebIntegrityError::Font(key))?;
                FontContainer::validate_bytes(&bytes).map_err(|_| WebIntegrityError::Font(key))?;
            }
        }
        Ok(())
    }
}

fn verified_file(
    packs: &super::SourceDirectory,
    id: SegmentId,
    descriptor: &AssetSegmentDescriptor,
) -> Result<std::fs::File, DeliveryError> {
    let mut file = packs.open_file(&format!("{}.npak", descriptor.digest.to_hex()))?;
    if file.metadata()?.len() != descriptor.byte_len || super::hash(&mut file)? != descriptor.digest
    {
        return Err(WebIntegrityError::Digest(id).into());
    }
    Ok(file)
}

fn web_budget_error(
    pack: Option<&Pack>,
    segment: SegmentId,
    budget: WebSegmentLimit,
    bytes: u64,
    limit: u64,
    mut products: Vec<(u64, AssetProductRef)>,
) -> DeliveryError {
    products.sort_unstable_by(|a, b| b.cmp(a));
    let largest = products
        .iter()
        .take(5)
        .map(
            |(cost, key)| match pack.and_then(|p| p.paths.get(&key.source_id())) {
                Some(path) => format!("{path} ({key}, {cost} bytes)"),
                None => format!("{key} ({cost} bytes)"),
            },
        )
        .collect::<Vec<_>>()
        .join(", ");
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        WebSegmentBudgetError {
            segment,
            budget,
            bytes,
            limit,
            largest,
        },
    )
    .into()
}

pub(super) fn validate_web_segments(
    grouping: &Grouping<'_>,
    budget: SegmentBudgetConfig,
    decoded_len: impl Fn(AssetProductRef) -> u64,
) -> Result<(), DeliveryError> {
    let mut charges = Vec::with_capacity(grouping.groups.len());
    let mut links = Vec::with_capacity(grouping.groups.len());
    for (position, members) in grouping.groups.iter().enumerate() {
        let id = SegmentId(position as u32);
        for &key in members {
            let payload = &grouping.pack.products[&key];
            if payload.kind == NpakEntryKind::Font {
                FontContainer::validate_bytes(&payload.bytes)
                    .map_err(|_| WebIntegrityError::Font(key))?;
            }
        }
        let mut products = members
            .iter()
            .map(|&key| {
                (
                    SegmentBudgetConfig::web_resident_product_bytes(decoded_len(key)),
                    key,
                )
            })
            .collect::<Vec<_>>();
        if id == SegmentId::BOOT && (!members.is_empty() || grouping.entry_scene.is_some()) {
            let index = encode_boot_index(grouping.entry_scene, members)?;
            products.push((
                SegmentBudgetConfig::web_resident_product_bytes(index.len() as u64),
                BOOT_INDEX_PRODUCT,
            ));
        }
        charges.push(products);
        links.push(grouping.links(id));
    }
    validate_residency(
        Some(grouping.pack),
        budget,
        charges,
        &links,
        &grouping.pack.policy,
        |key| {
            Some((
                *grouping.index.get(&key)?,
                grouping.pack.products.get(&key)?.kind,
            ))
        },
    )
}

fn validate_residency(
    pack: Option<&Pack>,
    budget: SegmentBudgetConfig,
    charges: Vec<Vec<(u64, AssetProductRef)>>,
    links: &[Vec<SegmentId>],
    policy: &DeliveryPolicy,
    lookup: impl Fn(AssetProductRef) -> Option<(SegmentId, NpakEntryKind)>,
) -> Result<(), DeliveryError> {
    let closure = |id| {
        SegmentBudgetConfig::dependency_closure(id, |key| {
            links.get(key.0 as usize).map(Vec::as_slice)
        })
        .expect("validated segment links")
    };
    let mut shards = BTreeMap::new();
    for (&font, companions) in &policy.isolated_fonts {
        let (id, _) = lookup(font)
            .filter(|(_, kind)| *kind == NpakEntryKind::Font)
            .ok_or(WebIntegrityError::Directory(font))?;
        if id == SegmentId::BOOT {
            return Err(WebIntegrityError::EagerFont(font).into());
        }
        if let Some(other) = shards.insert(id, font) {
            return Err(WebIntegrityError::ShardMerged { font, other }.into());
        }
        for &key in companions {
            if lookup(key).ok_or(WebIntegrityError::Directory(key))?.0 != id {
                return Err(WebIntegrityError::Directory(key).into());
            }
        }
    }
    for (&id, &font) in &shards {
        for dependency in closure(id) {
            if dependency != id
                && let Some(&other) = shards.get(&dependency)
            {
                return Err(WebIntegrityError::ShardMerged { font, other }.into());
            }
        }
    }
    let mut totals = Vec::with_capacity(charges.len());
    let limit = budget.resident_output_bytes as u64;
    for (position, products) in charges.iter().enumerate() {
        let id = SegmentId(position as u32);
        let bytes = products
            .iter()
            .fold(0u64, |sum, (cost, _)| sum.saturating_add(*cost));
        if bytes > limit {
            return Err(web_budget_error(
                pack,
                id,
                WebSegmentLimit::Resident,
                bytes,
                limit,
                products.clone(),
            ));
        }
        totals.push(bytes);
    }
    let check = |id, members: BTreeSet<SegmentId>| {
        let bytes = members
            .iter()
            .fold(0u64, |sum, id| sum.saturating_add(totals[id.0 as usize]));
        if bytes > limit {
            let products = members
                .iter()
                .flat_map(|key| charges[key.0 as usize].iter().copied())
                .collect();
            return Err(web_budget_error(
                pack,
                id,
                WebSegmentLimit::Closure,
                bytes,
                limit,
                products,
            ));
        }
        Ok(())
    };
    for group in &policy.co_resident {
        let mut union = BTreeSet::from([SegmentId::BOOT]);
        let mut root = SegmentId::BOOT;
        for &key in group {
            root = lookup(key).ok_or(WebIntegrityError::Directory(key))?.0;
            if !union.contains(&root) {
                union.extend(closure(root));
            }
        }
        check(root, union)?;
    }
    if totals.iter().copied().fold(0u64, u64::saturating_add) > limit {
        for position in 1..links.len() {
            let id = SegmentId(position as u32);
            let mut members = closure(id);
            members.insert(SegmentId::BOOT);
            check(id, members)?;
        }
    }
    Ok(())
}

pub(super) fn validate_web_input(
    pack: Option<&Pack>,
    id: SegmentId,
    reader: &mut (impl io::Read + Seek),
    encoded: u64,
    count: u32,
    budget: SegmentBudgetConfig,
    mut visit: impl FnMut(&nara_asset::cooked::NpakEntry),
) -> Result<(), DeliveryError> {
    let mut products = Vec::new();
    let mut reader = io::BufReader::new(reader);
    let peak =
        SegmentBudgetConfig::inspect_staged_pack(&mut reader, encoded, count, |entry, scratch| {
            visit(entry);
            products.push((entry.stored_len, scratch as u64, entry.reference()));
        })?;
    validate_input_costs(pack, id, encoded, peak, budget, products)
}

pub(super) fn validate_input_costs(
    pack: Option<&Pack>,
    id: SegmentId,
    encoded: u64,
    peak: u64,
    budget: SegmentBudgetConfig,
    products: Vec<(u64, u64, AssetProductRef)>,
) -> Result<(), DeliveryError> {
    let decode_limit = budget.input_decode_bytes as u64;
    let encoded_limit = pack.map_or(decode_limit, |p| {
        decode_limit.min(p.limits.max_pack_bytes as u64)
    });
    let (budget, bytes, limit) = if encoded > encoded_limit {
        (WebSegmentLimit::Encoded, encoded, encoded_limit)
    } else if peak > decode_limit {
        (WebSegmentLimit::Decode, peak, decode_limit)
    } else {
        return Ok(());
    };
    let products = products
        .into_iter()
        .map(|(stored, scratch, key)| {
            let charge = if budget == WebSegmentLimit::Encoded {
                stored
            } else {
                stored + scratch
            };
            (charge, key)
        })
        .collect();
    Err(web_budget_error(pack, id, budget, bytes, limit, products))
}
