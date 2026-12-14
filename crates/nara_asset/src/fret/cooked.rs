use super::{
    Arc, AssetProductRef, AssetSourcePath, BTreeMap, FretAssetError, FretAssetLink,
    FretDocumentAsset, FretHostBindings, MAX_FRET_DOCUMENT_FILES, MAX_FRET_LINKS,
    MAX_FRET_PATH_BYTES, MAX_FRET_PRODUCT_BYTES, NpakEntryKind, check_limit,
};

const DOCUMENT_MAGIC: &[u8; 4] = b"NUID";
const DOCUMENT_VERSION: u16 = 2;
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
        let mut bytes = output(DOCUMENT_MAGIC, DOCUMENT_VERSION, self.encoded_len())?;
        bytes.extend_from_slice(&(self.embedded.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(self.resources.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(self.fretb.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.fretb);
        put_names(&mut bytes, &self.bindings.externs);
        put_names(&mut bytes, &self.bindings.actions);
        bytes.extend_from_slice(&(self.bindings.record_fields.len() as u16).to_le_bytes());
        for (id, fields) in &self.bindings.record_fields {
            bytes.extend_from_slice(&id.to_le_bytes());
            put_names(&mut bytes, fields);
        }
        for (path, data) in &self.embedded {
            put_string(&mut bytes, path.as_str());
            bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
            bytes.extend_from_slice(data);
        }
        for (path, link) in &self.resources {
            put_string(&mut bytes, path.as_str());
            let tag = u8::try_from(link.kind.to_wire())
                .map_err(|_| FretAssetError::UnsupportedLink(link.kind))?;
            bytes.push(tag);
            bytes.extend_from_slice(&link.product.to_bytes());
        }
        put_names(&mut bytes, &self.internal_row_entries);
        Ok(bytes)
    }

    /// Decodes a cooked UI document (`NUID`).
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, FretAssetError> {
        let (mut reader, version) = Reader::open(bytes, DOCUMENT_MAGIC, DOCUMENT_VERSION)?;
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
        let internal_row_entries = if version >= 2 {
            reader.names()?
        } else {
            Vec::new()
        };
        reader.finish()?;
        Self::new(fretb, bindings, embedded, resources)?
            .with_internal_row_entries(internal_row_entries)
    }
}

fn names_bytes(names: &[String]) -> usize {
    size_of::<u16>() + names.iter().map(|name| string_bytes(name)).sum::<usize>()
}

fn put_names(bytes: &mut Vec<u8>, names: &[String]) {
    bytes.extend_from_slice(&(names.len() as u16).to_le_bytes());
    for name in names {
        put_string(bytes, name);
    }
}

pub(super) fn output(
    magic: &[u8; 4],
    version: u16,
    size: usize,
) -> Result<Vec<u8>, FretAssetError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.extend_from_slice(magic);
    bytes.extend_from_slice(&version.to_le_bytes());
    Ok(bytes)
}

pub(super) const fn string_bytes(value: &str) -> usize {
    size_of::<u16>() + value.len()
}

pub(super) fn put_string(bytes: &mut Vec<u8>, value: &str) {
    bytes.extend_from_slice(&(value.len() as u16).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
}

pub(super) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn open(
        bytes: &'a [u8],
        magic: &[u8; 4],
        max_version: u16,
    ) -> Result<(Self, u16), FretAssetError> {
        check_limit(bytes.len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        let mut reader = Self(bytes);
        if &reader.array::<4>()? != magic {
            return Err(FretAssetError::Invalid("incorrect magic"));
        }
        let version = reader.u16()?;
        if !(1..=max_version).contains(&version) {
            return Err(FretAssetError::UnsupportedVersion(version));
        }
        Ok((reader, version))
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], FretAssetError> {
        let (data, rest) = self
            .0
            .split_at_checked(length)
            .ok_or(FretAssetError::Invalid("truncated payload"))?;
        self.0 = rest;
        Ok(data)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], FretAssetError> {
        let (data, rest) = self
            .0
            .split_first_chunk::<N>()
            .ok_or(FretAssetError::Invalid("truncated payload"))?;
        self.0 = rest;
        Ok(*data)
    }

    pub(super) fn byte(&mut self) -> Result<u8, FretAssetError> {
        self.array().map(u8::from_le_bytes)
    }

    pub(super) fn u16(&mut self) -> Result<u16, FretAssetError> {
        self.array().map(u16::from_le_bytes)
    }

    pub(super) fn u32(&mut self) -> Result<u32, FretAssetError> {
        self.array().map(u32::from_le_bytes)
    }

    pub(super) fn floats(&mut self) -> Result<[f32; 4], FretAssetError> {
        let mut values = [0.0; 4];
        for value in &mut values {
            *value = f32::from_le_bytes(self.array()?);
        }
        Ok(values)
    }

    pub(super) fn string(&mut self) -> Result<&'a str, FretAssetError> {
        let length = self.u16()? as usize;
        check_limit(length, MAX_FRET_PATH_BYTES, "string bytes")?;
        Ok(std::str::from_utf8(self.take(length)?)?)
    }

    fn names(&mut self) -> Result<Vec<String>, FretAssetError> {
        let count = self.u16()? as usize;
        check_limit(count, MAX_FRET_LINKS, "host name count")?;
        (0..count)
            .map(|_| self.string().map(str::to_owned))
            .collect()
    }

    pub(super) fn product(&mut self) -> Result<AssetProductRef, FretAssetError> {
        Ok(AssetProductRef::from_bytes(self.array()?)?)
    }

    pub(super) fn finish(self) -> Result<(), FretAssetError> {
        if !self.0.is_empty() {
            return Err(FretAssetError::Invalid("trailing payload"));
        }
        Ok(())
    }
}
