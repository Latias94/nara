//! Web residency, dependency closure, encoded input and decode budgets.

use std::io::{self, Seek};

use nara_asset::{
    AssetProductRef,
    cooked::{SegmentBudgetConfig, SegmentId},
};
use nara_scene::cooked::boot::{BOOT_INDEX_PRODUCT, encode_boot_index};

use super::{DeliveryError, Grouping, Pack};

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

fn web_budget_error(
    pack: &Pack,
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
        .map(|(cost, key)| match pack.paths.get(&key.source_id()) {
            Some(path) => format!("{path} ({key}, {cost} bytes)"),
            None => format!("{key} ({cost} bytes)"),
        })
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
    validate_residency(grouping, budget, &decoded_len)
}

fn validate_residency(
    grouping: &Grouping<'_>,
    budget: SegmentBudgetConfig,
    decoded_len: &dyn Fn(AssetProductRef) -> u64,
) -> Result<(), DeliveryError> {
    let mut charges = Vec::with_capacity(grouping.groups.len());
    let mut links = Vec::with_capacity(grouping.groups.len());
    let mut totals = Vec::with_capacity(grouping.groups.len());
    let limit = budget.resident_output_bytes as u64;
    for (position, members) in grouping.groups.iter().enumerate() {
        let id = SegmentId(position as u32);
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
        let bytes = products.iter().map(|(cost, _)| cost).sum::<u64>();
        if bytes > limit {
            return Err(web_budget_error(
                grouping.pack,
                id,
                WebSegmentLimit::Resident,
                bytes,
                limit,
                products,
            ));
        }
        charges.push(products);
        totals.push(bytes);
        links.push(grouping.links(id));
    }
    if totals.iter().sum::<u64>() <= limit {
        return Ok(());
    }
    for position in 1..links.len() {
        let id = SegmentId(position as u32);
        let (bytes, closure) = SegmentBudgetConfig::web_resident_peak(
            id,
            |key| links.get(key.0 as usize).map(Vec::as_slice),
            |key| totals[key.0 as usize],
        )
        .expect("grouping assigns every dependency to a segment");
        if bytes > limit {
            let products = closure
                .iter()
                .flat_map(|key| charges[key.0 as usize].iter().copied())
                .collect();
            return Err(web_budget_error(
                grouping.pack,
                id,
                WebSegmentLimit::Closure,
                bytes,
                limit,
                products,
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_web_input(
    pack: &Pack,
    id: SegmentId,
    reader: &mut (impl io::Read + Seek),
    encoded: u64,
    count: u32,
    budget: SegmentBudgetConfig,
) -> Result<(), DeliveryError> {
    let mut products = Vec::new();
    let mut reader = io::BufReader::new(reader);
    let peak =
        SegmentBudgetConfig::inspect_staged_pack(&mut reader, encoded, count, |entry, scratch| {
            products.push((entry.stored_len, scratch as u64, entry.reference()));
        })?;
    let decode_limit = budget.input_decode_bytes as u64;
    let encoded_limit = decode_limit.min(pack.limits.max_pack_bytes as u64);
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
