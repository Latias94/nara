//! Shared wire descriptors and checked little-endian framing.
#[cfg(feature = "ecs")]
mod ecs;
#[cfg(feature = "ecs")]
pub use ecs::*;
pub mod manifest;
pub mod projection;
use crate::NetError;
pub use manifest::*;
pub use projection::*;
pub use reelback::wire::SchemaTable;
pub(crate) struct Reader<'a>(pub &'a [u8]);
impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], NetError> {
        let (v, rest) = self
            .0
            .split_at_checked(n)
            .ok_or(NetError::Malformed("truncated record"))?;
        self.0 = rest;
        Ok(v)
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], NetError> {
        self.take(N)?
            .try_into()
            .map_err(|_| NetError::Malformed("invalid width"))
    }
    pub fn u8(&mut self) -> Result<u8, NetError> {
        Ok(self.array::<1>()?[0])
    }
    pub fn u16(&mut self) -> Result<u16, NetError> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    pub fn u32(&mut self) -> Result<u32, NetError> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    pub fn u64(&mut self) -> Result<u64, NetError> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    pub fn entity(&mut self) -> Result<reelback_core::EntityKey, NetError> {
        reelback_core::EntityKey::try_from_raw(self.u64()?, self.u32()?)
            .ok_or(NetError::Malformed("zero entity"))
    }
    pub fn finish(self) -> Result<(), NetError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(NetError::Malformed("trailing data"))
        }
    }
}
pub(crate) fn put_entity(out: &mut Vec<u8>, e: reelback_core::EntityKey) {
    out.extend(e.network_id.get().to_le_bytes());
    out.extend(e.spawn_incarnation.to_le_bytes());
}
