use nara_ecs::Resource;
#[derive(Clone, Copy, Debug, Resource)]
pub struct AudioAcousticBudget {
    pub gameplay_rays_per_tick: u16,
    pub realtime_rays_per_frame: u16,
    pub max_active_probes: u16,
    pub max_zone_sends_per_voice: u8,
    pub max_stale_ticks: u16,
}
impl Default for AudioAcousticBudget {
    fn default() -> Self {
        let web = cfg!(target_family = "wasm");
        Self {
            gameplay_rays_per_tick: if web { 32 } else { 128 },
            realtime_rays_per_frame: if web { 16 } else { 64 },
            max_active_probes: 512,
            max_zone_sends_per_voice: if web { 2 } else { 4 },
            max_stale_ticks: 16,
        }
    }
}
/// Dynamic ceiling for presentation probes only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Resource)]
pub enum AudioAcousticQuality {
    #[default]
    High,
    Medium,
    Low,
    Cached,
    Disabled,
}
impl AudioAcousticQuality {
    pub fn rays(self) -> u16 {
        match self {
            Self::High => 5,
            Self::Medium => 3,
            Self::Low => 1,
            _ => 0,
        }
    }
    pub fn fit(self, available: u16, spread: f32) -> Self {
        if self == Self::Disabled {
            return self;
        }
        let limit = available.min(self.rays());
        if limit == 0 {
            Self::Cached
        } else if !spread.is_finite() || spread <= 0. || limit < 3 {
            Self::Low
        } else if limit < 5 {
            Self::Medium
        } else {
            Self::High
        }
    }
}
