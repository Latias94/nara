//! Lossless, deterministic line-run deduplication for compiled builtin WGSL catalogs.

use std::collections::HashMap;

#[path = "dedup_decode.rs"]
pub(crate) mod pool_decoder;

pub(crate) const DECODER_SOURCE: &str = include_str!("dedup_decode.rs");

const MIN_MATCH_LINES: usize = 2;
const MIN_MATCH_BYTES: u32 = 8;

/// Deduplicated UTF-8 string pool and per-shader LEB128 span streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EncodedPool {
    pub(crate) pool: String,
    pub(crate) ops: Vec<u8>,
    pub(crate) offsets: Vec<u32>,
}

/// Packs `sources` into a single contiguous UTF-8 pool plus compact `(offset, len)` span streams.
///
/// The pool is seeded verbatim with the longest source so repeated structural lines (such as `}`)
/// remain adjacent inside long runs. Subsequent sources append only lines without a multi-line or
/// multi-byte match in the pool, and every source is encoded with greedy longest-run matches whose
/// adjacent pool slices are coalesced.
pub(crate) fn encode(sources: &[&str]) -> Result<EncodedPool, String> {
    let mut line_interner: HashMap<&str, u32> = HashMap::new();
    let mut line_texts: Vec<&str> = Vec::new();
    let mut tokenized: Vec<Vec<u32>> = Vec::with_capacity(sources.len());

    for &source in sources {
        let mut ids = Vec::new();
        for line in source.split_inclusive('\n') {
            let id = match line_interner.get(line) {
                Some(&id) => id,
                None => {
                    let id = u32::try_from(line_texts.len())
                        .map_err(|_| "deduplicated shader catalog exceeds u32 line limit")?;
                    line_interner.insert(line, id);
                    line_texts.push(line);
                    id
                }
            };
            ids.push(id);
        }
        tokenized.push(ids);
    }

    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by(|&a, &b| {
        sources[b]
            .len()
            .cmp(&sources[a].len())
            .then_with(|| a.cmp(&b))
    });

    let mut pool = String::new();
    let mut pool_ids: Vec<u32> = Vec::new();
    let mut pool_offsets: Vec<u32> = vec![0];
    let mut positions: Vec<Vec<usize>> = vec![Vec::new(); line_texts.len()];

    if let Some(&first) = order.first() {
        for &id in &tokenized[first] {
            append_pool_line(
                id,
                line_texts[id as usize],
                &mut pool,
                &mut pool_ids,
                &mut pool_offsets,
                &mut positions,
            )?;
        }
    }

    for &index in order.iter().skip(1) {
        let ids = &tokenized[index];
        let mut j = 0;
        while j < ids.len() {
            let candidates = &positions[ids[j] as usize];
            if let Some((_, best_len, best_bytes)) =
                longest_match(ids, j, candidates, &pool_ids, &pool_offsets, 0)
                && (best_len >= MIN_MATCH_LINES || best_bytes >= MIN_MATCH_BYTES)
            {
                j += best_len;
            } else {
                let id = ids[j];
                append_pool_line(
                    id,
                    line_texts[id as usize],
                    &mut pool,
                    &mut pool_ids,
                    &mut pool_offsets,
                    &mut positions,
                )?;
                j += 1;
            }
        }
    }

    let mut ops = Vec::new();
    let mut offsets = Vec::with_capacity(sources.len() + 1);
    offsets.push(0);

    for (&source, ids) in sources.iter().zip(&tokenized) {
        let decoded_len = u32::try_from(source.len())
            .map_err(|_| "deduplicated shader source exceeds u32 byte limit")?;
        let mut spans: Vec<(u32, u32)> = Vec::new();
        let mut cursor = 0u32;
        let mut j = 0;
        while j < ids.len() {
            let candidates = &positions[ids[j] as usize];
            let (best_p, best_len, best_bytes) =
                longest_match(ids, j, candidates, &pool_ids, &pool_offsets, cursor)
                    .ok_or("deduplicated shader line missing from pool")?;
            let offset = pool_offsets[best_p];
            if let Some(last) = spans.last_mut()
                && last.0.checked_add(last.1) == Some(offset)
            {
                last.1 += best_bytes;
            } else {
                spans.push((offset, best_bytes));
            }
            cursor = offset + best_bytes;
            j += best_len;
        }
        if !spans.is_empty() {
            encode_varint(&mut ops, decoded_len);
            for (offset, len) in spans {
                encode_varint(&mut ops, offset);
                encode_varint(&mut ops, len);
            }
        }
        offsets.push(
            u32::try_from(ops.len())
                .map_err(|_| "deduplicated shader op stream exceeds u32 byte limit")?,
        );
    }

    Ok(EncodedPool { pool, ops, offsets })
}

/// Verifies that decoding every entry in `encoded` reproduces `expected` byte-for-byte.
pub(crate) fn verify(
    encoded: &EncodedPool,
    names: &[&str],
    expected: &[&str],
) -> Result<(), String> {
    if names.len() != expected.len() || encoded.offsets.len() != expected.len() + 1 {
        return Err("deduplicated shader table length mismatch".into());
    }
    for (index, (&name, &source)) in names.iter().zip(expected).enumerate() {
        let start = encoded.offsets[index] as usize;
        let end = encoded.offsets[index + 1] as usize;
        let decoded = pool_decoder::decode_shader(&encoded.pool, &encoded.ops, start, end);
        if decoded != source {
            return Err(format!(
                "deduplicated shader {name} failed round-trip check (expected {} bytes, got {} bytes)",
                source.len(),
                decoded.len(),
            ));
        }
    }
    Ok(())
}

fn append_pool_line(
    id: u32,
    line: &str,
    pool: &mut String,
    pool_ids: &mut Vec<u32>,
    pool_offsets: &mut Vec<u32>,
    positions: &mut [Vec<usize>],
) -> Result<(), String> {
    let slot = pool_ids.len();
    pool.push_str(line);
    let end =
        u32::try_from(pool.len()).map_err(|_| "deduplicated shader pool exceeds u32 byte limit")?;
    pool_ids.push(id);
    pool_offsets.push(end);
    positions[id as usize].push(slot);
    Ok(())
}

fn longest_match(
    ids: &[u32],
    start: usize,
    candidates: &[usize],
    pool_ids: &[u32],
    pool_offsets: &[u32],
    cursor: u32,
) -> Option<(usize, usize, u32)> {
    let max_possible = ids.len() - start;
    let mut best: Option<(usize, usize, u32)> = None;
    for &pos in candidates {
        let limit = max_possible.min(pool_ids.len() - pos);
        let dist = pool_offsets[pos].abs_diff(cursor);
        if let Some((_, best_len, best_dist)) = best {
            if limit < best_len || (limit == best_len && dist >= best_dist) {
                continue;
            }
            if pool_ids[pos + best_len - 1] != ids[start + best_len - 1] {
                continue;
            }
        }
        let mut len = 1;
        while len < limit && pool_ids[pos + len] == ids[start + len] {
            len += 1;
        }
        let replace = match best {
            None => true,
            Some((_, best_len, best_dist)) => {
                len > best_len || (len == best_len && dist < best_dist)
            }
        };
        if replace {
            best = Some((pos, len, dist));
            if len == max_possible && dist == 0 {
                break;
            }
        }
    }
    best.map(|(pos, len, _)| (pos, len, pool_offsets[pos + len] - pool_offsets[pos]))
}

fn encode_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[cfg(test)]
#[path = "../tests/unit/dedup.rs"]
mod tests;
