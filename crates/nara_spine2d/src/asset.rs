use nara_asset::{AssetError, AssetProductRef, AssetSlot, Handle, TextureRef, image::ImageAsset};
use nara_render_data::AlphaEncoding2d;
use spine2d::{Atlas, AtlasId, AtlasPage, AttachmentData, SkeletonData};
use std::sync::Arc;

// Only the public split parse/bind API needs to recover a digest from bare runtime data.
#[cfg(feature = "binary")]
type ParsedExports =
    std::collections::HashMap<spine2d::SkeletonDataId, (std::sync::Weak<SkeletonData>, [u8; 32])>;
#[cfg(feature = "binary")]
fn parsed_exports() -> std::sync::MutexGuard<'static, ParsedExports> {
    static EXPORTS: std::sync::LazyLock<std::sync::Mutex<ParsedExports>> =
        std::sync::LazyLock::new(Default::default);
    let mut exports = EXPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    exports.retain(|_, (data, _)| data.strong_count() != 0);
    exports
}

/// Each file's byte cap applies before parsing, limited further by
/// `runtime.max_input_bytes`. spine2d's JSON loader still builds its serde
/// `Root` before converting structural tables, so these budgets cannot bound
/// peak serde allocation on hostile JSON. Decoded byte accounting, JSON depth
/// and linked mesh resolution depth apply only during parsing.
///
/// All entry points check decoded bones, slots, skins, attachments, vertices,
/// sequences, animations, timelines, frames, atlas pages and regions before
/// resolving textures in [`SpineAsset::bind`].
#[derive(Clone, Copy, Debug)]
pub struct LoadLimits {
    pub max_json_bytes: usize,
    pub max_binary_bytes: usize,
    pub max_atlas_bytes: usize,
    /// Across all skins, including linked mesh entries.
    pub max_attachments: usize,
    pub runtime: spine2d::LoadLimits,
}
impl Default for LoadLimits {
    fn default() -> Self {
        Self {
            max_json_bytes: 32 << 20,
            max_binary_bytes: 32 << 20,
            max_atlas_bytes: 4 << 20,
            max_attachments: 65536,
            runtime: Default::default(),
        }
    }
}
impl LoadLimits {
    #[cfg(any(feature = "json", feature = "binary"))]
    fn parser(self, bytes: usize) -> spine2d::LoadLimits {
        spine2d::LoadLimits {
            max_input_bytes: self.runtime.max_input_bytes.min(bytes),
            max_attachments_per_skin: self
                .runtime
                .max_attachments_per_skin
                .min(self.max_attachments),
            ..self.runtime
        }
    }

    fn admit(self, data: &SkeletonData, atlas: &Atlas) -> Result<(), spine2d::Error> {
        self.admit_skeleton(data)?;
        self.admit_atlas(atlas)
    }

    fn admit_atlas(self, atlas: &Atlas) -> Result<(), spine2d::Error> {
        let budget = self.runtime;
        let check = |limit, actual, max| {
            if actual > max {
                Err(spine2d::Error::LimitExceeded {
                    limit,
                    actual,
                    max,
                    context: "Spine asset".into(),
                })
            } else {
                Ok(())
            }
        };
        check(
            "max_atlas_pages",
            atlas.pages().len(),
            budget.max_atlas_pages,
        )?;
        check(
            "max_atlas_regions",
            atlas.regions().len(),
            budget.max_atlas_regions,
        )
    }

    fn admit_skeleton(self, data: &SkeletonData) -> Result<(), spine2d::Error> {
        let budget = self.runtime;
        let check = |limit, actual, max| {
            if actual > max {
                Err(spine2d::Error::LimitExceeded {
                    limit,
                    actual,
                    max,
                    context: "Spine asset".into(),
                })
            } else {
                Ok(())
            }
        };
        check("max_bones", data.bones().len(), budget.max_bones)?;
        check("max_slots", data.slots().len(), budget.max_slots)?;
        check("max_skins", data.skins().len(), budget.max_skins)?;
        let mut total = 0usize;
        for skin in data.skins() {
            for (index, entry) in skin.attachments().enumerate() {
                check(
                    "max_attachments_per_skin",
                    index + 1,
                    budget.max_attachments_per_skin,
                )?;
                total = total.saturating_add(1);
                check("max_attachments", total, self.max_attachments)?;
                let (vertices, sequence) = match entry.attachment() {
                    AttachmentData::Region(a) => (None, Some(a.sequence())),
                    AttachmentData::Mesh(a) => (Some(a.vertices()), Some(a.sequence())),
                    AttachmentData::Path(a) => (Some(a.vertices()), None),
                    AttachmentData::Clipping(a) => (Some(a.vertices()), None),
                    AttachmentData::BoundingBox(a) => (Some(a.vertices()), None),
                    AttachmentData::Point(_) => continue,
                };
                if let Some(vertices) = vertices {
                    check(
                        "max_vertices_per_attachment",
                        vertices.vertex_count(),
                        budget.max_vertices_per_attachment,
                    )?;
                }
                if let Some(seq) = sequence.filter(|seq| seq.has_path_suffix()) {
                    check("max_sequence_count", seq.count(), budget.max_sequence_count)?;
                    check(
                        "max_sequence_digits",
                        seq.digits(),
                        budget.max_sequence_digits,
                    )?;
                }
            }
        }
        check(
            "max_animations",
            data.animations().len(),
            budget.max_animations,
        )?;
        for animation in data.animations() {
            check(
                "max_timelines_per_animation",
                animation.timelines().len(),
                budget.max_timelines_per_animation,
            )?;
            for timeline in animation.timelines() {
                check(
                    "max_frames_per_timeline",
                    frame_count(timeline),
                    budget.max_frames_per_timeline,
                )?;
            }
        }
        Ok(())
    }
}

// spine2d exposes frame storage on each concrete timeline.
fn frame_count(timeline: &spine2d::Timeline) -> usize {
    use spine2d::{
        BoneTimeline as Bone, PathConstraintTimeline as Path, PhysicsConstraintTimeline as Physics,
        Timeline as T,
    };
    match timeline {
        T::Event(t) => t.frame_count(),
        T::SlotAttachment(t) => t.frames.len(),
        T::Deform(t) => t.frames.len(),
        T::Sequence(t) => t.frames.len(),
        T::Bone(Bone::Rotate(t)) => t.frames.len(),
        T::Bone(Bone::Translate(t)) => t.frames.len(),
        T::Bone(Bone::TranslateX(t)) => t.frames.len(),
        T::Bone(Bone::TranslateY(t)) => t.frames.len(),
        T::Bone(Bone::Scale(t)) => t.frames.len(),
        T::Bone(Bone::ScaleX(t)) => t.frames.len(),
        T::Bone(Bone::ScaleY(t)) => t.frames.len(),
        T::Bone(Bone::Shear(t)) => t.frames.len(),
        T::Bone(Bone::ShearX(t)) => t.frames.len(),
        T::Bone(Bone::ShearY(t)) => t.frames.len(),
        T::Bone(Bone::Inherit(t)) => t.frames.len(),
        T::SlotColor(t) => t.frames.len(),
        T::SlotRgb(t) => t.frames.len(),
        T::SlotAlpha(t) => t.frames.len(),
        T::SlotRgba2(t) => t.frames.len(),
        T::SlotRgb2(t) => t.frames.len(),
        T::IkConstraint(t) => t.frames.len(),
        T::TransformConstraint(t) => t.frames.len(),
        T::PathConstraint(Path::Position(t)) => t.frames.len(),
        T::PathConstraint(Path::Spacing(t)) => t.frames.len(),
        T::PathConstraint(Path::Mix(t)) => t.frames.len(),
        T::PhysicsConstraint(
            Physics::Inertia(t)
            | Physics::Strength(t)
            | Physics::Damping(t)
            | Physics::Mass(t)
            | Physics::Wind(t)
            | Physics::Gravity(t)
            | Physics::Mix(t),
        ) => t.frames.len(),
        T::PhysicsReset(t) => t.frames.len(),
        T::SliderTime(t) | T::SliderMix(t) => t.frames.len(),
        T::DrawOrder(t) => t.frames.len(),
        T::DrawOrderFolder(t) => t.frames.len(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpineAssetError {
    #[error(transparent)]
    Runtime(#[from] spine2d::Error),
    #[error("missing texture for atlas page {index} ({path})")]
    MissingPage { index: usize, path: String },
    #[error("missing nonzero dimensions for atlas page {page}")]
    MissingPageSize { page: usize },
    #[error("NSPN page table does not match the atlas")]
    PageMismatch,
}

#[derive(Debug, thiserror::Error)]
pub enum SpineError {
    #[error(transparent)]
    Runtime(#[from] spine2d::Error),
    #[error("unresolved atlas region or page for {0}")]
    UnresolvedRegion(Arc<str>),
    #[error(transparent)]
    Mesh(#[from] nara_render_data::DynamicMesh2dError),
    #[error("invalid animation delta {0}")]
    InvalidDelta(f32),
    #[error("invalid animation time scale {0}")]
    InvalidTimeScale(f32),
    #[error("invalid animation delay {0}")]
    InvalidDelay(f32),
    #[error("missing DynamicMesh2d for Spine pose publication")]
    MissingMesh,
    #[error(transparent)]
    Image(#[from] AssetError),
}

#[derive(Debug, Clone)]
pub struct SpinePageTextures {
    pub texture: TextureRef,
    /// Image dimensions in pixels, used only when the atlas lacks a valid size.
    pub size: Option<[u32; 2]>,
    /// A matching normal atlas enables lighting for this page.
    /// Sampling clamps to the full page `[0, 0, 1, 1]`. spine2d merges draws
    /// without exposing per-region bounds. Use single-region pages or padded
    /// normal sheets to avoid bleeding across region edges.
    pub normal: Option<AssetSlot<ImageAsset>>,
}
impl SpinePageTextures {
    pub fn new(texture: impl Into<TextureRef>) -> Self {
        Self {
            texture: texture.into(),
            size: None,
            normal: None,
        }
    }
    pub fn with_size(mut self, width: u32, height: u32) -> Self {
        self.size = Some([width, height]);
        self
    }
}
#[derive(Debug, Clone)]
pub struct SpinePage {
    pub textures: SpinePageTextures,
    pub encoding: AlphaEncoding2d,
}

#[derive(Debug, Clone)]
struct PageSource {
    atlas: Arc<Atlas>,
    pages: Arc<[SpinePage]>,
}

/// Immutable shared export. Page names are resolved exactly once at admission.
#[derive(Debug, Clone)]
pub struct SpineAsset {
    data: Arc<SkeletonData>,
    // Parsing the same export twice creates distinct runtime skeleton IDs.
    digest: Option<[u8; 32]>,
    source: Arc<PageSource>,
    pages: Arc<[SpinePage]>,
}
impl SpineAsset {
    #[cfg(feature = "json")]
    pub fn from_json(
        json: &str,
        atlas: &str,
        limits: LoadLimits,
        resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineAssetError> {
        let atlas = Atlas::parse_with_limits(atlas, &limits.parser(limits.max_atlas_bytes))?;
        let data = SkeletonData::from_json_str_with_limits(
            json,
            1.,
            limits.parser(limits.max_json_bytes),
        )?;
        Self::bind_with_digest(
            data,
            Some(nara_asset::source::content_digest(json.as_bytes())),
            Arc::new(atlas),
            limits,
            resolve,
        )
    }
    #[cfg(feature = "binary")]
    pub fn from_binary(
        bytes: &[u8],
        atlas: &str,
        limits: LoadLimits,
        resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineAssetError> {
        let atlas = Atlas::parse_with_limits(atlas, &limits.parser(limits.max_atlas_bytes))?;
        Self::bind_with_digest(
            Self::decode_skel(bytes, limits)?,
            Some(nara_asset::source::content_digest(bytes)),
            Arc::new(atlas),
            limits,
            resolve,
        )
    }

    /// Decode a binary export and verify page metadata before resolving images.
    #[cfg(feature = "binary")]
    pub fn from_cooked(
        cooked: &nara_asset::CookedSpine2d,
        limits: LoadLimits,
        mut resolve_page: impl FnMut(&nara_asset::CookedSpinePage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineAssetError> {
        let atlas =
            Atlas::parse_with_limits(&cooked.atlas_text, &limits.parser(limits.max_atlas_bytes))?;
        if atlas.pages().len() != cooked.pages.len()
            || atlas
                .pages()
                .iter()
                .zip(&cooked.pages)
                .any(|(page, binding)| {
                    page.pma != binding.pma
                        || binding.width == 0
                        || binding.height == 0
                        || (page.width != 0 && page.width != binding.width)
                        || (page.height != 0 && page.height != binding.height)
                })
        {
            return Err(SpineAssetError::PageMismatch);
        }
        Self::bind_with_digest(
            Self::decode_skel(&cooked.skel_bytes, limits)?,
            Some(nara_asset::source::content_digest(&cooked.skel_bytes)),
            Arc::new(atlas),
            limits,
            |page| {
                let binding = cooked.pages.get(page.index)?;
                Some(resolve_page(binding)?.with_size(binding.width, binding.height))
            },
        )
    }

    /// Validate a binary authoring source under the same limits as runtime loading.
    #[cfg(feature = "binary")]
    pub fn parse_skel(
        bytes: &[u8],
        limits: LoadLimits,
    ) -> Result<Arc<SkeletonData>, SpineAssetError> {
        let data = Self::decode_skel(bytes, limits)?;
        limits.admit_skeleton(&data)?;
        let digest = nara_asset::source::content_digest(bytes);
        parsed_exports().insert(data.id(), (Arc::downgrade(&data), digest));
        Ok(data)
    }

    #[cfg(feature = "binary")]
    fn decode_skel(bytes: &[u8], limits: LoadLimits) -> Result<Arc<SkeletonData>, SpineAssetError> {
        Ok(SkeletonData::from_skel_bytes_with_limits(
            bytes,
            1.,
            limits.parser(limits.max_binary_bytes),
        )?)
    }

    /// Cooks a Spine 4.3 JSON export into compact or metadata-preserving `.skel`
    /// binary bytes and verifies that the encoded output reloads cleanly under
    /// `limits`.
    #[cfg(all(feature = "json", feature = "binary"))]
    pub fn cook_json_to_skel(
        json: &str,
        limits: LoadLimits,
        options: spine2d::SkelEncodeOptions,
    ) -> Result<Vec<u8>, SpineAssetError> {
        let data = SkeletonData::from_json_str_with_limits(
            json,
            1.,
            limits.parser(limits.max_json_bytes),
        )?;
        limits.admit_skeleton(&data)?;
        let bytes = data.to_skel_bytes_with_options(options)?;
        let reloaded = SkeletonData::from_skel_bytes_with_limits(
            &bytes,
            options.scale,
            limits.parser(limits.max_binary_bytes),
        )?;
        limits.admit_skeleton(&reloaded)?;
        Ok(bytes)
    }

    /// Encodes this asset's shared skeleton data into Spine 4.3 `.skel` binary bytes.
    #[cfg(feature = "binary")]
    pub fn to_skel_bytes(
        &self,
        options: spine2d::SkelEncodeOptions,
    ) -> Result<Vec<u8>, SpineAssetError> {
        Ok(self.data.to_skel_bytes_with_options(options)?)
    }

    /// Also available without parsers for hosts supplying already decoded exports.
    pub fn bind(
        data: Arc<SkeletonData>,
        atlas: Arc<Atlas>,
        limits: LoadLimits,
        resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineAssetError> {
        #[cfg(feature = "binary")]
        let digest = parsed_exports()
            .get(&data.id())
            .filter(|(weak, _)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(&data)))
            .map(|(_, digest)| *digest);
        #[cfg(not(feature = "binary"))]
        let digest = None;
        Self::bind_with_digest(data, digest, atlas, limits, resolve)
    }

    fn bind_with_digest(
        data: Arc<SkeletonData>,
        digest: Option<[u8; 32]>,
        mut atlas: Arc<Atlas>,
        limits: LoadLimits,
        mut resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineAssetError> {
        limits.admit(&data, &atlas)?;
        let mut pages = Vec::with_capacity(atlas.pages().len());
        for index in 0..atlas.pages().len() {
            let page = &atlas.pages()[index];
            let encoding = if page.pma {
                AlphaEncoding2d::Premultiplied
            } else {
                AlphaEncoding2d::Straight
            };
            let textures = resolve(page).ok_or_else(|| SpineAssetError::MissingPage {
                index: page.index,
                path: page.texture_path.clone(),
            })?;
            if page.width == 0 || page.height == 0 {
                let [width, height] = textures
                    .size
                    .filter(|size| !size.contains(&0))
                    .ok_or(SpineAssetError::MissingPageSize { page: index })?;
                Arc::make_mut(&mut atlas).set_page_size(index, width, height)?;
            }
            pages.push(SpinePage { textures, encoding });
        }
        let pages: Arc<[SpinePage]> = pages.into();
        Ok(Self {
            data,
            digest,
            source: Arc::new(PageSource {
                atlas,
                pages: pages.clone(),
            }),
            pages,
        })
    }

    pub(crate) fn same_export(&self, other: &Self) -> bool {
        self.data.id() == other.data.id() || (self.digest.is_some() && self.digest == other.digest)
    }

    pub(crate) fn rebind_pages(&mut self, other: Self) {
        // Preserve the exact data used by the live skeleton and its track entries.
        self.digest = self.digest.or(other.digest);
        self.source = other.source;
        self.pages = other.pages;
    }

    pub(crate) fn page_source(&self) -> usize {
        Arc::as_ptr(&self.source) as usize
    }
    pub(crate) fn same_pages(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.pages, &other.pages)
    }
    pub(crate) fn page_products(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.source
            .pages
            .iter()
            .flat_map(|page| {
                [
                    page.textures.texture.product_ref(),
                    page.textures
                        .normal
                        .as_ref()
                        .and_then(AssetSlot::product_ref),
                ]
            })
            .flatten()
    }
    pub(crate) fn bind_images(
        &self,
        mut resolve: impl FnMut(AssetProductRef) -> Result<Handle<ImageAsset>, AssetError>,
    ) -> Result<Self, SpineError> {
        // Keep the shared loader result independent of any world's slot identities.
        // Clone the page table only if a product needs a world-local handle.
        let mut bound = Self {
            pages: self.source.pages.clone(),
            ..self.clone()
        };
        for (index, page) in self.source.pages.iter().enumerate() {
            if let Some(product) = page.textures.texture.product_ref() {
                Arc::make_mut(&mut bound.pages)[index].textures.texture =
                    TextureRef::handle(resolve(product)?);
            }
            if let Some(product) = page
                .textures
                .normal
                .as_ref()
                .and_then(AssetSlot::product_ref)
            {
                Arc::make_mut(&mut bound.pages)[index].textures.normal =
                    Some(AssetSlot::handle(resolve(product)?));
            }
        }
        Ok(bound)
    }

    pub fn data(&self) -> &Arc<SkeletonData> {
        &self.data
    }
    pub fn atlas(&self) -> &Atlas {
        &self.source.atlas
    }
    pub fn page(&self, atlas: AtlasId, index: usize) -> Option<&SpinePage> {
        if self.atlas().id() != atlas {
            return None;
        }
        self.pages.get(index)
    }
}
