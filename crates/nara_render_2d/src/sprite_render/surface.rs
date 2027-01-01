use nara_asset::{AssetSlot, Handle};
use nara_core::{Color, Vec2};
#[cfg(feature = "wgpu")]
use nara_ecs::Entity;
use nara_render_core::image::{ImageAsset, PreparedImageResource};
use nara_render_data::{Emissive2d, LightReceiver2d, LightSurface2d};

use super::{NormalMapState, TextureUvRect};

/// Optional companion surface maps inherited from a [`crate::tilemap::TileSet`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TileSetSurfaceDefaults {
    pub(crate) normal_map: Option<Handle<ImageAsset>>,
    pub(crate) specular_roughness_map: Option<Handle<ImageAsset>>,
    pub(crate) mask_map: Option<Handle<ImageAsset>>,
}

impl TileSetSurfaceDefaults {
    #[must_use]
    pub(crate) const fn is_empty(&self) -> bool {
        self.normal_map.is_none()
            && self.specular_roughness_map.is_none()
            && self.mask_map.is_none()
    }
}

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

    /// Resolves effective surface state for a tilemap draw, applying per-slot entity override
    /// priority BEFORE readiness folding:
    /// - Entity `Ready` -> Entity wins.
    /// - Entity `Pending` -> Entity override intent stays `Pending` (never falls back to TileSet).
    /// - Entity `None` + TileSet `Ready` -> TileSet wins.
    /// - Entity `None` + TileSet `None` -> default material behavior.
    ///
    /// When the TileSet supplies a ready `specular_roughness_map` and the entity either has no
    /// `LightSurface2d` or leaves `specular` at its default `Color::BLACK`, applies a `Color::WHITE`
    /// default specular factor so the map produces specular response while respecting any
    /// explicitly authored non-black `specular` or entity-owned `specular_roughness_map`.
    pub(crate) fn capture_for_tilemap(
        receiver: Option<&LightReceiver2d>,
        surface: Option<&LightSurface2d>,
        emissive: Option<&Emissive2d>,
        defaults: TileSetSurfaceDefaults,
        mut image: impl FnMut(&AssetSlot<ImageAsset>) -> NormalMapState,
    ) -> Self {
        let ready = |state| match state {
            NormalMapState::Ready(image) => Some(image),
            NormalMapState::Absent | NormalMapState::Pending => None,
        };
        let normal = if let Some(slot) = surface.and_then(|s| s.normal_map.as_ref()) {
            Some(image(slot))
        } else {
            defaults
                .normal_map
                .map(|handle| image(&AssetSlot::handle(handle)))
        };
        let (specular_map, specular_from_tileset) =
            if let Some(slot) = surface.and_then(|s| s.specular_roughness_map.as_ref()) {
                (ready(image(slot)), false)
            } else if let Some(handle) = defaults.specular_roughness_map {
                (ready(image(&AssetSlot::handle(handle))), true)
            } else {
                (None, false)
            };
        let mask_map = if let Some(slot) = surface.and_then(|s| s.mask_map.as_ref()) {
            ready(image(slot))
        } else {
            defaults
                .mask_map
                .and_then(|handle| ready(image(&AssetSlot::handle(handle))))
        };
        let authored_specular = surface.map(|s| finite_color(s.specular));
        let specular = match authored_specular {
            Some(color) if color != [0.0; 3] => color,
            _ if specular_from_tileset && specular_map.is_some() => [1.0, 1.0, 1.0],
            Some(color) => color,
            None => [0.0; 3],
        };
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
            authored: receiver.is_some()
                || surface.is_some()
                || emissive.is_some()
                || normal.is_some()
                || specular_map.is_some()
                || mask_map.is_some(),
            receiver: receiver.copied().unwrap_or_default(),
            normal,
            normal_scale: surface.map(|surface| nonnegative(surface.normal_scale, 1.0)),
            specular,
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

#[test]
fn tilemap_surface_enforces_per_slot_override_priority_and_default_specular() {
    use nara_render_core::image::{ImageColorSpace, ImageExtent, ImageFormat};

    let make_prepared = |pixel: [u8; 4]| {
        let img = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixel.to_vec(),
        )
        .unwrap();
        PreparedImageResource::from_image(&img)
    };

    let ts_normal_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let ts_spec_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let ts_mask_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let ent_normal_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let ent_spec_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();
    let ent_mask_h = nara_asset::allocate_anonymous_handle::<ImageAsset>().unwrap();

    let ts_normal_img = make_prepared([200, 128, 255, 255]);
    let ts_spec_img = make_prepared([255, 200, 100, 64]);
    let ts_mask_img = make_prepared([128, 255, 255, 255]);
    let ent_normal_img = make_prepared([60, 128, 255, 255]);
    let ent_spec_img = make_prepared([50, 60, 70, 200]);

    let defaults = TileSetSurfaceDefaults {
        normal_map: Some(ts_normal_h),
        specular_roughness_map: Some(ts_spec_h),
        mask_map: Some(ts_mask_h),
    };

    let resolve_all = |slot: &AssetSlot<ImageAsset>| match slot {
        AssetSlot::Handle(h) if *h == ts_normal_h => NormalMapState::Ready(ts_normal_img.clone()),
        AssetSlot::Handle(h) if *h == ts_spec_h => NormalMapState::Ready(ts_spec_img.clone()),
        AssetSlot::Handle(h) if *h == ts_mask_h => NormalMapState::Ready(ts_mask_img.clone()),
        AssetSlot::Handle(h) if *h == ent_normal_h => NormalMapState::Ready(ent_normal_img.clone()),
        AssetSlot::Handle(h) if *h == ent_spec_h => NormalMapState::Ready(ent_spec_img.clone()),
        _ => NormalMapState::Pending,
    };

    // 1. No LightSurface2d + ready TileSet maps -> TileSet wins and specular defaults to WHITE!
    let inherited =
        CapturedSurface2d::capture_for_tilemap(None, None, None, defaults, &resolve_all);
    assert!(inherited.authored);
    assert_eq!(
        inherited.normal,
        Some(NormalMapState::Ready(ts_normal_img.clone()))
    );
    assert_eq!(inherited.specular_map, Some(ts_spec_img.clone()));
    assert_eq!(inherited.mask_map, Some(ts_mask_img.clone()));
    assert_eq!(inherited.specular, [1.0, 1.0, 1.0]);

    // 2. No LightSurface2d + pending TileSet specular map -> NO fake white specular flash!
    let pending_ts = CapturedSurface2d::capture_for_tilemap(None, None, None, defaults, |_| {
        NormalMapState::Pending
    });
    assert_eq!(pending_ts.specular_map, None);
    assert_eq!(pending_ts.specular, [0.0, 0.0, 0.0]);

    // 3. Entity Pending overrides on ALL 3 slots NEVER fall back to ready TileSet maps!
    let entity_pending = LightSurface2d {
        normal_map: Some(AssetSlot::handle(ent_normal_h)),
        specular_roughness_map: Some(AssetSlot::handle(ent_spec_h)),
        mask_map: Some(AssetSlot::handle(ent_mask_h)),
        specular: Color::BLACK,
        roughness: 0.3,
        normal_scale: 0.7,
    };
    let captured_pending = CapturedSurface2d::capture_for_tilemap(
        None,
        Some(&entity_pending),
        None,
        defaults,
        |slot| match slot {
            AssetSlot::Handle(h) if *h == ent_normal_h || *h == ent_spec_h || *h == ent_mask_h => {
                NormalMapState::Pending
            }
            other => resolve_all(other),
        },
    );
    assert_eq!(captured_pending.normal, Some(NormalMapState::Pending));
    assert_eq!(captured_pending.specular_map, None);
    assert_eq!(captured_pending.mask_map, None);
    assert_eq!(captured_pending.specular, [0.0, 0.0, 0.0]);
    assert_eq!(captured_pending.roughness, Some(0.3));
    assert_eq!(captured_pending.normal_scale, Some(0.7));

    // 4. Entity overrides ONLY normal_map (Ready), leaves specular at default BLACK & None map:
    //    -> entity normal wins, TileSet specular + mask inherited, specular promoted to WHITE,
    //       while explicit roughness & normal_scale are preserved!
    let entity_partial = LightSurface2d {
        normal_map: Some(AssetSlot::handle(ent_normal_h)),
        roughness: 0.25,
        normal_scale: 0.6,
        ..Default::default()
    };
    let captured_partial = CapturedSurface2d::capture_for_tilemap(
        None,
        Some(&entity_partial),
        None,
        defaults,
        &resolve_all,
    );
    assert_eq!(
        captured_partial.normal,
        Some(NormalMapState::Ready(ent_normal_img.clone()))
    );
    assert_eq!(captured_partial.specular_map, Some(ts_spec_img.clone()));
    assert_eq!(captured_partial.mask_map, Some(ts_mask_img.clone()));
    assert_eq!(captured_partial.specular, [1.0, 1.0, 1.0]);
    assert_eq!(captured_partial.roughness, Some(0.25));
    assert_eq!(captured_partial.normal_scale, Some(0.6));

    // 5. Explicit non-black entity specular is ALWAYS respected alongside TileSet specular map.
    let entity_tinted_spec = LightSurface2d {
        specular: Color::rgb(0.2, 0.4, 0.8),
        ..Default::default()
    };
    let captured_tinted = CapturedSurface2d::capture_for_tilemap(
        None,
        Some(&entity_tinted_spec),
        None,
        defaults,
        &resolve_all,
    );
    assert_eq!(captured_tinted.specular_map, Some(ts_spec_img.clone()));
    assert_eq!(captured_tinted.specular, [0.2, 0.4, 0.8]);

    // 6. Entity Ready specular map with explicit BLACK specular keeps BLACK.
    let entity_owned_spec = LightSurface2d {
        specular: Color::BLACK,
        specular_roughness_map: Some(AssetSlot::handle(ent_spec_h)),
        ..Default::default()
    };
    let captured_owned = CapturedSurface2d::capture_for_tilemap(
        None,
        Some(&entity_owned_spec),
        None,
        defaults,
        &resolve_all,
    );
    assert_eq!(captured_owned.specular_map, Some(ent_spec_img));
    assert_eq!(captured_owned.specular, [0.0, 0.0, 0.0]);
}

/// Capture before sprite viewport culling so the overscan region can emit light.
#[cfg(feature = "wgpu")]
pub(crate) fn gi_emitters(
    world: &nara_ecs::World,
    entity: Entity,
    source: &Emissive2d,
    transform: &nara_scene::spatial::GlobalTransform,
) -> Option<Vec<crate::lighting::GiEmitter>> {
    use crate::{
        lighting::GiEmitter,
        mesh2d::{Mesh2d, Mesh2dAsset},
        sprite::Sprite,
    };
    use nara_render_data::{SdfPrimitive2d as Primitive, SdfShape2d};
    let strength = nonnegative(source.gi_strength, 0.) * nonnegative(source.intensity, 0.);
    let [r, g, b] = finite_color(source.color)
        .map(|v| nonnegative(v * strength, 0.).min(nara_core::MAX_HALF_FLOAT));
    if r.max(g).max(b) == 0. {
        return None;
    }
    let affine = crate::projected_affine(transform)?;
    let mut emitters = Vec::new();
    let mut add = |origin, x, y, shape, corners, opacity: f32| {
        let x = affine.transform_vector2(x);
        let y = affine.transform_vector2(y);
        let opacity = nonnegative(opacity * source.color.a, 0.).min(1.);
        let det = x.perp_dot(y);
        let origin = affine.transform_point2(origin);
        let inverse_finite = det.is_finite()
            && [y.y / det, -y.x / det, -x.y / det, x.x / det]
                .into_iter()
                .all(f32::is_finite);
        if opacity > 0. && origin.is_finite() && inverse_finite {
            emitters.push(GiEmitter {
                origin,
                x,
                y,
                shape,
                corners,
                color: [r, g, b, opacity],
            });
        }
    };
    if let Some(shape) = world.get::<SdfShape2d>(entity) {
        let mut corners = [0.; 4];
        let inner_ratio = |inner: f32, outer: f32| {
            (inner.is_finite() && outer.is_finite() && outer > 0.)
                .then(|| inner.clamp(0., outer) / outer)
        };
        let (half, kind) = match shape.primitive {
            Primitive::Circle { radius } => (Vec2::splat(radius), [1., 0.]),
            Primitive::Ellipse { radii } => (radii, [1., 0.]),
            Primitive::Ring {
                outer_radius,
                inner_radius,
            } => (
                Vec2::splat(outer_radius),
                [1., inner_ratio(inner_radius, outer_radius)?],
            ),
            Primitive::RoundedRect { size, radii } => {
                let half = size * 0.5;
                let limit = half.min_element();
                if !limit.is_finite() || limit <= 0. {
                    return None;
                }
                // Corner order is clockwise from the top left, in local units.
                corners = radii
                    .to_array()
                    .map(|r| nonnegative(r, 0.).min(limit) / half.y);
                (half, [5., half.x / half.y])
            }
            Primitive::Capsule {
                half_length,
                radius,
            } => {
                if !half_length.is_finite()
                    || half_length < 0.
                    || !radius.is_finite()
                    || radius <= 0.
                {
                    return None;
                }
                (
                    Vec2::new(half_length + radius, radius),
                    [3., half_length / radius],
                )
            }
            Primitive::RegularPolygon { radius, sides } => {
                (Vec2::splat(radius), [4., sides as f32])
            }
            Primitive::Star {
                outer_radius,
                inner_radius,
                points,
            } => (
                Vec2::splat(outer_radius),
                [
                    -(points.max(3) as f32),
                    inner_ratio(inner_radius, outer_radius)?,
                ],
            ),
        };
        if !half.is_finite() || half.min_element() <= 0. || !kind[1].is_finite() {
            return None;
        }
        add(
            Vec2::ZERO,
            Vec2::X * half.x,
            Vec2::Y * half.y,
            kind,
            corners,
            shape.fill_color.a,
        );
    } else if let Some(sprite) = world.get::<Sprite>(entity) {
        let half = sprite.visible_size() * 0.5;
        add(
            sprite.local_center(),
            Vec2::X * half.x,
            Vec2::Y * half.y,
            [0., 0.],
            [0.; 4],
            sprite.material.tint.a,
        );
    } else if let Some(mesh) = world.get::<Mesh2d>(entity) {
        let asset = crate::published_asset(
            world.get_resource::<nara_asset::Assets<Mesh2dAsset>>()?,
            world.get_resource(),
            mesh.mesh,
        )?;
        for indices in asset.indices().as_chunks::<3>().0 {
            let [a, b, c] = indices.map(|i| asset.vertices()[i as usize].position);
            add(a, b - a, c - a, [2., 0.], [0.; 4], mesh.tint.a);
        }
    }
    (!emitters.is_empty()).then_some(emitters)
}

#[cfg(all(test, feature = "wgpu"))]
#[test]
fn gi_rejects_invalid_footprints_and_limits_inner_radii() {
    use nara_render_data::{SdfPrimitive2d::*, SdfShape2d};
    use nara_scene::spatial::{GlobalTransform, Transform};
    let source = Emissive2d {
        intensity: 1.,
        ..Default::default()
    };
    let capture = |primitive, scale| {
        let mut world = nara_ecs::World::new();
        let entity = world
            .spawn(SdfShape2d {
                primitive,
                ..Default::default()
            })
            .id();
        let transform =
            GlobalTransform::from(Transform::default().with_scale(Vec2::splat(scale).extend(1.)));
        gi_emitters(&world, entity, &source, &transform)
    };
    assert!(capture(Circle { radius: 1. }, 1e20).is_none());
    for inner_radius in [f32::NAN, f32::INFINITY] {
        assert!(
            capture(
                Ring {
                    outer_radius: 2.,
                    inner_radius
                },
                1.
            )
            .is_none()
        );
        assert!(
            capture(
                Star {
                    outer_radius: 2.,
                    inner_radius,
                    points: 5
                },
                1.
            )
            .is_none()
        );
    }
    for invalid in [-0.5, f32::NAN, f32::INFINITY] {
        assert!(
            capture(
                Capsule {
                    half_length: invalid,
                    radius: 1.
                },
                1.
            )
            .is_none()
        );
        assert!(
            capture(
                Capsule {
                    half_length: 1.,
                    radius: invalid
                },
                1.
            )
            .is_none()
        );
    }
    for (inner_radius, expected) in [(-1., 0.), (1., 0.5), (3., 1.)] {
        for primitive in [
            Ring {
                outer_radius: 2.,
                inner_radius,
            },
            Star {
                outer_radius: 2.,
                inner_radius,
                points: 5,
            },
        ] {
            assert_eq!(capture(primitive, 1.).unwrap()[0].shape[1], expected);
        }
    }
}
