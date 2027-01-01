//! NCSP v1 (little-endian). Magic, u16 version, u32 entry count, u32 module group slots, WGSL, entries,
//! then BLAKE3 over all preceding bytes. Strings and binding lists have u32 lengths.
//! Binding tags are stable wire values independent of Rust enum order.

use nara_core::wire::{ByteReader, WireError};

use super::{
    ComputeShaderBinding, ComputeShaderBindingKind as Kind, ComputeShaderEntry,
    ComputeShaderError::{self, Cooked},
    ComputeShaderStorageAccess as Access, Format, Sample, View,
};
use crate::shader::MAX_SHADER_SOURCE_BYTES;

const MAGIC: &[u8; 4] = b"NCSP";
const VERSION: u16 = 1;
pub(super) const MAX_ENTRIES: usize = 1024;
const MAX_BINDINGS: usize = 1024;
const MAX_BYTES: usize = 4 * MAX_SHADER_SOURCE_BYTES;
// A nonempty name (length + byte), three dimensions, storage and binding count.
const MIN_ENTRY_BYTES: usize = 4 + 1 + 3 * 4 + 4 + 4;
// Group, binding and kind. Every kind appends at least one byte of resource metadata.
const MIN_BINDING_BYTES: usize = 4 + 4 + 1 + 1;

impl From<WireError> for ComputeShaderError {
    fn from(error: WireError) -> Self {
        Cooked(match error {
            WireError::InvalidMagic => "invalid magic",
            WireError::UnsupportedVersion(_) => "unsupported version",
            WireError::Truncated => "truncated payload",
            WireError::TrailingBytes(_) => "unexpected trailing data",
            WireError::InvalidUtf8(_) => "invalid UTF-8",
            _ => "payload exceeds format limits",
        })
    }
}

pub(super) fn validate(
    wgsl: &str,
    entries: &[ComputeShaderEntry],
) -> Result<(), ComputeShaderError> {
    if wgsl.len() > MAX_SHADER_SOURCE_BYTES {
        return Err(ComputeShaderError::SourceLimit);
    }
    if wgsl.trim().is_empty() || wgsl.contains('\0') {
        return Err(Cooked("invalid WGSL source"));
    }
    if !(1..=MAX_ENTRIES).contains(&entries.len())
        || !entries.is_sorted_by(|a, b| a.entry_point < b.entry_point)
    {
        return Err(Cooked("invalid entry count or non-unique entry order"));
    }
    let mut name_budget = wgsl.len();
    for entry in entries {
        if entry.module_bind_groups != entries[0].module_bind_groups
            || entry
                .bindings
                .iter()
                .any(|b| b.group >= entry.module_bind_groups)
        {
            return Err(Cooked("inconsistent module binding range"));
        }
        let name = &entry.entry_point;
        if name.is_empty() || name.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(Cooked("invalid entry name"));
        }
        name_budget = name_budget
            .checked_sub(name.len())
            .ok_or(Cooked("entry names exceed source length"))?;
        if entry.workgroup_size.contains(&0) || !entry.workgroup_storage_bytes.is_multiple_of(16) {
            return Err(Cooked("invalid workgroup dimensions or storage"));
        }
        if entry.bindings.iter().any(|binding| {
            matches!(
                binding.kind,
                Kind::UniformBuffer { min_size: 0 } | Kind::StorageBuffer { min_size: 0, .. }
            )
        }) {
            return Err(Cooked("zero buffer size"));
        }
        if entry.bindings.len() > MAX_BINDINGS
            || !entry
                .bindings
                .is_sorted_by(|a, b| (a.group, a.binding) < (b.group, b.binding))
        {
            return Err(Cooked("invalid binding count or non-unique binding order"));
        }
    }
    Ok(())
}

#[cfg(feature = "shader-reflect")]
pub(super) fn encode(
    wgsl: &str,
    entries: &[ComputeShaderEntry],
) -> Result<Vec<u8>, ComputeShaderError> {
    let mut writer = nara_core::wire::BoundedByteWriter::new(MAX_BYTES);
    writer.put_bytes(MAGIC)?;
    writer.put_u16(VERSION)?;
    writer.put_len_u32(entries.len())?;
    writer.put_u32(entries[0].module_bind_groups)?;
    writer.put_str_u32(wgsl, MAX_SHADER_SOURCE_BYTES)?;
    for entry in entries {
        writer.put_str_u32(&entry.entry_point, wgsl.len())?;
        for dimension in entry.workgroup_size {
            writer.put_u32(dimension)?;
        }
        writer.put_u32(entry.workgroup_storage_bytes)?;
        writer.put_len_u32(entry.bindings.len())?;
        for binding in &entry.bindings {
            writer.put_u32(binding.group)?;
            writer.put_u32(binding.binding)?;
            match binding.kind {
                Kind::UniformBuffer { min_size } => {
                    writer.put_u8(0)?;
                    writer.put_u32(min_size)?;
                }
                Kind::StorageBuffer {
                    read_only,
                    min_size,
                } => {
                    writer.put_u8(if read_only { 1 } else { 2 })?;
                    writer.put_u32(min_size)?;
                }
                Kind::SampledTexture {
                    view,
                    sample,
                    multisampled,
                } => {
                    writer.put_u8(3)?;
                    writer.put_u8(view as u8)?;
                    writer.put_u8(sample as u8)?;
                    writer.put_bool(multisampled)?;
                }
                Kind::StorageTexture {
                    access,
                    view,
                    format,
                } => {
                    writer.put_u8(match access {
                        Access::ReadOnly => 4,
                        Access::WriteOnly => 5,
                        Access::ReadWrite => 6,
                    })?;
                    writer.put_u8(view as u8)?;
                    writer.put_u8(format as u8)?;
                }
                Kind::Sampler { comparison } => {
                    writer.put_u8(7)?;
                    writer.put_bool(comparison)?;
                }
            }
        }
    }
    let digest = blake3::hash(writer.as_slice());
    writer.put_bytes(digest.as_bytes())?;
    Ok(writer.into_bytes())
}

pub(super) fn decode(bytes: &[u8]) -> Result<(&str, Vec<ComputeShaderEntry>), ComputeShaderError> {
    if bytes.len() > MAX_BYTES {
        return Err(Cooked("oversized envelope"));
    }
    let (body, digest) = bytes
        .split_last_chunk::<{ blake3::OUT_LEN }>()
        .ok_or(Cooked("missing digest"))?;
    let mut reader = ByteReader::new(body);
    reader.expect_header(MAGIC, VERSION)?;
    if blake3::hash(body).as_bytes() != digest {
        return Err(Cooked("content digest mismatch"));
    }
    let count = reader.u32()? as usize;
    let module_bind_groups = reader.u32()?;
    let wgsl = reader.str_u32(MAX_SHADER_SOURCE_BYTES)?;
    let mut entries = reader.reserve_vec(count, MAX_ENTRIES, MIN_ENTRY_BYTES)?;
    for _ in 0..count {
        let entry_point = reader.str_u32(wgsl.len())?.to_owned();
        let workgroup_size = [reader.u32()?, reader.u32()?, reader.u32()?];
        let workgroup_storage_bytes = reader.u32()?;
        let count = reader.u32()? as usize;
        let mut bindings = reader.reserve_vec(count, MAX_BINDINGS, MIN_BINDING_BYTES)?;
        for _ in 0..count {
            let group = reader.u32()?;
            let binding = reader.u32()?;
            let kind = match reader.u8()? {
                0 => Kind::UniformBuffer {
                    min_size: reader.u32()?,
                },
                tag @ (1 | 2) => Kind::StorageBuffer {
                    read_only: tag == 1,
                    min_size: reader.u32()?,
                },
                3 => Kind::SampledTexture {
                    view: View::decode(reader.u8()?)?,
                    sample: Sample::decode(reader.u8()?)?,
                    multisampled: reader.bool()?,
                },
                tag @ 4..=6 => Kind::StorageTexture {
                    access: match tag {
                        4 => Access::ReadOnly,
                        5 => Access::WriteOnly,
                        _ => Access::ReadWrite,
                    },
                    view: View::decode(reader.u8()?)?,
                    format: Format::decode(reader.u8()?)?,
                },
                7 => Kind::Sampler {
                    comparison: reader.bool()?,
                },
                _ => return Err(Cooked("unknown binding kind")),
            };
            bindings.push(ComputeShaderBinding {
                group,
                binding,
                kind,
            });
        }
        entries.push(ComputeShaderEntry {
            module_bind_groups,
            entry_point,
            workgroup_size,
            workgroup_storage_bytes,
            bindings,
        });
    }
    reader.finish()?;
    Ok((wgsl, entries))
}
