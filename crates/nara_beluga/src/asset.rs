use beluga_core::{
    AlphaEncoding, AtlasPageData, Blg1Error, ClipMaskData, ClipScope, LoadLimits, RigData,
    SubRigAnchorData, decode_blg1,
};
use nara_asset::{
    AssetError, AssetLoadContext, AssetLoader, AssetProductRef, AssetSlot, Handle, NpakEntryKind,
    RenderImage2d, TextureRef, image::ImageAsset,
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
    #[error("missing mask texture binding for clip mask {mask_id}")]
    MissingMask { mask_id: u16 },
    #[error("missing clip mask definition for clip mask {mask_id}")]
    MissingMaskDefinition { mask_id: u16 },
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
    #[error("invalid expression index {index} (rig defines {len})")]
    InvalidExpression { index: u16, len: usize },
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

/// Immutable shared Beluga rig asset paired with its resolved atlas page textures and optional
/// Tier C clipping mask textures.
#[derive(Debug, Clone)]
pub struct BelugaAsset {
    data: Arc<RigData>,
    pages: Vec<BelugaPageTextures>,
    mask_textures: Vec<Option<TextureRef>>,
    mask_uv_bounds: Vec<Option<[f32; 4]>>,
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
        Ok(Self {
            data,
            pages,
            mask_textures: Vec::new(),
            mask_uv_bounds: Vec::new(),
        })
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
        let mut mask_textures = self.mask_textures.clone();
        for mask in mask_textures.iter_mut().flatten() {
            if let Some(product) = mask.product_ref() {
                *mask = TextureRef::handle(resolve(product)?);
            }
        }
        Ok(Self {
            data: Arc::clone(&self.data),
            pages,
            mask_textures,
            mask_uv_bounds: self.mask_uv_bounds.clone(),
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

    /// Binds an 8-bit / RGBA8 clipping mask texture for Tier C `ClipScope::MaskedDraw { mask_id }`.
    ///
    /// Clears any previously bound entity-local `uv_bounds` for `mask_id` so the mask samples in
    /// albedo UV space unless [`Self::with_mask_texture_bounds`] is used.
    pub fn with_mask_texture(mut self, mask_id: u16, texture: impl Into<TextureRef>) -> Self {
        let idx = usize::from(mask_id);
        if self.mask_textures.len() <= idx {
            self.mask_textures.resize(idx + 1, None);
        }
        self.mask_textures[idx] = Some(texture.into());
        if let Some(bounds) = self.mask_uv_bounds.get_mut(idx) {
            *bounds = None;
        }
        self
    }

    /// Binds an 8-bit / RGBA8 clipping mask texture along with entity-local projection bounds
    /// `[min_x, min_y, max_x, max_y]` for Tier C `ClipScope::MaskedDraw { mask_id }`.
    pub fn with_mask_texture_bounds(
        mut self,
        mask_id: u16,
        texture: impl Into<TextureRef>,
        uv_bounds: [f32; 4],
    ) -> Self {
        let idx = usize::from(mask_id);
        if self.mask_textures.len() <= idx {
            self.mask_textures.resize(idx + 1, None);
        }
        if self.mask_uv_bounds.len() <= idx {
            self.mask_uv_bounds.resize(idx + 1, None);
        }
        self.mask_textures[idx] = Some(texture.into());
        self.mask_uv_bounds[idx] = Some(uv_bounds);
        self
    }

    /// Binds an offscreen [`RenderImage2d`] render target as a live per-frame Tier C clipping mask
    /// for `mask_id` with entity-local projection bounds `[min_x, min_y, max_x, max_y]`.
    pub fn bind_dynamic_mask_rt(
        &mut self,
        mask_id: u16,
        render_target: Handle<RenderImage2d>,
        uv_bounds: [f32; 4],
    ) {
        let idx = usize::from(mask_id);
        if self.mask_textures.len() <= idx {
            self.mask_textures.resize(idx + 1, None);
        }
        if self.mask_uv_bounds.len() <= idx {
            self.mask_uv_bounds.resize(idx + 1, None);
        }
        self.mask_textures[idx] = Some(TextureRef::render_target(render_target));
        self.mask_uv_bounds[idx] = Some(uv_bounds);
    }

    /// Builder variant of [`Self::bind_dynamic_mask_rt`].
    pub fn with_dynamic_mask_rt(
        mut self,
        mask_id: u16,
        render_target: Handle<RenderImage2d>,
        uv_bounds: [f32; 4],
    ) -> Self {
        self.bind_dynamic_mask_rt(mask_id, render_target, uv_bounds);
        self
    }

    /// Returns all bound Tier C clipping mask textures indexed by `mask_id`.
    pub fn mask_textures(&self) -> &[Option<TextureRef>] {
        &self.mask_textures
    }

    /// Returns the bound clipping mask texture for `mask_id`, if present.
    pub fn mask_texture(&self, mask_id: u16) -> Option<&TextureRef> {
        self.mask_textures
            .get(usize::from(mask_id))
            .and_then(Option::as_ref)
    }

    /// Returns the optional entity-local mask UV projection bounds for `mask_id`.
    pub fn mask_uv_bounds(&self, mask_id: u16) -> Option<[f32; 4]> {
        self.mask_uv_bounds
            .get(usize::from(mask_id))
            .copied()
            .flatten()
    }

    /// Finds an expression index by name.
    pub fn find_expression_index(&self, name: &str) -> Option<u16> {
        self.data
            .expressions
            .iter()
            .position(|e| e.name == name)
            .and_then(|idx| u16::try_from(idx).ok())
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

/// Resolved clipping mask binding returned by [`BelugaMaskResolver`] when loading a `.blg` payload.
#[derive(Debug, Clone)]
pub struct BelugaMaskBinding {
    pub texture: TextureRef,
    pub uv_bounds: Option<[f32; 4]>,
}

impl BelugaMaskBinding {
    /// Creates a UV-space clipping mask binding.
    pub fn new(texture: impl Into<TextureRef>) -> Self {
        Self {
            texture: texture.into(),
            uv_bounds: None,
        }
    }

    /// Attaches entity-local `[min_x, min_y, max_x, max_y]` projection bounds to this mask.
    pub fn with_uv_bounds(mut self, uv_bounds: [f32; 4]) -> Self {
        self.uv_bounds = Some(uv_bounds);
        self
    }
}

/// Optional Tier C clipping mask resolver callback invoked by [`BelugaBlg1Loader`] for each
/// [`ClipMaskData`] entry in a cooked `.blg` payload.
pub type BelugaMaskResolver =
    Arc<dyn Fn(&AssetProductRef, &ClipMaskData) -> Option<BelugaMaskBinding> + Send + Sync>;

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
/// declared atlas pages through the optional page resolver, resolves optional Tier C clipping
/// masks through [`Self::with_mask_resolver`], and registers hard `Image` product dependencies
/// on [`AssetLoadContext`] for any [`AssetProductRef`]-backed textures.
#[derive(Clone, Default)]
pub struct BelugaBlg1Loader {
    pub limits: LoadLimits,
    resolver: Option<BelugaPageResolver>,
    mask_resolver: Option<BelugaMaskResolver>,
}

impl std::fmt::Debug for BelugaBlg1Loader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BelugaBlg1Loader")
            .field("limits", &self.limits)
            .field("has_resolver", &self.resolver.is_some())
            .field("has_mask_resolver", &self.mask_resolver.is_some())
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

    /// Attaches an optional Tier C clipping mask resolver mapping `(product_ref, clip_mask)` to
    /// [`BelugaMaskBinding`] (either [`AssetProductRef`]-backed or handle/inline bindings).
    pub fn with_mask_resolver(
        mut self,
        resolver: impl Fn(&AssetProductRef, &ClipMaskData) -> Option<BelugaMaskBinding>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.mask_resolver = Some(Arc::new(resolver));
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
        let mut asset = BelugaAsset::from_blg1_with_pages(bytes, self.limits, |idx, page| {
            self.resolver
                .as_ref()
                .and_then(|resolve| resolve(&product_ref, idx, page))
        })?;
        if let Some(resolve_mask) = &self.mask_resolver {
            let clip_masks = asset.data().clip_masks.clone();
            for clip_mask in &clip_masks {
                if let Some(binding) = resolve_mask(&product_ref, clip_mask) {
                    asset = match binding.uv_bounds {
                        Some(bounds) => asset.with_mask_texture_bounds(
                            clip_mask.mask_id,
                            binding.texture,
                            bounds,
                        ),
                        None => asset.with_mask_texture(clip_mask.mask_id, binding.texture),
                    };
                }
            }
        }
        for page in asset.pages() {
            if let Some(product) = page.texture.product_ref() {
                context.depend_on_product(product, NpakEntryKind::Image)?;
            }
            if let Some(product) = page.normal.as_ref().and_then(AssetSlot::product_ref) {
                context.depend_on_product(product, NpakEntryKind::Image)?;
            }
        }
        for mask in asset.mask_textures().iter().flatten() {
            if let Some(product) = mask.product_ref() {
                context.depend_on_product(product, NpakEntryKind::Image)?;
            }
        }
        Ok(asset)
    }
}
