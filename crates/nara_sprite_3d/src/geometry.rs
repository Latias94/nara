use crate::*;
use nara_core::{Vec2, Vec3};
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_sprite_anim::{SpriteFrameState, TextureRegion};

fn horizontal(v: Vec3) -> Option<Vec3> {
    Vec3::new(v.x, 0., v.z)
        .as_dvec3()
        .try_normalize()
        .map(|v| v.as_vec3())
}

impl Sprite3dDirectionalSet {
    /// Resolve using a world-space vector pointing from the sprite toward the observer.
    pub fn resolve_for_view(
        &self,
        transform: &GlobalTransform,
        toward_view: Vec3,
    ) -> ResolvedSprite3dDirection<'_> {
        let front = horizontal(self.logical_facing)
            .or_else(|| horizontal(transform.affine().matrix3.z_axis.into()))
            .unwrap_or(Vec3::Z);
        let look = horizontal(toward_view).unwrap_or(front);
        let angle = front.cross(look).y.atan2(front.dot(look));
        let count = match self.mode {
            Sprite3dDirectionMode::FourWay => 4,
            Sprite3dDirectionMode::EightWay => 8,
        };
        let index = ((angle * count as f32 / std::f32::consts::TAU).round() as i32)
            .rem_euclid(count) as usize;
        ResolvedSprite3dDirection {
            index,
            slice: self.slices.get(index),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pose {
    pub anchor: Vec3,
    pub local_center_offset: Vec3,
    pub right: Vec3,
    pub up: Vec3,
}

impl Pose {
    pub(crate) fn from_axes(
        anchor: Vec3,
        [x, y]: [Vec3; 2],
        offset: [f64; 2],
        extent: Vec2,
    ) -> Self {
        let (x, y) = (x.as_dvec3(), y.as_dvec3());
        Self {
            anchor,
            local_center_offset: (x * offset[0] + y * offset[1]).as_vec3(),
            right: (x * (f64::from(extent.x) * 0.5)).as_vec3(),
            up: (y * (f64::from(extent.y) * 0.5)).as_vec3(),
        }
    }
    // Keep the f32 Gram matrix used by ray picking and shader normals representable.
    pub(crate) fn checked_center(self, origin: Vec3) -> Option<Vec3> {
        let center = self.relative_center(origin);
        let (x, y) = (self.right.as_dvec3(), self.up.as_dvec3());
        (center.is_finite()
            && crate::basis::usable(x.length_squared(), y.length_squared(), x.dot(y)))
        .then_some(center)
    }

    pub fn relative_center(self, origin: Vec3) -> Vec3 {
        ((self.anchor.as_dvec3() - origin.as_dvec3()) + self.local_center_offset.as_dvec3())
            .as_vec3()
    }
}

#[derive(Clone, Copy)]
pub struct Card<'a> {
    pub pose: Pose,
    pub foot_y: f32,
    pub region: TextureRegion,
    pub flip_x: bool,
    pub flip_y: bool,
    pub slice: Option<&'a Sprite3dSlice>,
    axes: [Vec3; 2],
    #[cfg(feature = "wgpu")]
    pub offset: Vec2,
    #[cfg(feature = "wgpu")]
    pub extent: Vec2,
}

// Keep the transformed axis lengths (including parent scale), but take the
// mirror signs from the authored card plane. The normal never flips a UV.
pub(crate) fn card_scale(transform: &GlobalTransform, local: Option<&Transform>) -> Vec2 {
    let basis = transform.affine().matrix3;
    let lengths = Vec2::new(
        basis.x_axis.as_dvec3().length() as f32,
        basis.y_axis.as_dvec3().length() as f32,
    );
    let signs = if let Some(local) = local {
        local.scale.truncate()
    } else if basis.x_axis.y == 0.
        && basis.x_axis.z == 0.
        && basis.y_axis.x == 0.
        && basis.y_axis.z == 0.
    {
        // Global-only callers can supply a diagonal scale. For a rotated affine
        // the mirror axes are ambiguous, so preserve its in-plane orientation.
        Vec2::new(basis.x_axis.x, basis.y_axis.y)
    } else {
        Vec2::ONE
    };
    lengths * mirror(signs.x < 0., signs.y < 0.)
}

fn axes(
    transform: &GlobalTransform,
    mode: Sprite3dFacingMode,
    toward: Vec3,
    scale: Vec2,
) -> [Vec3; 2] {
    let pitch = match mode {
        Sprite3dFacingMode::Fixed => {
            return [transform.right() * scale.x, transform.up() * scale.y];
        }
        Sprite3dFacingMode::CylindricalY => 0.,
        Sprite3dFacingMode::Spherical => 1.,
        Sprite3dFacingMode::TiltedCylindrical { pitch_compensation } => {
            pitch_compensation.clamp(0., 1.)
        }
    };
    let scale = scale.abs();
    let front = horizontal(toward).unwrap_or(Vec3::Z);
    let angle =
        f64::from(toward.y).atan2(f64::from(toward.x).hypot(f64::from(toward.z))) as f32 * pitch;
    let (sin, cos) = angle.sin_cos();
    [
        Vec3::Y.cross(front) * scale.x,
        (Vec3::Y * cos - front * sin) * scale.y,
    ]
}

impl Sprite3d {
    /// Preserve local mirror signs even under rotated or scaled parents.
    pub fn resolve_card<'a>(
        &self,
        transform: &GlobalTransform,
        local: Option<&Transform>,
        toward: Vec3,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        self.sanitized().resolve(
            transform,
            card_scale(transform, local),
            toward,
            directions,
            frame,
        )
    }
    pub(crate) fn resolve<'a>(
        &self,
        transform: &GlobalTransform,
        scale: Vec2,
        toward: Vec3,
        directions: Option<&'a Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Card<'a> {
        let slice = directions.and_then(|d| d.resolve_for_view(transform, toward).slice);
        let active = frame.and_then(|frame| frame.region);
        let region = match (active, slice) {
            (Some(base), Some(s)) => TextureRegion::new(
                base.min + s.uv_rect.min * base.size,
                s.uv_rect.size * base.size,
            ),
            (_, Some(s)) => s.uv_rect,
            (_, None) => active.unwrap_or(self.uv_rect),
        };
        let flip_x = self.flip_x ^ slice.is_some_and(|s| s.flip_x) ^ (scale.x < 0.0);
        let flip_y = self.flip_y ^ (scale.y < 0.0);
        let pivot = self.pivot.clamp(Vec2::splat(-0.5), Vec2::splat(0.5));
        let (offset, extent) = if let Some(layout) = frame.and_then(|f| f.layout.as_ref()) {
            let center = Vec2::new(
                layout.sprite_source_offset[0] as f32,
                layout.sprite_source_offset[1] as f32,
            ) + layout.extent() * 0.5;
            (
                layout.local_point(center, self.size, pivot, flip_x, flip_y),
                self.size * layout.extent() / layout.canvas(),
            )
        } else {
            (-pivot * self.size, self.size)
        };
        let offset = offset + self.trim_offset * self.size * mirror(flip_x, flip_y);
        let [x, y] = axes(transform, self.facing_mode, toward, scale);
        Card {
            // Untrimmed canvas foot stays stable across animation frames.
            foot_y: (f64::from(transform.translation().y)
                - f64::from(x.y) * f64::from(pivot.x) * f64::from(self.size.x)
                - f64::from(y.y) * (f64::from(pivot.y) + 0.5) * f64::from(self.size.y))
                as f32,
            pose: Pose::from_axes(
                transform.translation(),
                [x, y],
                offset.as_dvec2().to_array(),
                extent,
            ),
            region,
            flip_x,
            flip_y,
            slice,
            axes: [x, y],
            #[cfg(feature = "wgpu")]
            offset,
            #[cfg(feature = "wgpu")]
            extent,
        }
    }

    /// Resolve a slice socket or a named animation canvas point without changing the ECS pose.
    /// Use the same sprite-to-eye direction as for directional selection.
    #[must_use]
    pub fn resolve_socket_world_position(
        &self,
        name: &str,
        transform: &GlobalTransform,
        toward_view: Vec3,
        directions: Option<&Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Option<Vec3> {
        self.resolve_socket_with_local(name, transform, None, toward_view, directions, frame)
    }
    pub fn resolve_socket_with_local(
        &self,
        name: &str,
        transform: &GlobalTransform,
        local: Option<&Transform>,
        toward_view: Vec3,
        directions: Option<&Sprite3dDirectionalSet>,
        frame: Option<&SpriteFrameState>,
    ) -> Option<Vec3> {
        let sprite = self.sanitized();
        let card = sprite.resolve(
            transform,
            card_scale(transform, local),
            toward_view,
            directions,
            frame,
        );
        if let Some(socket) = card
            .slice
            .and_then(|s| s.sockets.iter().find(|p| p.name == name))
        {
            let p = socket.offset * 2. * mirror(card.flip_x, card.flip_y);
            return Some(
                card.pose.anchor
                    + (card.pose.local_center_offset + card.pose.right * p.x + card.pose.up * p.y),
            );
        }
        let p =
            frame?.socket_local_point(name, sprite.size, sprite.pivot, card.flip_x, card.flip_y)?
                + sprite.trim_offset * sprite.size * mirror(card.flip_x, card.flip_y);
        Some(transform.translation() + card.axes[0] * p.x + card.axes[1] * p.y)
    }
}
fn mirror(x: bool, y: bool) -> Vec2 {
    Vec2::new(if x { -1. } else { 1. }, if y { -1. } else { 1. })
}
