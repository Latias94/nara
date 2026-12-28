//! After the manifest, NIC1 v1 stores a little-endian `u32` product count, followed by the
//! primary and its subproducts. A product record holds its 32-byte reference, `u64` kind,
//! `u32` dependency count and `u32` byte length, then its dependency references and bytes.
//! The length's top two bits store the compression hint, with zero meaning `Auto`.

use std::io::{self, Write};

use crate::{
    AssetProductRef, NpakEntryKind, ProductCompression,
    cooked::{MAX_NPAK_ENTRIES, MAX_NPAK_ENTRY_BYTES},
    importer::{ImportedBundle, ImportedProduct},
};

use super::{
    ImportCacheOptions, PayloadReader, check_entry_budget, read_array, read_bytes, reserve_payload,
};

pub(super) const MAX_BUNDLE_BYTES: u64 = 4 * MAX_NPAK_ENTRY_BYTES as u64;
const REFERENCE_BYTES: u64 = 32;
const PRODUCT_HEADER_BYTES: u64 = REFERENCE_BYTES + 8 + 4 + 4;
const COMPRESSION_SHIFT: u32 = 30;
const BYTE_COUNT_MASK: u32 = (1 << COMPRESSION_SHIFT) - 1;
const _: () = assert!(MAX_NPAK_ENTRY_BYTES <= BYTE_COUNT_MASK as usize);

pub(super) fn write(output: &mut dyn Write, bundle: &ImportedBundle) -> io::Result<()> {
    let count = bundle.subproducts().len() + 1;
    if count > MAX_NPAK_ENTRIES {
        return Err(invalid("import bundle has too many products"));
    }
    bundle.products().try_fold(4u64, |total, product| {
        if product.kind.checked_to_wire().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "import product {} has invalid kind {:?}. Custom tags must set bit 63",
                    product.reference, product.kind,
                ),
            ));
        }
        if product.bytes.len() > MAX_NPAK_ENTRY_BYTES {
            return Err(invalid("import product is too large"));
        }
        let dependencies = u32::try_from(product.dependencies.len())
            .map_err(|_| invalid("import product has too many dependencies"))?;
        let size = total
            + PRODUCT_HEADER_BYTES
            + u64::from(dependencies) * REFERENCE_BYTES
            + product.bytes.len() as u64;
        if size > MAX_BUNDLE_BYTES {
            return Err(invalid("import bundle is too large"));
        }
        Ok(size)
    })?;

    output.write_all(&(count as u32).to_le_bytes())?;
    for product in bundle.products() {
        output.write_all(&product.reference.to_bytes())?;
        output.write_all(&product.kind.to_wire().to_le_bytes())?;
        output.write_all(&(product.dependencies.len() as u32).to_le_bytes())?;
        let length_and_hint =
            product.bytes.len() as u32 | ((product.compression as u32) << COMPRESSION_SHIFT);
        output.write_all(&length_and_hint.to_le_bytes())?;
        for &dependency in &product.dependencies {
            output.write_all(&dependency.to_bytes())?;
        }
        output.write_all(&product.bytes)?;
    }
    Ok(())
}

pub(super) fn read(
    input: &mut PayloadReader,
    options: &mut ImportCacheOptions<'_>,
) -> io::Result<ImportedBundle> {
    if input.remaining() > MAX_BUNDLE_BYTES {
        return Err(invalid("import bundle is too large"));
    }
    let count = u32::from_le_bytes(read_array(input)?) as usize;
    if !(1..=MAX_NPAK_ENTRIES).contains(&count)
        || count as u64 * PRODUCT_HEADER_BYTES > input.remaining()
    {
        return Err(invalid("invalid import bundle product count"));
    }
    check_entry_budget(count, options.max_entries)?;
    let mut remaining = options.max_bytes;
    options.check_stop()?;
    let primary = read_product(input, &mut remaining, options)?;
    let mut subproducts = Vec::new();
    subproducts
        .try_reserve_exact(count - 1)
        .map_err(io::Error::other)?;
    for _ in 1..count {
        options.check_stop()?;
        subproducts.push(read_product(input, &mut remaining, options)?);
    }
    ImportedBundle::new(primary, subproducts)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_product(
    input: &mut PayloadReader,
    remaining: &mut usize,
    options: &ImportCacheOptions<'_>,
) -> io::Result<ImportedProduct> {
    let reference = read_reference(input)?;
    let kind = kind_from_tag(u64::from_le_bytes(read_array(input)?))?;
    let dependency_count = u32::from_le_bytes(read_array(input)?);
    let length_and_hint = u32::from_le_bytes(read_array(input)?);
    let byte_count = length_and_hint & BYTE_COUNT_MASK;
    options.check_product_size(kind, byte_count as usize)?;
    let compression = match length_and_hint >> COMPRESSION_SHIFT {
        0 => ProductCompression::Auto,
        1 => ProductCompression::None,
        2 => ProductCompression::Lz4,
        _ => ProductCompression::Zstd,
    };
    if byte_count as usize > MAX_NPAK_ENTRY_BYTES
        || u64::from(dependency_count) * REFERENCE_BYTES + u64::from(byte_count) > input.remaining()
    {
        return Err(invalid("invalid import product length"));
    }
    super::reserve_dependencies(remaining, dependency_count as usize)?;
    reserve_payload(remaining, byte_count as usize)?;
    let mut dependencies = Vec::new();
    dependencies
        .try_reserve_exact(dependency_count as usize)
        .map_err(io::Error::other)?;
    for _ in 0..dependency_count {
        dependencies.push(read_reference(input)?);
    }
    let bytes = read_bytes(input, byte_count as usize)?;
    Ok(ImportedProduct::new(reference, kind, bytes, dependencies).with_compression(compression))
}

fn read_reference(input: &mut PayloadReader) -> io::Result<AssetProductRef> {
    AssetProductRef::from_bytes(read_array(input)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn kind_from_tag(tag: u64) -> io::Result<NpakEntryKind> {
    NpakEntryKind::from_wire(tag).ok_or_else(|| invalid("unknown import product kind"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
