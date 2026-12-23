use nara_asset::AssetSlot;
use nara_core::{Color, Vec2};
#[cfg(feature = "wgpu")]
use nara_ecs::Entity;
use nara_render_core::image::{ImageAsset, PreparedImageResource};
use nara_render_data::{Emissive2d, LightReceiver2d, LightSurface2d};

use super::{NormalMapState, TextureUvRect};

pub(super) fn image_slots(
    surface: &LightSurface2d,
) -> impl Iterator<Item = &AssetSlot<ImageAsset>> {
    [
        surface.normal_map.as_ref(),
        surface.specular_roughness_map.as_ref(),
        surface.mask_map.as_ref(),
    ]
    .into_iter()
    .flatten()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CapturedSurface2d {
    pub(crate) authored: bool,
    pub(crate) receiver: LightReceiver2d,
    pub(crate) normal: Option<NormalMapState>,
    pub(crate) normal_scale: Option<f32>,
    pub(crate) specular: [f32; 3],
    pub(crate) roughness: Option<f32>,
    pub(crate) specular_map: Option<PreparedImageResource>,
    pub(crate) mask_map: Option<PreparedImageResource>,
    pub(crate) emission: [f32; 4],
}

impl CapturedSurface2d {
    pub(crate) fn capture(
        receiver: Option<&LightReceiver2d>,
        surface: Option<&LightSurface2d>,
        emissive: Option<&Emissive2d>,
        mut image: impl FnMut(&AssetSlot<ImageAsset>) -> NormalMapState,
    ) -> Self {
        let ready = |state| match state {
            NormalMapState::Ready(image) => Some(image),
            NormalMapState::Absent | NormalMapState::Pending => None,
        };
        let normal = surface
            .and_then(|surface| surface.normal_map.as_ref())
            .map(&mut image);
        let specular_map = surface
            .and_then(|surface| surface.specular_roughness_map.as_ref())
            .and_then(|slot| ready(image(slot)));
        let mask_map = surface
            .and_then(|surface| surface.mask_map.as_ref())
            .and_then(|slot| ready(image(slot)));
        let emission = emissive.map_or([0.0; 4], |emissive| {
            let intensity = nonnegative(emissive.intensity, 0.0);
            let color = finite_color(emissive.color);
            [
                nonnegative(color[0] * intensity, 0.0),
                nonnegative(color[1] * intensity, 0.0),
                nonnegative(color[2] * intensity, 0.0),
                emissive.mask_channel as u32 as f32,
            ]
        });
        Self {
            authored: receiver.is_some() || surface.is_some() || emissive.is_some(),
            receiver: receiver.copied().unwrap_or_default(),
            normal,
            normal_scale: surface.map(|surface| nonnegative(surface.normal_scale, 1.0)),
            specular: surface.map_or([0.0; 3], |surface| finite_color(surface.specular)),
            roughness: surface.map(|surface| {
                if surface.roughness.is_finite() {
                    surface.roughness.clamp(0.05, 1.0)
                } else {
                    0.5
                }
            }),
            specular_map,
            mask_map,
            emission,
        }
    }

    pub(crate) fn normal_state(&self, inherited: NormalMapState) -> NormalMapState {
        self.normal.clone().unwrap_or(inherited)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn draw(&self, owner: Option<Entity>, z: f32, unlit: bool) -> LightingDraw2d {
        let [owner_lo, owner_hi] = crate::lighting::owner_words(owner);
        LightingDraw2d {
            receiver: [
                owner_lo,
                owner_hi,
                self.receiver.light_mask,
                u32::from(self.receiver.receives_shadows) | (u32::from(unlit) << 1),
            ],
            surface: [
                if z.is_finite() { z } else { 0.0 },
                if self.receiver.height.is_finite() {
                    self.receiver.height
                } else {
                    0.0
                },
                self.normal_scale.unwrap_or(1.0),
                self.roughness.unwrap_or(0.5),
            ],
            specular: [self.specular[0], self.specular[1], self.specular[2], 0.0],
            emission: self.emission,
        }
    }
}

#[repr(C)]
#[cfg(feature = "wgpu")]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct LightingDraw2d {
    pub(crate) receiver: [u32; 4],
    pub(crate) surface: [f32; 4],
    pub(crate) specular: [f32; 4],
    pub(crate) emission: [f32; 4],
}

#[cfg(feature = "wgpu")]
impl super::SpriteBatches {
    pub(crate) fn lighting_identity(&self, batch: usize, instance: usize) -> (Option<Entity>, f32) {
        let source = &self.as_slice()[batch];
        let offset = source.instances.range.start + instance;
        let owner = self
            .owners
            .as_deref()
            .and_then(|owners| owners.get(offset))
            .copied()
            .or_else(|| source.tile_chunk.as_ref().map(|chunk| chunk.entity));
        (
            owner,
            self.painter_orders.get(offset).map_or(0.0, |order| order.z),
        )
    }
}

pub(super) fn normal_basis(x: Vec2, y: Vec2, uv: TextureUvRect) -> [f32; 4] {
    let x = x.as_dvec2();
    let y = y.as_dvec2();
    let tangent = x.try_normalize().map_or(Vec2::X, |axis| axis.as_vec2());
    let tangent = if uv.size.x < 0.0 { -tangent } else { tangent };
    let reflected = (x.perp_dot(y) < 0.0) ^ (uv.size.x < 0.0) ^ (uv.size.y < 0.0);
    [
        tangent.x,
        tangent.y,
        if reflected { -1.0 } else { 1.0 },
        1.0,
    ]
}

fn nonnegative(value: f32, fallback: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        fallback
    }
}

fn finite_color(color: Color) -> [f32; 3] {
    [color.r, color.g, color.b].map(|channel| nonnegative(channel, 0.0))
}

#[test]
fn surface_normal_precedes_sprite_even_while_pending() {
    use crate::sprite::Sprite;
    let sprite = Sprite {
        normal_map: Some(nara_asset::allocate_anonymous_handle().unwrap()),
        ..Default::default()
    };
    let mut surface = LightSurface2d::default();
    assert!(!sprite.normal_map_shadowed(&surface));
    assert_eq!(sprite.inherited_normal_map(false), sprite.normal_map);
    surface.normal_map = Some(AssetSlot::handle(
        nara_asset::allocate_anonymous_handle().unwrap(),
    ));
    assert!(sprite.normal_map_shadowed(&surface));
    assert_eq!(sprite.inherited_normal_map(true), None);
    let capture =
        CapturedSurface2d::capture(None, Some(&surface), None, |_| NormalMapState::Pending);
    assert_eq!(
        capture.normal_state(NormalMapState::Absent),
        NormalMapState::Pending
    );
}
