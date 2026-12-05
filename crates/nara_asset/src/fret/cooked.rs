use super::{
    Arc, AssetProductRef, AssetSourcePath, BTreeMap, FretAssetError, FretAssetLink,
    FretDocumentAsset, MAX_FRET_DOCUMENT_BYTES, MAX_FRET_DOCUMENT_FILES, MAX_FRET_LINKS,
    MAX_FRET_PATH_BYTES, MAX_FRET_PRODUCT_BYTES, NpakEntryKind, check_limit,
};

const DOCUMENT_MAGIC: &[u8; 4] = b"NUID";
const VERSION: u16 = 1;
pub(super) const HEADER_BYTES: usize = 6;
pub(super) const LINK_BYTES: usize = 32;

impl FretDocumentAsset {
    pub(super) fn encoded_len(&self) -> usize {
        HEADER_BYTES
            + 2 * size_of::<u16>()
            + string_bytes(self.entry.as_str())
            + self
                .documents
                .iter()
                .map(|(path, data)| string_bytes(path.as_str()) + size_of::<u32>() + data.len())
                .sum::<usize>()
            + self
                .resources
                .keys()
                .map(|path| string_bytes(path.as_str()) + 1 + LINK_BYTES)
                .sum::<usize>()
    }

    /// Encodes a cooked UI document (`NUID`).
    pub fn encode_cooked(&self) -> Result<Vec<u8>, FretAssetError> {
        let mut bytes = output(DOCUMENT_MAGIC, self.encoded_len())?;
        bytes.extend_from_slice(&(self.documents.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&(self.resources.len() as u16).to_le_bytes());
        put_string(&mut bytes, self.entry.as_str());
        for (path, data) in &self.documents {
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
        Ok(bytes)
    }

    /// Decodes a cooked UI document (`NUID`).
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, FretAssetError> {
        let mut reader = Reader::open(bytes, DOCUMENT_MAGIC)?;
        let document_count = reader.u16()? as usize;
        let resource_count = reader.u16()? as usize;
        check_limit(document_count, MAX_FRET_DOCUMENT_FILES, "document count")?;
        check_limit(resource_count, MAX_FRET_LINKS, "resource count")?;
        let entry = AssetSourcePath::new(reader.string()?)?;
        let mut documents = BTreeMap::new();
        for _ in 0..document_count {
            let path = AssetSourcePath::new(reader.string()?)?;
            let size = reader.u32()? as usize;
            check_limit(size, MAX_FRET_DOCUMENT_BYTES, "document bytes")?;
            let data = Arc::from(reader.take(size)?);
            if documents.insert(path.clone(), data).is_some() {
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
        reader.finish()?;
        Self::new(entry, documents, resources)
    }
}

pub(super) fn output(magic: &[u8; 4], size: usize) -> Result<Vec<u8>, FretAssetError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.extend_from_slice(magic);
    bytes.extend_from_slice(&VERSION.to_le_bytes());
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
    pub(super) fn open(bytes: &'a [u8], magic: &[u8; 4]) -> Result<Self, FretAssetError> {
        check_limit(bytes.len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        let mut reader = Self(bytes);
        if &reader.array::<4>()? != magic {
            return Err(FretAssetError::Invalid("incorrect magic"));
        }
        let version = reader.u16()?;
        if version != VERSION {
            return Err(FretAssetError::UnsupportedVersion(version));
        }
        Ok(reader)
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
