use std::sync::Arc;

use crate::{AssetError, AssetProductRef, AssetSlot, Handle, image::ImageAsset};

/// Identity and extent metadata for a render target, independent of its GPU allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct RenderImage2d {
    pub width: u32,
    pub height: u32,
}

impl RenderImage2d {
    /// Allocates the logical identity of one image target. Retain it across extent changes.
    pub fn allocate_handle() -> Result<Handle<Self>, AssetError> {
        crate::allocate_anonymous_handle()
    }
}

/// A sampled texture from the asset store or an image produced in the render graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextureRef {
    Image(AssetSlot<ImageAsset>),
    RenderTarget(Handle<RenderImage2d>),
}

impl TextureRef {
    pub fn image(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self::Image(image.into())
    }

    pub const fn product(product: AssetProductRef) -> Self {
        Self::Image(AssetSlot::product(product))
    }

    pub const fn handle(handle: Handle<ImageAsset>) -> Self {
        Self::Image(AssetSlot::handle(handle))
    }

    pub fn inline(image: impl Into<Arc<ImageAsset>>) -> Self {
        Self::Image(AssetSlot::inline(image))
    }

    pub const fn render_target(handle: Handle<RenderImage2d>) -> Self {
        Self::RenderTarget(handle)
    }

    pub const fn product_ref(&self) -> Option<AssetProductRef> {
        match self {
            Self::Image(image) => image.product_ref(),
            Self::RenderTarget(_) => None,
        }
    }

    pub const fn target(&self) -> Option<Handle<RenderImage2d>> {
        match self {
            Self::RenderTarget(target) => Some(*target),
            Self::Image(_) => None,
        }
    }

    #[cfg(feature = "runtime")]
    pub fn resolve<'a>(&'a self, world: &'a nara_ecs::World) -> Option<&'a ImageAsset> {
        match self {
            Self::Image(slot) => {
                crate::resolve_slot(
                    Some(slot),
                    nara_asset_core::AssetWorldView::server(world),
                    |id| nara_asset_core::AssetWorldView::state::<ImageAsset>(world, id),
                    world.get_resource::<crate::Assets<ImageAsset>>(),
                )
                .value
            }
            Self::RenderTarget(_) => None,
        }
    }
}

impl From<Handle<RenderImage2d>> for TextureRef {
    fn from(target: Handle<RenderImage2d>) -> Self {
        Self::render_target(target)
    }
}

macro_rules! image_refs {
    ($($image:ty),* $(,)?) => {$(
        impl From<$image> for TextureRef {
            fn from(image: $image) -> Self {
                Self::image(image)
            }
        }
    )*};
}

image_refs!(
    AssetSlot<ImageAsset>,
    AssetProductRef,
    Handle<ImageAsset>,
    ImageAsset,
    Arc<ImageAsset>
);

#[cfg(feature = "reflect")]
mod reflect {
    use nara_reflect::{
        ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, SchemaValue,
    };

    use super::{AssetProductRef, TextureRef};

    fn runtime_texture() -> ComponentCodecError {
        ComponentCodecError::invalid_field("texture", "an authored image product reference")
    }

    impl SchemaValue for TextureRef {
        const HAS_ASSET_REFERENCES: bool = true;

        fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
            AssetProductRef::value_shape()
        }

        fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
            self.product_ref().ok_or_else(runtime_texture)?.encode()
        }

        fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
            AssetProductRef::decode(value, field).map(Self::product)
        }
    }

    nara_reflect::__schema_postcard_methods! {
        impl nara_reflect::PostcardField for TextureRef {
            const HAS_REFERENCES: bool = true;

            fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(
                &self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
            ) -> Result<S::Ok, S::Error> {
                let product = self.product_ref().ok_or_else(|| {
                    nara_reflect::__macro_support::postcard_serde::ser::Error::custom(runtime_texture())
                })?;
                nara_reflect::PostcardField::write(&product, serializer, depth, budget)
            }

            fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(
                deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget,
            ) -> Result<Self, D::Error> {
                <AssetProductRef as nara_reflect::PostcardField>::read(deserializer, depth, budget).map(Self::product)
            }

            fn visit_references(
                &self, visit: &mut dyn FnMut(nara_reflect::PostcardReference),
            ) -> Result<(), ComponentCodecError> {
                nara_reflect::PostcardField::visit_references(&self.product_ref().ok_or_else(runtime_texture)?, visit)
            }
        }
    }
}
