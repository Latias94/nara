//! Top-left origin, +u right and +v down. UVs span the outer edges of the tile.
use crate::TextureGenError;

pub const MAX_TEXTURE_GEN_DIM: u32 = 8192;
pub const MAX_TEXTURE_GEN_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapMode {
    Repeat,
    Clamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileDomain {
    width: u32,
    height: u32,
    pub wrap: WrapMode,
}

impl TileDomain {
    pub fn new(width: u32, height: u32, wrap: WrapMode) -> Result<Self, TextureGenError> {
        if !(1..=MAX_TEXTURE_GEN_DIM).contains(&width)
            || !(1..=MAX_TEXTURE_GEN_DIM).contains(&height)
            || u64::from(width) * u64::from(height) > MAX_TEXTURE_GEN_PIXELS
        {
            return Err(TextureGenError::InvalidDimensions { width, height });
        }
        Ok(Self {
            width,
            height,
            wrap,
        })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }

    pub fn pixel_count(self) -> usize {
        (self.width * self.height) as usize
    }

    pub fn pixel_center(self, x: u32, y: u32) -> (f32, f32) {
        (
            (x as f32 + 0.5) / self.width as f32,
            (y as f32 + 0.5) / self.height as f32,
        )
    }

    pub fn wrap_index(self, x: i32, y: i32) -> usize {
        let index = |i: i32, n: u32| match self.wrap {
            WrapMode::Repeat => i.rem_euclid(n as i32) as u32,
            WrapMode::Clamp => i.clamp(0, n as i32 - 1) as u32,
        };
        (index(y, self.height) * self.width + index(x, self.width)) as usize
    }

    pub(crate) fn check_size(self, other: Self) -> Result<(), TextureGenError> {
        if self.width != other.width || self.height != other.height {
            return Err(TextureGenError::InvalidParameter(
                "texture dimensions must match",
            ));
        }
        Ok(())
    }

    pub(crate) fn filled<T: Copy>(self, value: T) -> Result<Vec<T>, TextureGenError> {
        let mut values = Vec::new();
        values.try_reserve_exact(self.pixel_count())?;
        values.resize(self.pixel_count(), value);
        Ok(values)
    }
}
