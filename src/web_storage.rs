use nara_scene::save::{
    MAX_SAVE_BYTES, SaveBackend, SaveCopy, SaveError, SaveLocation, SaveSlotName,
};
use web_sys::Storage;

/// Stores NSAV bytes in browser `localStorage` under an origin-scoped namespace.
/// Use a stable, application-specific namespace. Access this backend from the browser window.
#[derive(Debug)]
pub struct WebStorageSaveBackend {
    prefix: String,
}

impl WebStorageSaveBackend {
    /// Opens the namespace and checks availability of `localStorage`.
    pub fn new(namespace: &str) -> Result<Self, SaveError> {
        let backend = Self {
            prefix: format!("nara:{namespace}:"),
        };
        backend.storage()?;
        Ok(backend)
    }

    fn storage(&self) -> Result<Storage, SaveError> {
        let unavailable = || storage_error(&self.prefix, "browser localStorage is unavailable");
        web_sys::window()
            .ok_or_else(unavailable)?
            .local_storage()
            .map_err(|error| storage_error(&self.prefix, format!("{error:?}")))?
            .ok_or_else(unavailable)
    }

    fn key(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> String {
        format!("{}{}", self.prefix, copy.file_name(slot))
    }
}

impl SaveBackend for WebStorageSaveBackend {
    fn read(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<Vec<u8>, SaveError> {
        let key = self.key(slot, copy);
        let Some(value) = self
            .storage()?
            .get_item(&key)
            .map_err(|error| storage_error(&key, format!("{error:?}")))?
        else {
            return Err(SaveError::NotFound(SaveLocation::Slot(key)));
        };
        decode_hex(&value).ok_or(SaveError::Corrupt {
            path: SaveLocation::Slot(key),
            reason: "invalid or oversized NSAV hex data",
        })
    }

    fn write_atomic(
        &self,
        slot: SaveSlotName<'_>,
        copy: SaveCopy,
        bytes: &[u8],
    ) -> Result<(), SaveError> {
        let key = self.key(slot, copy);
        if bytes.len() > MAX_SAVE_BYTES {
            return Err(storage_error(
                &key,
                "NSAV data exceeds the encoded size limit",
            ));
        }
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut value = String::with_capacity(bytes.len() * 2);
        for &byte in bytes {
            value.push(char::from(HEX[usize::from(byte >> 4)]));
            value.push(char::from(HEX[usize::from(byte & 0xf)]));
        }
        self.storage()?
            .set_item(&key, &value)
            .map_err(|error| storage_error(&key, format!("{error:?}")))
    }

    fn remove(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<(), SaveError> {
        let key = self.key(slot, copy);
        self.storage()?
            .remove_item(&key)
            .map_err(|error| storage_error(&key, format!("{error:?}")))
    }

    fn location(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> SaveLocation {
        SaveLocation::Slot(self.key(slot, copy))
    }
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = value.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() || pairs.len() > MAX_SAVE_BYTES {
        return None;
    }
    pairs
        .iter()
        .map(|pair| {
            let [high, low] = pair.map(|digit| char::from(digit).to_digit(16));
            Some(((high? << 4) | low?) as u8)
        })
        .collect()
}

fn storage_error(key: &str, message: impl Into<String>) -> SaveError {
    SaveError::Backend {
        location: SaveLocation::Slot(key.to_owned()),
        message: message.into(),
    }
}
