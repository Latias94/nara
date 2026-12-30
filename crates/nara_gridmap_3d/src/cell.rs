use crate::{GridOrientation, GridTopology};
use std::num::NonZeroU16;
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaletteId(NonZeroU16);
impl PaletteId {
    pub const MAX_RAW: u16 = 0xfffe;
    pub const fn new(raw: u16) -> Option<Self> {
        match NonZeroU16::new(raw) {
            Some(n) if raw <= Self::MAX_RAW => Some(Self(n)),
            _ => None,
        }
    }
    pub const fn try_new(raw: u16) -> Result<Self, crate::GridMap3dError> {
        match Self::new(raw) {
            Some(id) => Ok(id),
            None => Err(crate::GridMap3dError::InvalidEntry(raw)),
        }
    }
    pub const fn get(self) -> u16 {
        self.0.get()
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CellFlags(u8);
impl CellFlags {
    pub const fn bits(self) -> u8 {
        self.0
    }
    pub fn from_bits(x: u8) -> Option<Self> {
        (x < 4).then_some(Self(x))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GridCellValue {
    pub palette_id: PaletteId,
    pub orientation: GridOrientation,
    pub layer: u8,
    pub flags: CellFlags,
}
impl GridCellValue {
    pub const fn new(palette_id: PaletteId) -> Self {
        Self {
            palette_id,
            orientation: GridOrientation::IDENTITY,
            layer: 0,
            flags: CellFlags(0),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    Air,
    Anchor {
        palette_id: PaletteId,
        orientation: GridOrientation,
        layer: u8,
        flags: CellFlags,
    },
    Follower {
        offset: [i8; 3],
        blocks_los_hint: bool,
    },
}
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct PackedCell(u32);
impl PackedCell {
    pub const AIR: Self = Self(0);
    pub fn raw(self) -> u32 {
        self.0
    }
    pub fn anchor(v: GridCellValue) -> Self {
        Self(
            u32::from(v.palette_id.get())
                | (u32::from(v.orientation.raw()) << 16)
                | (u32::from(v.layer) << 22)
                | (u32::from(v.flags.bits()) << 30),
        )
    }
    pub fn follower(offset: [i8; 3], blocks_los_hint: bool) -> Option<Self> {
        if offset == [0; 3] || offset.iter().any(|n| !(-16..=15).contains(n)) {
            return None;
        }
        let [x, y, z] = offset.map(|d| (d as u32) & 31);
        Some(Self(
            65535 | (x << 16) | (y << 21) | (z << 26) | (u32::from(blocks_los_hint) << 31),
        ))
    }
    pub fn from_raw(raw: u32, t: GridTopology) -> Option<Self> {
        let c = Self(raw);
        match raw as u16 {
            0 => (raw == 0).then_some(c),
            65535 => c.offset().filter(|o| *o != [0; 3]).map(|_| c),
            _ => GridOrientation::decode(t, ((raw >> 16) & 63) as u8).map(|_| c),
        }
    }
    pub fn offset(self) -> Option<[i8; 3]> {
        (self.0 as u16 == 65535).then(|| [16, 21, 26].map(|s| ((self.0 >> s) as i8) << 3 >> 3))
    }
    pub fn value(self) -> Option<GridCellValue> {
        Some(GridCellValue {
            palette_id: PaletteId::new(self.0 as u16)?,
            orientation: GridOrientation::from_raw_cube(((self.0 >> 16) & 63) as u8)?,
            layer: (self.0 >> 22) as u8,
            flags: CellFlags((self.0 >> 30) as u8),
        })
    }
    pub fn kind(self) -> CellKind {
        if let Some(GridCellValue {
            palette_id,
            orientation,
            layer,
            flags,
        }) = self.value()
        {
            CellKind::Anchor {
                palette_id,
                orientation,
                layer,
                flags,
            }
        } else if let Some(offset) = self.offset() {
            CellKind::Follower {
                offset,
                blocks_los_hint: self.0 >> 31 != 0,
            }
        } else {
            CellKind::Air
        }
    }
}
