use super::{AssetProductRef, ModelAsset, ModelPrimitive, ModelPrimitiveLod};
use nara_core::Aabb3d;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Self-contained authoring representation of a primitive and its shared LOD bands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename = "ModelPrimitive")]
pub struct ModelPrimitiveManifest {
    pub mesh: AssetProductRef,
    pub material: Option<AssetProductRef>,
    #[serde(default)]
    pub lods: Vec<ModelPrimitiveLod>,
}

impl ModelPrimitive {
    #[must_use]
    pub fn manifest(self, model: &ModelAsset) -> ModelPrimitiveManifest {
        ModelPrimitiveManifest {
            mesh: self.mesh,
            material: self.material,
            lods: self.lods(model).to_vec(),
        }
    }
}

pub(super) fn serialize<S: Serializer>(
    bounds: &Option<Aabb3d>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    bounds
        .map(|b| [b.min().to_array(), b.max().to_array()])
        .serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Aabb3d>, D::Error> {
    Option::<[[f32; 3]; 2]>::deserialize(deserializer)?
        .map(|[min, max]| {
            Aabb3d::new(min.into(), max.into())
                .ok_or_else(|| serde::de::Error::custom("invalid LOD bounds"))
        })
        .transpose()
}

#[test]
fn primitive_ron_defaults_to_no_bands_and_preserves_bounds() {
    let mesh = AssetProductRef::primary("0193f601-2100-7000-8000-000000000017".parse().unwrap());
    let old = format!(
        "ModelPrimitive(mesh:{},material:None)",
        ron::to_string(&mesh).unwrap()
    );
    let mut manifest: ModelPrimitiveManifest = ron::from_str(&old).unwrap();
    assert!(manifest.lods.is_empty());
    manifest.lods.push(ModelPrimitiveLod {
        mesh,
        triangle_count: 2,
        geometric_error: 0.,
        max_distance: Some(10.),
        bounds: Aabb3d::new(nara_core::Vec3::ZERO, nara_core::Vec3::ONE),
    });
    assert_eq!(
        ron::from_str::<ModelPrimitiveManifest>(&ron::to_string(&manifest).unwrap()).unwrap(),
        manifest
    );
}
