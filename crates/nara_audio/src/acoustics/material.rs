#[derive(Clone, Copy, Debug, PartialEq, nara_ecs::Component)]
pub struct AudioAcousticMaterial3d {
    transmission: f32,
    high_frequency_transmission: f32,
}
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("acoustic transmission must be finite and between zero and one")]
pub struct InvalidTransmission;
impl AudioAcousticMaterial3d {
    pub const OPEN: Self = Self::preset(1., 1.);
    pub const GLASS: Self = Self::preset(0.65, 0.35);
    pub const WOOD: Self = Self::preset(0.35, 0.15);
    pub const CONCRETE: Self = Self::preset(0.08, 0.02);
    pub const UNKNOWN: Self = Self::preset(0., 0.);
    const fn preset(transmission: f32, high_frequency_transmission: f32) -> Self {
        Self {
            transmission,
            high_frequency_transmission,
        }
    }
    pub fn new(t: f32, h: f32) -> Result<Self, InvalidTransmission> {
        if (0.0..=1.).contains(&t) && (0.0..=1.).contains(&h) {
            Ok(Self::preset(t, h))
        } else {
            Err(InvalidTransmission)
        }
    }
    pub fn transmission(self) -> f32 {
        self.transmission
    }
    pub fn high_frequency_transmission(self) -> f32 {
        self.high_frequency_transmission
    }
}
