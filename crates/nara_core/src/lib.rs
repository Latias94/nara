//! Shared engine primitives that are independent from ECS and rendering.

mod affine;
#[cfg(all(feature = "dev-channel", any(unix, windows)))]
pub mod dev_channel;
pub mod diagnostic;
#[cfg(all(feature = "dev-channel", feature = "serde"))]
pub mod editor_ipc;
mod geometry;
pub mod identity;
mod layers;
pub mod limits;
pub mod rng;
pub mod source;
pub mod spline;
pub mod time;
pub mod vfs;
pub mod viewport;
#[cfg(all(feature = "visual-verification", any(unix, windows)))]
pub mod visual_verification;

pub use affine::try_decompose_affine_trs;
pub use diagnostic::{Diagnostic, DiagnosticSeverity, SourceLoc};
pub use geometry::{Aabb3d, BoundingSphere, Ray3d};
pub use glam::camera;
pub use glam::{Affine2, Affine3A, IVec2, IVec3, Mat3, Mat4, Quat, UVec2, UVec3, Vec2, Vec3, Vec4};
pub use identity::{AssetId, DocumentId, EntityUuid, UuidIdError};
pub use layers::{CollisionLayerMask, RenderLayerMask};
pub use limits::{ByteLimit, DepthLimit, ItemLimit, TimeLimit};
pub use rng::DeterministicRng;
pub use source::{SourceUniverseId, SourceUniverseIdError};
pub use time::{Stopwatch, Timer, TimerMode};
pub use viewport::{Extent2d, ViewMapping3d, ViewportRect, orthographic_half_extents};

/// A local player or UI input seat.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct InputSeatId(u32);

impl InputSeatId {
    pub const PRIMARY: Self = Self(0);

    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Linear-sRGB RGB channels with linear, unassociated alpha.
///
/// RGB uses sRGB/Rec.709 primaries and a linear transfer function. Use [`Self::srgb`] or
/// [`Self::srgba`] for encoded sRGB picker values. Alpha represents coverage or opacity and
/// stays linear. Owning domains validate finite values and their supported range.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const WHITE: Self = Self::rgba(1.0, 1.0, 1.0, 1.0);
    pub const BLACK: Self = Self::rgba(0.0, 0.0, 0.0, 1.0);
    pub const TRANSPARENT: Self = Self::rgba(0.0, 0.0, 0.0, 0.0);
    pub const RED: Self = Self::rgb(1.0, 0.0, 0.0);
    pub const GREEN: Self = Self::rgb(0.0, 1.0, 0.0);
    pub const BLUE: Self = Self::rgb(0.0, 0.0, 1.0);
    pub const YELLOW: Self = Self::rgb(1.0, 1.0, 0.0);
    pub const CYAN: Self = Self::rgb(0.0, 1.0, 1.0);
    pub const MAGENTA: Self = Self::rgb(1.0, 0.0, 1.0);
    /// sRGB `#808080`, in linear space.
    pub const GRAY: Self = Self::rgb(0.215_860_5, 0.215_860_5, 0.215_860_5);
    /// sRGB `#FFA500`, in linear space.
    pub const ORANGE: Self = Self::rgb(1.0, 0.376_262_13, 0.0);

    /// Takes linear RGB channels and linear, straight alpha as provided.
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Takes linear RGB channels as provided and sets alpha to `1.0`.
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::rgba(r, g, b, 1.0)
    }

    /// Decodes floating-point sRGB channels and sets alpha to `1.0`.
    #[must_use]
    pub fn srgb(r: f32, g: f32, b: f32) -> Self {
        Self::srgba(r, g, b, 1.0)
    }

    /// Applies the IEC 61966-2-1 sRGB transfer function to RGB and takes alpha as provided.
    #[must_use]
    pub fn srgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        fn decode(s: f32) -> f32 {
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        Self::rgba(decode(r), decode(g), decode(b), a)
    }

    /// Decodes 8-bit sRGB channels into linear RGB while keeping alpha linear.
    #[must_use]
    pub fn from_srgb_u8(r: u8, g: u8, b: u8, a: u8) -> Self {
        let [r, g, b, a] = [r, g, b, a].map(|channel| f32::from(channel) / 255.0);
        Self::srgba(r, g, b, a)
    }

    /// Decodes opaque sRGB from the low three bytes of `0xRRGGBB`.
    #[must_use]
    pub fn from_hex(rgb: u32) -> Self {
        let [_, r, g, b] = rgb.to_be_bytes();
        Self::from_srgb_u8(r, g, b, 255)
    }

    /// Decodes sRGB and straight alpha from `0xRRGGBBAA`.
    #[must_use]
    pub fn from_hex_rgba(rgba: u32) -> Self {
        let [r, g, b, a] = rgba.to_be_bytes();
        Self::from_srgb_u8(r, g, b, a)
    }

    /// Decodes sRGB hex into linear RGB and leaves alpha linear. Accepts `RRGGBB` and
    /// `RRGGBBAA` with or without a leading `#`, and the CSS shorthands `#RGB` and `#RGBA`.
    #[must_use]
    pub fn from_hex_str(s: &str) -> Option<Self> {
        let prefixed = s.strip_prefix('#');
        let digits = prefixed.unwrap_or(s);
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        match digits.len() {
            6 => Some(Self::from_hex(u32::from_str_radix(digits, 16).ok()?)),
            8 => Some(Self::from_hex_rgba(u32::from_str_radix(digits, 16).ok()?)),
            3 | 4 if prefixed.is_some() => {
                let mut channels = [255; 4];
                for (channel, digit) in channels.iter_mut().zip(digits.chars()) {
                    *channel = digit.to_digit(16)? as u8 * 17;
                }
                let [red, green, blue, alpha] = channels;
                Some(Self::from_srgb_u8(red, green, blue, alpha))
            }
            _ => None,
        }
    }

    /// Returns the linear channels in RGBA order.
    #[must_use]
    pub const fn to_array(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Returns a copy with the alpha channel replaced.
    #[must_use]
    pub const fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    /// Linearly interpolates RGBA channels in linear space.
    #[must_use]
    pub fn lerp(self, other: Self, t: f32) -> Self {
        Self {
            r: self.r + (other.r - self.r) * t,
            g: self.g + (other.g - self.g) * t,
            b: self.b + (other.b - self.b) * t,
            a: self.a + (other.a - self.a) * t,
        }
    }
}

impl From<Color> for [f32; 4] {
    fn from(color: Color) -> Self {
        color.to_array()
    }
}

#[cfg(test)]
mod color_tests {
    use super::Color;

    #[test]
    fn float_srgb_matches_byte_decoding() {
        for byte in 0..=u8::MAX {
            let s = f32::from(byte) / 255.0;
            assert_eq!(
                Color::srgba(s, s, s, s),
                Color::from_srgb_u8(byte, byte, byte, byte)
            );
            assert_eq!(Color::srgb(s, s, s).a, 1.0);
        }
        let color = Color::srgb(0.04045, 0.5, 1.0);
        assert!((color.r - 0.003_130_805).abs() < 1e-9);
        assert!((color.g - 0.214_041_14).abs() < 1e-7);
    }

    #[test]
    fn hex_decodes_rgb_and_keeps_alpha_linear() {
        assert_eq!(
            Color::from_hex(0x12_34_56),
            Color::from_srgb_u8(0x12, 0x34, 0x56, 255)
        );
        assert_eq!(
            Color::from_hex_rgba(0x12_34_56_80),
            Color::from_srgb_u8(0x12, 0x34, 0x56, 0x80)
        );
        assert_eq!(
            Color::from_hex_rgba(0xff_00_00_00),
            Color::RED.with_alpha(0.0)
        );
        assert!((Color::GRAY.r - Color::from_hex(0x80_80_80).r).abs() < 1e-7);
        assert!((Color::ORANGE.g - Color::from_hex(0xff_a5_00).g).abs() < 1e-7);
    }

    #[test]
    fn hex_strings_accept_css_shorthand_and_optional_prefix_for_full_colors() {
        for text in ["aBcdEf", "#ABCDEF", "#aCe"] {
            let expected = if text == "#aCe" {
                0xaa_cc_ee
            } else {
                0xab_cd_ef
            };
            assert_eq!(Color::from_hex_str(text), Some(Color::from_hex(expected)));
        }
        for text in ["aaccEE88", "#AACCEE88", "#aCe8"] {
            assert_eq!(
                Color::from_hex_str(text),
                Some(Color::from_hex_rgba(0xaa_cc_ee_88))
            );
        }
        for text in [
            "", "#", "abc", "abcd", "#abcde", "##123456", "+12345", "#00é00", "#00000z",
        ] {
            assert_eq!(Color::from_hex_str(text), None, "{text}");
        }
    }

    #[test]
    fn array_conversion_preserves_linear_channels() {
        let color = Color::rgba(0.1, 0.2, 0.3, 0.4);
        assert_eq!(color.to_array(), [0.1, 0.2, 0.3, 0.4]);
        assert_eq!(<[f32; 4]>::from(color), color.to_array());
    }
}
