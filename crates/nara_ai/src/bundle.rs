use crate::portable::required;
use crate::*;
use krisix::{prelude::*, wire_codec::*};
use nara_asset::{AssetLoadContext, AssetLoader};
use nara_asset_core::NpakEntryKind;
use std::sync::Arc;

pub const AI_BUNDLE_KIND: NpakEntryKind = NpakEntryKind::AiBundle;
#[derive(Clone, Debug)]
pub struct AiBundleAsset {
    pub brain: Arc<CompiledBrain<'static>>,
    #[cfg(feature = "htn")]
    pub domain: Option<Arc<krisix_htn::prelude::CompiledDomain<'static>>>,
    #[cfg(feature = "crowd")]
    pub crowd: Option<Arc<krisix_crowd::prelude::CompiledCrowdConfig<'static>>>,
    #[cfg(feature = "spatial")]
    pub grid: Option<krisix_spatial::prelude::GridConfig>,
}
#[derive(Clone, Debug, Default)]
pub struct AiBundleLoader {
    pub limits: WireLimits,
    /// Local page budget. Zero chooses one live pair plus one retained pair.
    #[cfg(feature = "spatial")]
    pub tile_pool_pages: usize,
}
impl AiBundleLoader {
    pub fn decode(&self, bytes: &[u8]) -> Result<AiBundleAsset, AiError> {
        let _fp = DeterministicFpGuard::enter();
        let view = EnvelopeView::parse_with_support(bytes, &self.limits, |kind, v| match kind {
            SectionKind::CORE => v == CORE_SCHEMA_VERSION,
            #[cfg(feature = "spatial")]
            SectionKind::SPATIAL_GRID => v == krisix_spatial::wire_section::SPATIAL_SCHEMA_VERSION,
            #[cfg(feature = "htn")]
            SectionKind::HTN_DOMAIN => v == krisix_htn::wire_section::HTN_SCHEMA_VERSION,
            #[cfg(feature = "crowd")]
            SectionKind::CROWD_CONFIG => v == krisix_crowd::prelude::CROWD_SCHEMA_VERSION,
            _ => false,
        })?;
        if view.header().magic != KRISIXBN_MAGIC {
            return Err(WireError::InvalidMagic.into());
        }
        if view.section(SectionKind::DEBUG_SYMBOLS).is_some() {
            return Err(AiError::DebugSymbols);
        }
        let brain = Arc::new(decode_brain_payload_owned(required(
            &view,
            SectionKind::CORE,
        )?)?);
        #[cfg(feature = "htn")]
        let domain = view
            .section(SectionKind::HTN_DOMAIN)
            .map(krisix_htn::wire_section::decode_domain_payload_owned)
            .transpose()?
            .map(Arc::new);
        #[cfg(feature = "htn")]
        if let Some(d) = &domain {
            planning::validate(&brain, d)?;
        }
        #[cfg(feature = "spatial")]
        let grid = view
            .section(SectionKind::SPATIAL_GRID)
            .map(|data| {
                use krisix_spatial::{FieldLayoutSkew, wire_section::decode_grid_config};
                let mut cfg = decode_grid_config(
                    data,
                    FieldLayoutSkew(0),
                    if self.tile_pool_pages == 0 {
                        u32::MAX as usize - 1
                    } else {
                        self.tile_pool_pages
                    },
                )?;
                if self.tile_pool_pages == 0 {
                    cfg.tile_pool_pages = cfg
                        .min_tile_pool_pages()?
                        .checked_mul(2)
                        .ok_or(WireError::Overflow)?;
                }
                cfg.requirements()?;
                Ok::<_, AiError>(cfg)
            })
            .transpose()?;
        Ok(AiBundleAsset {
            brain,
            #[cfg(feature = "htn")]
            domain,
            #[cfg(feature = "spatial")]
            grid,
            #[cfg(feature = "crowd")]
            crowd: view
                .section(SectionKind::CROWD_CONFIG)
                .map(krisix_crowd::prelude::decode_crowd_config_owned)
                .transpose()?
                .map(Arc::new),
        })
    }
}
impl AssetLoader for AiBundleLoader {
    type Asset = AiBundleAsset;
    type Error = AiError;
    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(AI_BUNDLE_KIND)
    }
    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, AiError> {
        self.decode(bytes)
    }
}
