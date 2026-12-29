use nara_asset::{AssetSlot, TextureRef, image::ImageAsset};
use nara_render_data::AlphaEncoding2d;
use spine2d::{Atlas, AtlasId, AtlasPage, SkeletonData};
use std::sync::Arc;

/// Independent file caps plus the parser's decoded memory, bone, slot, page,
/// sequence, vertex and timeline budgets. The tighter input cap wins.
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
}

#[derive(Debug, thiserror::Error)]
pub enum SpineError {
    #[error(transparent)]
    Runtime(#[from] spine2d::Error),
    #[error("missing texture for atlas page {index} ({path})")]
    MissingPage { index: usize, path: String },
    #[error("unresolved atlas region or page for {0}")]
    UnresolvedRegion(Arc<str>),
    #[error(transparent)]
    Mesh(#[from] nara_render_data::DynamicMesh2dError),
    #[error("invalid animation delta {0}")]
    InvalidDelta(f32),
}

#[derive(Debug, Clone)]
pub struct SpinePageTextures {
    pub texture: TextureRef,
    /// A matching normal atlas enables lighting for this page.
    pub normal: Option<AssetSlot<ImageAsset>>,
}
impl SpinePageTextures {
    pub fn new(texture: impl Into<TextureRef>) -> Self {
        Self {
            texture: texture.into(),
            normal: None,
        }
    }
}
#[derive(Debug)]
pub struct SpinePage {
    pub textures: SpinePageTextures,
    pub encoding: AlphaEncoding2d,
}

#[derive(Debug)]
struct AssetData {
    data: Arc<SkeletonData>,
    atlas: Arc<Atlas>,
    pages: Vec<SpinePage>,
}

/// Immutable shared export. Page names are resolved exactly once at admission.
#[derive(Debug, Clone)]
pub struct SpineAsset(Arc<AssetData>);
impl SpineAsset {
    #[cfg(feature = "json")]
    pub fn from_json(
        json: &str,
        atlas: &str,
        limits: LoadLimits,
        resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineError> {
        let atlas = Atlas::parse_with_limits(atlas, &limits.parser(limits.max_atlas_bytes))?;
        let data = SkeletonData::from_json_str_with_limits(
            json,
            1.,
            limits.parser(limits.max_json_bytes),
        )?;
        Self::bind(data, Arc::new(atlas), limits, resolve)
    }
    #[cfg(feature = "binary")]
    pub fn from_binary(
        bytes: &[u8],
        atlas: &str,
        limits: LoadLimits,
        resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineError> {
        let atlas = Atlas::parse_with_limits(atlas, &limits.parser(limits.max_atlas_bytes))?;
        let data = SkeletonData::from_skel_bytes_with_limits(
            bytes,
            1.,
            limits.parser(limits.max_binary_bytes),
        )?;
        Self::bind(data, Arc::new(atlas), limits, resolve)
    }

    /// Also available without parsers for hosts supplying already decoded exports.
    pub fn bind(
        data: Arc<SkeletonData>,
        atlas: Arc<Atlas>,
        limits: LoadLimits,
        mut resolve: impl FnMut(&AtlasPage) -> Option<SpinePageTextures>,
    ) -> Result<Self, SpineError> {
        let budget = limits.parser(limits.max_atlas_bytes);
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
        check(
            "max_atlas_pages",
            atlas.pages().len(),
            budget.max_atlas_pages,
        )?;
        check(
            "max_atlas_regions",
            atlas.regions().len(),
            budget.max_atlas_regions,
        )?;
        check("max_skins", data.skins().len(), budget.max_skins)?;
        let mut total = 0usize;
        for skin in data.skins() {
            let count = skin.attachments().count();
            check(
                "max_attachments_per_skin",
                count,
                budget.max_attachments_per_skin,
            )?;
            total = total.saturating_add(count);
            check("max_attachments", total, limits.max_attachments)?;
        }
        let mut pages = Vec::with_capacity(atlas.pages().len());
        for page in atlas.pages() {
            let textures = resolve(page).ok_or_else(|| SpineError::MissingPage {
                index: page.index,
                path: page.texture_path.clone(),
            })?;
            pages.push(SpinePage {
                textures,
                encoding: if page.pma {
                    AlphaEncoding2d::Premultiplied
                } else {
                    AlphaEncoding2d::Straight
                },
            });
        }
        Ok(Self(Arc::new(AssetData { data, atlas, pages })))
    }
    pub fn data(&self) -> &Arc<SkeletonData> {
        &self.0.data
    }
    pub fn atlas(&self) -> &Atlas {
        &self.0.atlas
    }
    pub fn page(&self, atlas: AtlasId, index: usize) -> Option<&SpinePage> {
        if self.atlas().id() != atlas {
            return None;
        }
        self.0.pages.get(index)
    }
}
