use beluga_core::{
    AlphaEncoding, AtlasPageData, Blg1Error, ClipScope, LoadLimits, RigData, SubRigAnchorData,
    decode_blg1,
};
use nara_asset::{
    AssetError, AssetLoadContext, AssetLoader, AssetProductRef, AssetSlot, Handle, NpakEntryKind,
    TextureRef, image::ImageAsset,
};
use std::sync::Arc;

/// Errors produced while loading, stepping, or publishing a Beluga rig in Nara.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BelugaError {
    #[error(transparent)]
    Blg1(#[from] Blg1Error),
    #[error("atlas page count mismatch: rig expects {expected}, got {provided}")]
    PageCountMismatch { expected: usize, provided: usize },
    #[error("missing texture binding for atlas page {index}")]
    MissingPage { index: u16 },
    #[error(
        "atlas page {index} uses Straight alpha encoding, which is incompatible with a premultiplied RenderTarget"
    )]
    RenderTargetStraightAlpha { index: u16 },
    #[error(
        "geometry capacity exceeded: {vertices}/{max_vertices} vertices, {indices}/{max_indices} indices"
    )]
    Capacity {
        vertices: usize,
        max_vertices: usize,
        indices: usize,
        max_indices: usize,
    },
    #[error("unsupported clip scope for DynamicMesh2d publication: {0:?}")]
    UnsupportedClipScope(ClipScope),
    #[error(transparent)]
    Mesh(#[from] nara_render_data::DynamicMesh2dError),
    #[error("invalid animation delta {0}")]
    InvalidDelta(f32),
    #[error("invalid animation delay {0}")]
    InvalidDelay(f32),
    #[error("invalid animation mix duration {0}")]
    InvalidMixDuration(f32),
    #[error("invalid clip index {0}")]
    InvalidClip(u16),
    #[error("invalid param index {0}")]
    InvalidParam(u16),
    #[error("invalid non-finite param value {0}")]
    InvalidParamValue(f32),
    #[error("invalid skin index {0}")]
    InvalidSkin(u16),
    #[error("invalid state machine index {0}")]
    InvalidStateMachine(u16),
    #[error("invalid trigger index {trigger} for state machine {machine}")]
    InvalidTrigger { machine: u16, trigger: u16 },
    #[error("missing DynamicMesh2d for Beluga pose publication")]
    MissingMesh,
    #[error("BelugaAsset handle is not resident in Assets<BelugaAsset>")]
    MissingAsset,
}

/// Texture bindings for a single Beluga atlas page.
#[derive(Debug, Clone)]
pub struct BelugaPageTextures {
    pub texture: TextureRef,
    pub normal: Option<AssetSlot<ImageAsset>>,
}

impl BelugaPageTextures {
    /// Creates a page binding with an albedo texture and no normal map.
    pub fn new(texture: impl Into<TextureRef>) -> Self {
        Self {
            texture: texture.into(),
            normal: None,
        }
    }

    /// Attaches an optional normal-map texture for lit 2.5D shading.
    pub fn with_normal(mut self, normal: AssetSlot<ImageAsset>) -> Self {
        self.normal = Some(normal);
        self
    }
}

/// Immutable shared Beluga rig asset paired with its resolved atlas page textures.
#[derive(Debug, Clone)]
pub struct BelugaAsset {
    data: Arc<RigData>,
    pages: Vec<BelugaPageTextures>,
}

const _: fn() = || {
    fn assert_asset<T: nara_asset::Asset>() {}
    assert_asset::<BelugaAsset>();
};

impl BelugaAsset {
    /// Binds an already-decoded [`RigData`] to its atlas page textures.
    pub fn new(data: Arc<RigData>, pages: Vec<BelugaPageTextures>) -> Result<Self, BelugaError> {
        if pages.len() != data.atlas_pages.len() {
            return Err(BelugaError::PageCountMismatch {
                expected: data.atlas_pages.len(),
                provided: pages.len(),
            });
        }
        for (idx, (page_data, binding)) in data.atlas_pages.iter().zip(&pages).enumerate() {
            if matches!(binding.texture, TextureRef::RenderTarget(_))
                && page_data.alpha_encoding == AlphaEncoding::Straight
            {
                return Err(BelugaError::RenderTargetStraightAlpha { index: idx as u16 });
            }
        }
        Ok(Self { data, pages })
    }

    /// Decodes a cooked `BLG1` payload under explicit [`LoadLimits`] and binds its atlas pages.
    pub fn from_blg1(
        bytes: &[u8],
        limits: LoadLimits,
        pages: Vec<BelugaPageTextures>,
    ) -> Result<Self, BelugaError> {
        let data = Arc::new(decode_blg1(bytes, limits)?);
        Self::new(data, pages)
    }

    /// Decodes a cooked `BLG1` payload under explicit [`LoadLimits`] and resolves each declared
    /// atlas page through `resolve`.
    pub fn from_blg1_with_pages(
        bytes: &[u8],
        limits: LoadLimits,
        mut resolve: impl FnMut(usize, &AtlasPageData) -> Option<BelugaPageTextures>,
    ) -> Result<Self, BelugaError> {
        let data = Arc::new(decode_blg1(bytes, limits)?);
        let mut pages = Vec::with_capacity(data.atlas_pages.len());
        for (idx, page) in data.atlas_pages.iter().enumerate() {
            let textures =
                resolve(idx, page).ok_or(BelugaError::MissingPage { index: idx as u16 })?;
            pages.push(textures);
        }
        Self::new(data, pages)
    }

    /// Resolves any [`AssetProductRef`]-backed page textures into world-local [`Handle<ImageAsset>`]s.
    pub fn bind_images(
        &self,
        mut resolve: impl FnMut(AssetProductRef) -> Result<Handle<ImageAsset>, AssetError>,
    ) -> Result<Self, AssetError> {
        let mut pages = self.pages.clone();
        for page in &mut pages {
            if let Some(product) = page.texture.product_ref() {
                page.texture = TextureRef::handle(resolve(product)?);
            }
            if let Some(product) = page.normal.as_ref().and_then(AssetSlot::product_ref) {
                page.normal = Some(AssetSlot::handle(resolve(product)?));
            }
        }
        Ok(Self {
            data: Arc::clone(&self.data),
            pages,
        })
    }

    /// Returns the shared immutable [`RigData`].
    pub fn data(&self) -> &Arc<RigData> {
        &self.data
    }

    /// Returns `true` when both assets reference the exact same [`RigData`] allocation.
    pub fn same_rig_data(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }

    /// Returns all bound atlas page textures.
    pub fn pages(&self) -> &[BelugaPageTextures] {
        &self.pages
    }

    /// Returns the texture binding for atlas page `index`, if present.
    pub fn page(&self, index: u16) -> Option<&BelugaPageTextures> {
        self.pages.get(index as usize)
    }

    /// Finds a bone index by name.
    pub fn find_bone_index(&self, name: &str) -> Option<u16> {
        self.data
            .bones
            .iter()
            .position(|b| b.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    /// Finds a slot index by name.
    pub fn find_slot_index(&self, name: &str) -> Option<u16> {
        self.data
            .slots
            .iter()
            .position(|s| s.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    /// Finds a clip index by name.
    pub fn find_clip_index(&self, name: &str) -> Option<u16> {
        self.data
            .clips
            .iter()
            .position(|c| c.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    /// Finds a parameter index by name.
    pub fn find_param_index(&self, name: &str) -> Option<u16> {
        self.data
            .params
            .iter()
            .position(|p| p.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    /// Finds a skin index by name.
    pub fn find_skin_index(&self, name: &str) -> Option<u16> {
        self.data
            .skins
            .iter()
            .position(|s| s.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }

    /// Returns all authored sub-rig mount anchors declared in this rig.
    pub fn sub_rig_anchors(&self) -> &[SubRigAnchorData] {
        &self.data.sub_rig_anchors
    }

    /// Finds a sub-rig anchor index by name.
    pub fn find_sub_rig_anchor_index(&self, name: &str) -> Option<u16> {
        self.data
            .sub_rig_anchors
            .iter()
            .position(|a| a.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
    }
}

/// Page texture resolver callback invoked by [`BelugaBlg1Loader`] when loading a `.blg` payload.
pub type BelugaPageResolver = Arc<
    dyn Fn(&AssetProductRef, usize, &AtlasPageData) -> Option<BelugaPageTextures> + Send + Sync,
>;

/// Errors produced by [`BelugaBlg1Loader`].
#[derive(Debug, thiserror::Error)]
pub enum BelugaLoaderError {
    #[error(transparent)]
    Asset(#[from] BelugaError),
    #[error(transparent)]
    Dependency(#[from] AssetError),
}

/// [`AssetLoader`] for cooked `.blg` (`BLG1`) binary rig payloads.
///
/// Decodes `BLG1` bytes under [`Self::limits`] (`LoadLimits::default()` by default), resolves
/// declared atlas pages through the optional page resolver, and registers hard `Image` product
/// dependencies on [`AssetLoadContext`] for any [`AssetProductRef`]-backed page textures.
#[derive(Clone, Default)]
pub struct BelugaBlg1Loader {
    pub limits: LoadLimits,
    resolver: Option<BelugaPageResolver>,
}

impl std::fmt::Debug for BelugaBlg1Loader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BelugaBlg1Loader")
            .field("limits", &self.limits)
            .field("has_resolver", &self.resolver.is_some())
            .finish()
    }
}

impl BelugaBlg1Loader {
    /// Creates a `.blg` loader with [`LoadLimits::default()`] and no page resolver.
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the [`LoadLimits`] enforced when decoding `BLG1` payloads.
    pub fn with_limits(mut self, limits: LoadLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Attaches a page resolver mapping `(product_ref, page_index, page_data)` to
    /// [`BelugaPageTextures`] (either [`AssetProductRef`]-backed or handle/inline bindings).
    pub fn with_page_resolver(
        mut self,
        resolver: impl Fn(&AssetProductRef, usize, &AtlasPageData) -> Option<BelugaPageTextures>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.resolver = Some(Arc::new(resolver));
        self
    }
}

impl AssetLoader for BelugaBlg1Loader {
    type Asset = BelugaAsset;
    type Error = BelugaLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<BelugaAsset, Self::Error> {
        let product_ref = context.reference();
        let asset = BelugaAsset::from_blg1_with_pages(bytes, self.limits, |idx, page| {
            self.resolver
                .as_ref()
                .and_then(|resolve| resolve(&product_ref, idx, page))
        })?;
        for page in asset.pages() {
            if let Some(product) = page.texture.product_ref() {
                context.depend_on_product(product, NpakEntryKind::Image)?;
            }
            if let Some(product) = page.normal.as_ref().and_then(AssetSlot::product_ref) {
                context.depend_on_product(product, NpakEntryKind::Image)?;
            }
        }
        Ok(asset)
    }
}
