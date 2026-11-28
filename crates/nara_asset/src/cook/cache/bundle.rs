//! NIC2 payloads use a little-endian `u32` product count, followed by the primary and its
//! subproducts. A product record holds its 32-byte reference, `u64` kind, `u32` dependency
//! count and `u32` byte length, then its dependency references and product bytes.

use std::io::{self, Read, Write};

use crate::{
    AssetProductRef, NpakEntryKind,
    cooked::{MAX_NPAK_ENTRIES, MAX_NPAK_ENTRY_BYTES},
    importer::{ImportedBundle, ImportedProduct},
};

use super::{PayloadReader, read_bytes};

pub(super) const MAX_BUNDLE_BYTES: u64 = 4 * MAX_NPAK_ENTRY_BYTES as u64;
const REFERENCE_BYTES: u64 = 32;
const PRODUCT_HEADER_BYTES: u64 = REFERENCE_BYTES + 8 + 4 + 4;

pub(super) fn write(output: &mut dyn Write, bundle: &ImportedBundle) -> io::Result<()> {
    let count = bundle.subproducts().len() + 1;
    if count > MAX_NPAK_ENTRIES {
        return Err(invalid("import bundle has too many products"));
    }
    bundle.products().try_fold(4u64, |total, product| {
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
        output.write_all(&(product.kind as u64).to_le_bytes())?;
        output.write_all(&(product.dependencies.len() as u32).to_le_bytes())?;
        output.write_all(&(product.bytes.len() as u32).to_le_bytes())?;
        for &dependency in &product.dependencies {
            output.write_all(&dependency.to_bytes())?;
        }
        output.write_all(&product.bytes)?;
    }
    Ok(())
}

pub(super) fn read(input: &mut PayloadReader) -> io::Result<ImportedBundle> {
    let count = u32::from_le_bytes(read_array(input)?) as usize;
    if !(1..=MAX_NPAK_ENTRIES).contains(&count)
        || count as u64 * PRODUCT_HEADER_BYTES > input.remaining()
    {
        return Err(invalid("invalid import bundle product count"));
    }
    let primary = read_product(input)?;
    let mut subproducts = Vec::new();
    subproducts
        .try_reserve_exact(count - 1)
        .map_err(io::Error::other)?;
    for _ in 1..count {
        subproducts.push(read_product(input)?);
    }
    ImportedBundle::new(primary, subproducts)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_product(input: &mut PayloadReader) -> io::Result<ImportedProduct> {
    let reference = read_reference(input)?;
    let kind = kind_from_tag(u64::from_le_bytes(read_array(input)?))?;
    let dependency_count = u32::from_le_bytes(read_array(input)?);
    let byte_count = u32::from_le_bytes(read_array(input)?);
    if byte_count as usize > MAX_NPAK_ENTRY_BYTES
        || u64::from(dependency_count) * REFERENCE_BYTES + u64::from(byte_count) > input.remaining()
    {
        return Err(invalid("invalid import product length"));
    }
    let mut dependencies = Vec::new();
    dependencies
        .try_reserve_exact(dependency_count as usize)
        .map_err(io::Error::other)?;
    for _ in 0..dependency_count {
        dependencies.push(read_reference(input)?);
    }
    let bytes = read_bytes(input, byte_count as usize)?;
    Ok(ImportedProduct::new(reference, kind, bytes, dependencies))
}

fn read_reference(input: &mut PayloadReader) -> io::Result<AssetProductRef> {
    AssetProductRef::from_bytes(read_array(input)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_array<const N: usize>(input: &mut PayloadReader) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn kind_from_tag(tag: u64) -> io::Result<NpakEntryKind> {
    NpakEntryKind::from_wire(tag).ok_or_else(|| invalid("unknown import product kind"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
