//! Authored scene components with typed runtime codecs.

use nara_core::Vec4;
#[cfg(feature = "cooked")]
use nara_ecs::Component;
use nara_reflect::{
    ComponentCapability, ComponentCodecError, ComponentFieldId, ComponentFieldPath,
    ComponentFieldSchema, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueRef, Schema, validate_component_value,
};

pub use crate::render_assets::{Mesh3d, StandardMaterial};
use crate::spatial::MorphWeights3d;
pub use crate::spatial::{
    AudioListener3d, AudioReverbZone3d, AudioVelocity3d, OriginExempt, RenderOrder2d,
    SpatialAudio3d, StaticTransform, Transform, Visibility,
};
mod asset_links;
mod camera;
mod physics2d;
mod physics3d;
mod render3d;
mod sprite2d;
mod sprite3d;
mod tilemap2d;
mod vfx3d;

pub use crate::spline::{Spline2d, Spline3d};
pub use asset_links::{Links3d, SceneAssetLinkVisitor, SceneAssetLinks};
pub use camera::*;
pub use physics2d::*;
pub use physics3d::*;
pub use render3d::*;
pub use sprite2d::*;
pub use sprite3d::*;
pub use tilemap2d::*;
pub use vfx3d::*;

fn valid_uv_rect(r: Vec4) -> bool {
    r.is_finite()
        && r.x >= 0.0
        && r.y >= 0.0
        && r.z > 0.0
        && r.w > 0.0
        && r.x + r.z <= 1.0
        && r.y + r.w <= 1.0
}

impl Schema for Visibility {
    const COMPONENT_ID: &'static str = "nara.Visibility";

    fn type_schema() -> Result<ComponentSchema, ComponentCodecError> {
        Ok(ComponentSchema::new(
            ComponentTypeId::new(Self::COMPONENT_ID),
            "Visibility",
            ComponentSchemaVersion::ONE,
        )
        .with_postcard_codec()
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::optional_with_default(
            ComponentFieldId::new("mode"),
            "Mode",
            ComponentFieldPath::from_fields(["mode"]),
            ComponentValueKind::String,
            ComponentValue::String("inherited".into()),
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_choices(["inherited", "visible", "hidden"])]))
    }

    fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
        validate_component_value(&Self::type_schema()?, value)?;
        match value.get("mode") {
            None => Ok(Self::Inherited),
            Some(mode) if mode.kind() == ComponentValueKind::Null => Ok(Self::Inherited),
            Some(mode) => {
                Self::from_schema_mode(mode.as_str().ok_or_else(Self::invalid_schema_mode)?)
            }
        }
    }

    fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
        Ok(ComponentValue::map([(
            "mode",
            ComponentValue::String(self.schema_mode().into()),
        )]))
    }

    nara_reflect::__schema_postcard_methods! {
        fn encode_postcard(&self) -> Result<Vec<u8>, ComponentCodecError> {
            let mut bytes = Vec::new();
            nara_reflect::__macro_support::write_postcard_field(&mut bytes, &Some(self.schema_mode().to_owned()), "mode")?;
            Ok(bytes)
        }

        fn decode_postcard(mut bytes: &[u8]) -> Result<Self, ComponentCodecError> {
            let mode: Option<String> = nara_reflect::__macro_support::read_postcard_field(&mut bytes, "mode")?;
            nara_reflect::__macro_support::finish_postcard(bytes)?;
            match mode.as_deref() {
                Some(mode) => Self::from_schema_mode(mode),
                None => Ok(Self::Inherited),
            }
        }
    }
}

impl Visibility {
    const fn schema_mode(self) -> &'static str {
        match self {
            Self::Inherited => "inherited",
            Self::Visible => "visible",
            Self::Hidden => "hidden",
        }
    }

    fn from_schema_mode(mode: &str) -> Result<Self, ComponentCodecError> {
        match mode {
            "inherited" => Ok(Self::Inherited),
            "visible" => Ok(Self::Visible),
            "hidden" => Ok(Self::Hidden),
            _ => Err(Self::invalid_schema_mode()),
        }
    }

    fn invalid_schema_mode() -> ComponentCodecError {
        ComponentCodecError::invalid_field("mode", "inherited, visible, or hidden")
    }
}

macro_rules! builtin_components {
    ($visit:ident) => {
        $visit! {
            crate::Tags => native,
            Spline2d => native,
            Spline3d => native,
            Transform => native,
            StaticTransform => native,
            RenderOrder2d => native,
            OriginExempt => native,
            crate::spatial::FloatingOrigin3d => initial,
            crate::spatial::StreamingSource3d => initial,
            crate::spatial::StreamingVolume3d => initial,
            crate::spatial::WorldPartitionGridSource => initial,
            MorphWeights3d => initial,
            Visibility => initial,
            SpriteSource => initial,
            ColliderSource => initial,
            ColliderGeometrySource => initial,
            TilemapSource => native,
            TileOrientations => native,
            TilemapTerrainIntent => native,
            AnimationSource => native,
            SpriteAnimatorSource => native,
            CameraSource => initial,
            SkyboxSource => initial,
            EnvironmentMapSource => native,
            DirectionalLight => initial,
            PointLight => initial,
            SpotLight => initial,
            AmbientLight => initial,
            Fog3dSource => initial,
            ReflectionProbe3dSource => native,
            Mesh3d => native,
            StandardMaterial => native,
            ModelScene3dSource => native,
            Sprite3dSource => initial,
            Billboard3dSource => initial,
            Decal3dSource => initial,
            BladeTrail3dSource => native,
            VfxEffect3dSource => native,
            ParticleEmitter3dSource => initial,
            Trail3dSource => initial,
            RigidBody3d => initial,
            Collider3dSource => initial,
            Sensor3d => initial,
            AudioListener3d => initial,
            AudioReverbZone3d => initial,
            AudioVelocity3d => initial,
            SpatialAudio3d => initial,
            crate::spatial::wind3d::WorldWind3d => initial,
        }
    };
}

/// Runs the owning schema validator for built-ins. Project components use their own catalog.
#[cfg(feature = "cook")]
pub fn validate_builtin_component(
    id: &str,
    value: ComponentValueRef<'_>,
) -> Result<(), ComponentCodecError> {
    macro_rules! validate {
        ($($component:ty => $kind:ident),* $(,)?) => {
            match id {
                $(<$component>::COMPONENT_ID => validate_component_value(<$component>::cached_type_schema()?.as_ref(), value),)*
                _ => Ok(()),
            }
        };
    }
    builtin_components!(validate)
}

/// Built-in metadata with complete creation values for a source document inspector.
pub fn builtin_component_schemas() -> Result<Vec<ComponentSchema>, ComponentCodecError> {
    macro_rules! schemas {
        (@schema $component:ty, native) => { <$component>::type_schema()? };
        (@schema $component:ty, initial) => { schema_with_initial::<$component>()? };
        ($($component:ty => $kind:ident),* $(,)?) => {
            Ok(vec![$(schemas!(@schema $component, $kind)),*])
        };
    }
    builtin_components!(schemas)
}

/// Receives the native component types in the built-in scene schema catalog.
#[cfg(feature = "cooked")]
pub trait BuiltinComponentVisitor {
    type Error;

    fn visit<T: Component + Schema>(&mut self) -> Result<(), Self::Error>;
}

/// Visits the native types used by the built-in scene codecs.
#[cfg(feature = "cooked")]
pub fn visit_builtin_components<V: BuiltinComponentVisitor>(
    visitor: &mut V,
) -> Result<(), V::Error> {
    macro_rules! visit {
        ($($component:ty => $kind:ident),* $(,)?) => {
            $(visitor.visit::<$component>()?;)*
        };
    }
    visitor.visit::<crate::Name>()?;
    builtin_components!(visit);
    Ok(())
}

fn schema_with_initial<T: Schema + Default>() -> Result<ComponentSchema, ComponentCodecError> {
    Ok(T::type_schema()?.with_authoring_initial_value(T::default().encode_component()?))
}
