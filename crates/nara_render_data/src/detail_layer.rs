//! Authored image detail on an individual mesh.
use nara_asset::{
    TextureRef,
    image::{AddressMode, SamplerDescriptor},
};
use nara_core::Vec2;
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

/// Optional stock surface controls. Attach alongside [`crate::StandardMaterial`]
/// to vary a shared material asset per mesh without duplicating its textures.
/// The four `detail_*` fields generate procedural microstructure. Attach a
/// [`crate::DetailLayer3d`] for independently mapped authored textures.
#[derive(Clone, Copy, Debug, Default, Component, PartialEq)]
pub struct StandardMaterial3d {
    /// Procedural microstructure frequency per base UV tile.
    pub detail_uv_scale: f32,
    /// Albedo contrast in [0, 1].
    pub detail_albedo_strength: f32,
    /// Additive roughness variation in [0, 1].
    pub detail_roughness_strength: f32,
    /// Normal perturbation in [0, 1].
    pub detail_normal_strength: f32,
    /// World-space repetitions per unit. Zero keeps the authored UVs.
    pub triplanar_scale: f32,
    /// Axis blend exponent, clamped to [1, 32]. Zero selects 4.
    pub triplanar_sharpness: f32,
}

impl StandardMaterial3d {
    /// Canonical representation for material caching and surface packing.
    #[must_use]
    pub fn key(self) -> [u32; 6] {
        fn positive(x: f32) -> f32 {
            if x.is_finite() && x > 0.0 { x } else { 0.0 }
        }
        let mut fields = [0.0; 6];
        let strengths = [
            self.detail_albedo_strength,
            self.detail_roughness_strength,
            self.detail_normal_strength,
        ]
        .map(|x| positive(x).min(1.0));
        if positive(self.detail_uv_scale) > 0.0 && strengths != [0.0; 3] {
            fields[0] = self.detail_uv_scale;
            fields[1..4].copy_from_slice(&strengths);
        }
        if positive(self.triplanar_scale) > 0.0 {
            fields[4] = self.triplanar_scale;
            let sharpness = positive(self.triplanar_sharpness);
            fields[5] = if sharpness == 0.0 {
                4.0
            } else {
                sharpness.clamp(1.0, 32.0)
            };
        }
        fields.map(f32::to_bits)
    }
}

/// Detail coordinates before tiling. The mask always uses unscaled mesh UVs.
#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
#[cfg_attr(
    any(feature = "serde", feature = "authoring"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum SurfaceMapping3d {
    #[default]
    #[schema(discriminant = 0)]
    Uv0,
    #[schema(discriminant = 1)]
    Uv1,
    /// Blend YZ, ZX and XY projections with normalized |normal|^sharpness weights.
    #[schema(discriminant = 2)]
    WorldTriplanar {
        /// Clamped to 1..=32. Zero and non-finite values select 4.
        #[cfg_attr(any(feature = "serde", feature = "authoring"), serde(default))]
        sharpness: f32,
    },
}

/// Optional image maps applied after procedural microstructure and before material hooks.
/// Attach alongside `StandardMaterial`. Serialized textures are image product references.
/// Each channel's weight is mask × strength × channel strength.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.DetailLayer3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[cfg_attr(
    any(feature = "serde", feature = "authoring"),
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct DetailLayer3d {
    /// Linear or sRGB. Multiply base RGB by mix(1, 2 × linear RGB, weight), preserving alpha.
    #[cfg_attr(
        any(feature = "serde", feature = "authoring"),
        serde(with = "image_product")
    )]
    pub albedo: Option<TextureRef>,
    /// Linear tangent-space RG. Reconstruct positive Z and blend by whiteout or world slopes.
    #[cfg_attr(
        any(feature = "serde", feature = "authoring"),
        serde(with = "image_product")
    )]
    pub normal: Option<TextureRef>,
    /// Add (R - 0.5) × 2 × weight to perceptual roughness and clamp to 0.045..=1.
    #[cfg_attr(
        any(feature = "serde", feature = "authoring"),
        serde(with = "image_product")
    )]
    pub roughness: Option<TextureRef>,
    /// Linear R at UV1 for Uv1, UV0 otherwise. Absent means one, unresolved suppresses detail.
    #[cfg_attr(
        any(feature = "serde", feature = "authoring"),
        serde(with = "image_product")
    )]
    pub mask: Option<TextureRef>,
    pub mapping: SurfaceMapping3d,
    /// Repeats per UV tile or world unit. Invalid components default to four.
    pub uv_scale: Vec2,
    pub albedo_strength: f32,
    pub normal_strength: f32,
    pub roughness_strength: f32,
    /// Master weight. All strengths are clamped to 0..=1, non-finite values disable their channel.
    pub strength: f32,
}

impl Default for DetailLayer3d {
    fn default() -> Self {
        Self {
            albedo: None,
            normal: None,
            roughness: None,
            mask: None,
            mapping: SurfaceMapping3d::Uv0,
            uv_scale: Vec2::splat(4.0),
            albedo_strength: 1.0,
            normal_strength: 1.0,
            roughness_strength: 0.5,
            strength: 1.0,
        }
    }
}

#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
impl nara_scene::components::SceneAssetLinks for DetailLayer3d {
    fn visit_asset_links(&self, visit: &mut nara_scene::components::SceneAssetLinkVisitor<'_>) {
        for (field, texture) in self.textures() {
            if let Some(product) = texture.product_ref() {
                visit(field, product, nara_asset::NpakEntryKind::Image);
            }
        }
    }
}

impl DetailLayer3d {
    /// All authored references, including channels whose weights may be animated later.
    pub fn textures(&self) -> impl Iterator<Item = (&'static str, &TextureRef)> {
        [
            ("albedo", &self.albedo),
            ("normal", &self.normal),
            ("roughness", &self.roughness),
            ("mask", &self.mask),
        ]
        .into_iter()
        .filter_map(|(name, map)| map.as_ref().map(|texture| (name, texture)))
    }

    /// A world projection uses mesh UVs only for its mask.
    pub fn required_uv_set(&self) -> Option<usize> {
        let layer = self.active()?;
        match layer.mapping {
            SurfaceMapping3d::Uv0 => Some(0),
            SurfaceMapping3d::Uv1 => Some(1),
            SurfaceMapping3d::WorldTriplanar { .. } => layer.mask.map(|_| 0),
        }
    }

    /// The scalar atlas accepts resident images only.
    pub fn render_target_fields(&self) -> impl Iterator<Item = &'static str> {
        self.textures().filter_map(|(field, texture)| {
            matches!(texture, TextureRef::RenderTarget(_)).then_some(field)
        })
    }

    /// Tiled maps use trilinear filtering. The mask clamps at the mesh chart edges.
    pub const TILE_SAMPLER: SamplerDescriptor = SamplerDescriptor {
        address_mode_u: AddressMode::Repeat,
        address_mode_v: AddressMode::Repeat,
        ..SamplerDescriptor::LINEAR_CLAMP
    };
    pub const MASK_SAMPLER: SamplerDescriptor = SamplerDescriptor::LINEAR_CLAMP;

    /// Return the finite rendering parameters and referenced active maps, before asset resolution.
    #[must_use]
    pub fn active(&self) -> Option<Self> {
        fn weight(x: f32) -> f32 {
            if x.is_finite() && x > 0.0 {
                x.min(1.0)
            } else {
                0.0
            }
        }
        let strength = weight(self.strength);
        if strength == 0.0 {
            return None;
        }
        let mut layer = self.clone();
        layer.strength = strength;
        for (map, channel) in [
            (&mut layer.albedo, &mut layer.albedo_strength),
            (&mut layer.normal, &mut layer.normal_strength),
            (&mut layer.roughness, &mut layer.roughness_strength),
        ] {
            *channel = weight(*channel);
            if *channel * strength == 0.0 {
                *map = None;
            }
        }
        if layer.albedo.is_none() && layer.normal.is_none() && layer.roughness.is_none() {
            return None;
        }
        layer.uv_scale = self
            .uv_scale
            .map(|x| if x.is_finite() && x > 0.0 { x } else { 4.0 });
        if let SurfaceMapping3d::WorldTriplanar { sharpness } = &mut layer.mapping {
            *sharpness = if *sharpness == 0.0 || !sharpness.is_finite() {
                4.0
            } else {
                sharpness.clamp(1.0, 32.0)
            };
        }
        Some(layer)
    }
}

#[cfg(any(feature = "serde", feature = "authoring"))]
mod image_product {
    use nara_asset::{AssetProductRef, TextureRef};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(
        map: &Option<TextureRef>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        map.as_ref()
            .map(|texture| {
                texture
                    .product_ref()
                    .ok_or_else(|| serde::ser::Error::custom("expected an authored image product"))
            })
            .transpose()?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<TextureRef>, D::Error> {
        Ok(Option::<AssetProductRef>::deserialize(deserializer)?.map(TextureRef::product))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_schema_and_active_parameters() {
        assert!(
            crate::builtin_render_data_schemas()
                .unwrap()
                .contains(&DetailLayer3d::type_schema().unwrap())
        );
        let mut layer = DetailLayer3d {
            albedo: Some(
                nara_asset::AssetProductRef::from_bytes([7; 32])
                    .unwrap()
                    .into(),
            ),
            albedo_strength: 1.5,
            uv_scale: Vec2::new(f32::NAN, -1.0),
            ..Default::default()
        };
        for (sharpness, expected) in [(0.0, 4.0), (-1.0, 1.0), (55.0, 32.0), (f32::NAN, 4.0)] {
            layer.mapping = SurfaceMapping3d::WorldTriplanar { sharpness };
            let active = layer.active().unwrap();
            assert_eq!(active.uv_scale, Vec2::splat(4.0));
            assert_eq!(active.albedo_strength, 1.0);
            assert_eq!(
                active.mapping,
                SurfaceMapping3d::WorldTriplanar {
                    sharpness: expected
                }
            );
        }
        layer.albedo_strength = f32::INFINITY;
        assert!(layer.active().is_none());
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn detail_scene_links_include_every_image_even_with_animated_weights_off() {
        use nara_scene::components::SceneAssetLinks;
        let products =
            [1, 2, 3, 4].map(|id| nara_asset::AssetProductRef::from_bytes([id; 32]).unwrap());
        let [albedo, normal, roughness, mask] = products.map(TextureRef::product);
        let layer = DetailLayer3d {
            albedo: Some(albedo),
            normal: Some(normal),
            roughness: Some(roughness),
            mask: Some(mask),
            strength: 0.0,
            ..Default::default()
        };
        let mut actual = Vec::new();
        layer.visit_asset_links(&mut |field, reference, kind| {
            assert_eq!(kind, nara_asset::NpakEntryKind::Image);
            actual.push((field, reference));
        });
        let expected = ["albedo", "normal", "roughness", "mask"]
            .into_iter()
            .zip(products);
        assert!(actual.into_iter().eq(expected));
    }

    #[cfg(feature = "authoring")]
    #[test]
    fn detail_product_roundtrip() {
        let map = TextureRef::product(nara_asset::AssetProductRef::from_bytes([9; 32]).unwrap());
        let layer = DetailLayer3d {
            albedo: Some(map.clone()),
            normal: Some(map.clone()),
            roughness: Some(map.clone()),
            mask: Some(map),
            mapping: SurfaceMapping3d::WorldTriplanar { sharpness: 7.0 },
            ..Default::default()
        };
        let encoded = ron::to_string(&layer).unwrap();
        assert_eq!(ron::from_str::<DetailLayer3d>(&encoded).unwrap(), layer);
        assert_eq!(
            ron::from_str::<DetailLayer3d>("()").unwrap(),
            DetailLayer3d::default()
        );
    }
}
