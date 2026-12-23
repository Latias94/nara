use std::{env, io, str::FromStr};

use serde::{Deserialize, Serialize};

use super::wire::invalid;

pub const DEV_LAUNCH_CONFIG_ENV: &str = "NARA_DEV_LAUNCH_CONFIG";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevLaunchMode {
    Headless,
    Offscreen,
    #[default]
    Windowed,
}

impl DevLaunchMode {
    /// Rejects desktop-only verification before installing presentation systems.
    pub fn require_windowed(self, flag: &str) -> io::Result<()> {
        if self != Self::Windowed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{flag} requires a desktop window, but {DEV_LAUNCH_CONFIG_ENV} selected {self:?}. Select windowed mode or omit {flag}."
                ),
            ));
        }
        Ok(())
    }

    pub const fn output_applicable(self) -> bool {
        !matches!(self, Self::Headless)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevAudioMode {
    Mock,
    Device,
}

/// Insets in physical pixels.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DevSafeAreaInsets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevLaunchConfig {
    pub mode: DevLaunchMode,
    pub logical_width: u32,
    pub logical_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    #[serde(default = "unit_scale")]
    pub scale_factor: f64,
    #[serde(default)]
    pub safe_area_insets: DevSafeAreaInsets,
    #[serde(default)]
    pub audio: Option<DevAudioMode>,
    #[serde(default)]
    pub initially_paused: bool,
}

const fn unit_scale() -> f64 {
    1.0
}

impl DevLaunchConfig {
    pub fn new(mode: DevLaunchMode) -> Self {
        Self {
            mode,
            logical_width: 1280,
            logical_height: 720,
            physical_width: 1280,
            physical_height: 720,
            scale_factor: unit_scale(),
            safe_area_insets: DevSafeAreaInsets::default(),
            audio: None,
            initially_paused: false,
        }
    }

    pub const fn audio_mode(&self) -> DevAudioMode {
        match self.audio {
            Some(audio) => audio,
            None if matches!(self.mode, DevLaunchMode::Windowed) => DevAudioMode::Device,
            None => DevAudioMode::Mock,
        }
    }

    pub fn validate(&self) -> io::Result<()> {
        let scale = self.scale_factor;
        if !scale.is_finite() || scale <= 0.0 || !(scale as f32).is_normal() {
            return Err(invalid(
                "scale factor must be finite and positive at rendering precision",
            ));
        }
        for (logical, physical) in [
            (self.logical_width, self.physical_width),
            (self.logical_height, self.physical_height),
        ] {
            if !(1..=16_384).contains(&physical) {
                return Err(invalid("physical dimensions must be in 1..=16384 pixels"));
            }
            if logical == 0 || (f64::from(logical) * scale).round() != f64::from(physical) {
                return Err(invalid(
                    "logical and physical extents must agree with the scale factor",
                ));
            }
        }
        let DevSafeAreaInsets {
            left,
            top,
            right,
            bottom,
        } = self.safe_area_insets;
        if [left, top, right, bottom]
            .into_iter()
            .any(|value| !value.is_finite() || value < 0.0)
            || f64::from(left) + f64::from(right) > f64::from(self.physical_width)
            || f64::from(top) + f64::from(bottom) > f64::from(self.physical_height)
        {
            return Err(invalid(
                "safe area insets must fit inside the physical extent",
            ));
        }
        if self.mode != DevLaunchMode::Windowed && self.audio_mode() == DevAudioMode::Device {
            return Err(invalid("device audio requires windowed launch mode"));
        }
        Ok(())
    }

    /// Encodes the versioned bootstrap fields. Authentication travels over stdin.
    pub fn encode_env(&self) -> io::Result<String> {
        self.validate()?;
        let mode = match self.mode {
            DevLaunchMode::Headless => "headless",
            DevLaunchMode::Offscreen => "offscreen",
            DevLaunchMode::Windowed => "windowed",
        };
        let audio = match self.audio {
            None => "auto",
            Some(DevAudioMode::Mock) => "mock",
            Some(DevAudioMode::Device) => "device",
        };
        let DevSafeAreaInsets {
            left,
            top,
            right,
            bottom,
        } = self.safe_area_insets;
        Ok(format!(
            "v1,{mode},{},{},{},{},{},{left},{top},{right},{bottom},{audio},{}",
            self.logical_width,
            self.logical_height,
            self.physical_width,
            self.physical_height,
            self.scale_factor,
            u8::from(self.initially_paused)
        ))
    }

    pub fn decode_env(encoded: &str) -> io::Result<Self> {
        if encoded.len() > 512 {
            return Err(invalid("launch bootstrap exceeds its size limit"));
        }
        let fields = encoded.split(',').collect::<Vec<_>>();
        let [
            "v1",
            mode,
            lw,
            lh,
            pw,
            ph,
            scale,
            left,
            top,
            right,
            bottom,
            audio,
            paused,
        ] = fields.as_slice()
        else {
            return Err(invalid("invalid launch bootstrap fields"));
        };
        let config = Self {
            mode: match *mode {
                "headless" => DevLaunchMode::Headless,
                "offscreen" => DevLaunchMode::Offscreen,
                "windowed" => DevLaunchMode::Windowed,
                _ => return Err(invalid("unknown launch mode")),
            },
            logical_width: field(lw)?,
            logical_height: field(lh)?,
            physical_width: field(pw)?,
            physical_height: field(ph)?,
            scale_factor: field(scale)?,
            safe_area_insets: DevSafeAreaInsets {
                left: field(left)?,
                top: field(top)?,
                right: field(right)?,
                bottom: field(bottom)?,
            },
            audio: match *audio {
                "auto" => None,
                "mock" => Some(DevAudioMode::Mock),
                "device" => Some(DevAudioMode::Device),
                _ => return Err(invalid("unknown launch audio mode")),
            },
            initially_paused: match *paused {
                "0" => false,
                "1" => true,
                _ => return Err(invalid("initial pause must be zero or one")),
            },
        };
        config.validate()?;
        Ok(config)
    }

    pub fn from_env() -> io::Result<Option<Self>> {
        match env::var(DEV_LAUNCH_CONFIG_ENV) {
            Ok(value) => Self::decode_env(&value).map(Some),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(invalid("launch bootstrap must be UTF-8")),
        }
    }
}

fn field<T: FromStr>(value: &str) -> io::Result<T> {
    value
        .parse()
        .map_err(|_| invalid("invalid numeric launch field"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionReadiness {
    pub active_mode: DevLaunchMode,
    pub simulation_ready: bool,
    pub content_ready: bool,
    pub first_output_ready: bool,
    pub output_applicable: bool,
}

impl SessionReadiness {
    pub const fn starting(mode: DevLaunchMode) -> Self {
        Self {
            active_mode: mode,
            simulation_ready: false,
            content_ready: false,
            first_output_ready: false,
            output_applicable: mode.output_applicable(),
        }
    }

    pub const fn is_ready(self) -> bool {
        self.simulation_ready
            && self.content_ready
            && (!self.output_applicable || self.first_output_ready)
    }
}
