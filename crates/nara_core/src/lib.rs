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

/// Linear-sRGB RGB channels with linear, unassociated alpha.
///
/// RGB uses sRGB/Rec.709 primaries and a linear transfer function. Numeric constructors do not
/// decode encoded sRGB picker or image values. Alpha is coverage/opacity and never receives an
/// RGB transfer function. Owning domains validate finite values and their supported range;
/// this representation does not apply exposure, tone mapping or a display profile.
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

    /// Constructs linear RGB with straight alpha without encoding conversion or clamping.
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self { r, g, b, a }
    }

    /// Constructs opaque linear RGB without encoding conversion or clamping.
    pub const fn rgb(r: f32, g: f32, b: f32) -> Self {
        Self::rgba(r, g, b, 1.0)
    }

    /// Decodes 8-bit sRGB channels into linear RGB while keeping alpha linear.
    #[must_use]
    pub fn from_srgb_u8(r: u8, g: u8, b: u8, a: u8) -> Self {
        fn decode(channel: u8) -> f32 {
            let s = f32::from(channel) / 255.0;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        Self::rgba(decode(r), decode(g), decode(b), f32::from(a) / 255.0)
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
