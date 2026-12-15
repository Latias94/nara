use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};

use super::{
    Arc, AssetProductRef, AssetSourcePath, BTreeMap, FretAssetError, FretAssetLink,
    FretDocumentAsset, FretHostBindings, MAX_FRET_DOCUMENT_FILES, MAX_FRET_LINKS,
    MAX_FRET_PATH_BYTES, MAX_FRET_PRODUCT_BYTES, NpakEntryKind, check_limit,
};

const DOCUMENT_MAGIC: &[u8; 4] = b"NUID";
const DOCUMENT_VERSION: u16 = 1;
pub(super) const HEADER_BYTES: usize = 6;
pub(super) const LINK_BYTES: usize = 32;

impl FretDocumentAsset {
    pub(super) fn encoded_len(&self) -> usize {
        HEADER_BYTES
            + 2 * size_of::<u16>()
            + size_of::<u32>()
            + self.fretb.len()
            + names_bytes(&self.bindings.externs)
            + names_bytes(&self.bindings.actions)
            + size_of::<u16>()
            + self
                .bindings
                .record_fields
                .values()
                .map(|fields| size_of::<u16>() + names_bytes(fields))
                .sum::<usize>()
            + self
                .embedded
                .iter()
                .map(|(path, data)| string_bytes(path.as_str()) + size_of::<u32>() + data.len())
                .sum::<usize>()
            + self
                .resources
                .keys()
                .map(|path| string_bytes(path.as_str()) + 1 + LINK_BYTES)
                .sum::<usize>()
            + names_bytes(&self.internal_row_entries)
    }

    /// Encodes a cooked UI document (`NUID`).
    pub fn encode_cooked(&self) -> Result<Vec<u8>, FretAssetError> {
        let mut writer = output(DOCUMENT_MAGIC, DOCUMENT_VERSION, self.encoded_len())?;
        writer
            .put_len_u16(self.embedded.len())
            .map_err(map_wire_err)?;
        writer
            .put_len_u16(self.resources.len())
            .map_err(map_wire_err)?;
        writer.put_len_u32(self.fretb.len()).map_err(map_wire_err)?;
        writer.put_bytes(&self.fretb).map_err(map_wire_err)?;
        put_names(&mut writer, &self.bindings.externs)?;
        put_names(&mut writer, &self.bindings.actions)?;
        writer
            .put_len_u16(self.bindings.record_fields.len())
            .map_err(map_wire_err)?;
        for (id, fields) in &self.bindings.record_fields {
            writer.put_u16(*id).map_err(map_wire_err)?;
            put_names(&mut writer, fields)?;
        }
        for (path, data) in &self.embedded {
            put_string(&mut writer, path.as_str())?;
            writer.put_len_u32(data.len()).map_err(map_wire_err)?;
            writer.put_bytes(data).map_err(map_wire_err)?;
        }
        for (path, link) in &self.resources {
            put_string(&mut writer, path.as_str())?;
            let tag = u8::try_from(link.kind.to_wire())
                .map_err(|_| FretAssetError::UnsupportedLink(link.kind))?;
            writer.put_u8(tag).map_err(map_wire_err)?;
            writer
                .put_bytes(&link.product.to_bytes())
                .map_err(map_wire_err)?;
        }
        put_names(&mut writer, &self.internal_row_entries)?;
        Ok(writer.into_bytes())
    }

    /// Decodes a cooked UI document (`NUID`).
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, FretAssetError> {
        let mut reader = Reader::open(bytes, DOCUMENT_MAGIC, DOCUMENT_VERSION)?;
        let file_count = reader.u16()? as usize;
        let resource_count = reader.u16()? as usize;
        check_limit(file_count, MAX_FRET_DOCUMENT_FILES, "embedded file count")?;
        check_limit(resource_count, MAX_FRET_LINKS, "resource count")?;
        let size = reader.u32()? as usize;
        let fretb = Arc::from(reader.take(size)?);
        let externs = reader.names()?;
        let actions = reader.names()?;
        let count = reader.u16()? as usize;
        check_limit(count, MAX_FRET_LINKS, "host record count")?;
        let mut record_fields = BTreeMap::new();
        for _ in 0..count {
            let id = reader.u16()?;
            if record_fields.insert(id, reader.names()?).is_some() {
                return Err(FretAssetError::Invalid("duplicate host record ID"));
            }
        }
        let bindings = FretHostBindings {
            externs,
            actions,
            record_fields,
        };
        let mut embedded = BTreeMap::new();
        for _ in 0..file_count {
            let path = AssetSourcePath::new(reader.string()?)?;
            let size = reader.u32()? as usize;
            let data = Arc::from(reader.take(size)?);
            if embedded.insert(path.clone(), data).is_some() {
                return Err(FretAssetError::DuplicateUri(path));
            }
        }
        let mut resources = BTreeMap::new();
        for _ in 0..resource_count {
            let path = AssetSourcePath::new(reader.string()?)?;
            let kind = NpakEntryKind::from_wire(u64::from(reader.byte()?))
                .ok_or(FretAssetError::Invalid("unknown resource kind"))?;
            let product = reader.product()?;
            if resources
                .insert(path.clone(), FretAssetLink { kind, product })
                .is_some()
            {
                return Err(FretAssetError::DuplicateUri(path));
            }
        }
        let internal_row_entries = reader.names()?;
        reader.finish()?;
        Self::new(fretb, bindings, embedded, resources)?
            .with_internal_row_entries(internal_row_entries)
    }
}

fn names_bytes(names: &[String]) -> usize {
    size_of::<u16>() + names.iter().map(|name| string_bytes(name)).sum::<usize>()
}

fn put_names(writer: &mut BoundedByteWriter, names: &[String]) -> Result<(), FretAssetError> {
    writer.put_len_u16(names.len()).map_err(map_wire_err)?;
    for name in names {
        put_string(writer, name)?;
    }
    Ok(())
}

pub(super) fn output(
    magic: &[u8; 4],
    version: u16,
    size: usize,
) -> Result<BoundedByteWriter, FretAssetError> {
    check_limit(size, MAX_FRET_PRODUCT_BYTES, "product bytes")?;
    let mut writer =
        BoundedByteWriter::with_capacity(size, MAX_FRET_PRODUCT_BYTES).map_err(map_wire_err)?;
    writer.put_bytes(magic).map_err(map_wire_err)?;
    writer.put_u16(version).map_err(map_wire_err)?;
    Ok(writer)
}

pub(super) const fn string_bytes(value: &str) -> usize {
    size_of::<u16>() + value.len()
}

pub(super) fn put_string(
    writer: &mut BoundedByteWriter,
    value: &str,
) -> Result<(), FretAssetError> {
    writer
        .put_str_u16(value, MAX_FRET_PATH_BYTES)
        .map_err(map_wire_err)
}

pub(super) fn map_wire_err(error: WireError) -> FretAssetError {
    match error {
        WireError::InvalidMagic => FretAssetError::Invalid("incorrect magic"),
        WireError::UnsupportedVersion(version) => FretAssetError::UnsupportedVersion(version),
        WireError::Truncated => FretAssetError::Invalid("truncated payload"),
        WireError::TrailingBytes(_) => FretAssetError::Invalid("trailing payload"),
        WireError::InvalidUtf8(err) => err.into(),
        WireError::NonFiniteFloat => FretAssetError::Invalid("non-finite float"),
        WireError::LimitExceeded { limit, .. } => FretAssetError::Limit {
            what: "product bytes",
            maximum: limit,
        },
        WireError::IntegerOverflow => FretAssetError::Invalid("integer overflow"),
        WireError::AllocationFailed => FretAssetError::Invalid("could not allocate decode buffer"),
    }
}

pub(super) struct Reader<'a>(ByteReader<'a>);

impl<'a> Reader<'a> {
    pub(super) fn open(
        bytes: &'a [u8],
        magic: &[u8; 4],
        expected_version: u16,
    ) -> Result<Self, FretAssetError> {
        check_limit(bytes.len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        let mut reader = Self(ByteReader::new(bytes));
        reader
            .0
            .expect_header(magic, expected_version)
            .map_err(map_wire_err)?;
        Ok(reader)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], FretAssetError> {
        self.0.take(length).map_err(map_wire_err)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], FretAssetError> {
        self.0.array().map_err(map_wire_err)
    }

    pub(super) fn byte(&mut self) -> Result<u8, FretAssetError> {
        self.0.u8().map_err(map_wire_err)
    }

    pub(super) fn u16(&mut self) -> Result<u16, FretAssetError> {
        self.0.u16().map_err(map_wire_err)
    }

    pub(super) fn u32(&mut self) -> Result<u32, FretAssetError> {
        self.0.u32().map_err(map_wire_err)
    }

    pub(super) fn floats(&mut self) -> Result<[f32; 4], FretAssetError> {
        self.0.floats().map_err(map_wire_err)
    }

    pub(super) fn string(&mut self) -> Result<&'a str, FretAssetError> {
        let length = usize::from(self.u16()?);
        check_limit(length, MAX_FRET_PATH_BYTES, "string bytes")?;
        Ok(std::str::from_utf8(self.take(length)?)?)
    }

    fn names(&mut self) -> Result<Vec<String>, FretAssetError> {
        let count = usize::from(self.u16()?);
        check_limit(count, MAX_FRET_LINKS, "host name count")?;
        let mut out = self
            .0
            .reserve_vec::<String>(count, MAX_FRET_LINKS, size_of::<u16>())
            .map_err(map_wire_err)?;
        for _ in 0..count {
            out.push(self.string()?.to_owned());
        }
        Ok(out)
    }

    pub(super) fn product(&mut self) -> Result<AssetProductRef, FretAssetError> {
        Ok(AssetProductRef::from_bytes(self.array()?)?)
    }

    pub(super) fn remaining(&self) -> usize {
        self.0.remaining()
    }

    pub(super) fn finish(self) -> Result<(), FretAssetError> {
        self.0.finish().map_err(map_wire_err)
    }
}
