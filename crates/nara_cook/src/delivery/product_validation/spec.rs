//! One exhaustive dispatch point for direct, cached and external products. Importer
//! IDs and wire ceilings come from asset core, including for host overrides.
use super::{Decoded, References, handlers};
use nara_asset::{AssetProductRef, NpakEntryKind, cooked::MAX_NPAK_ENTRY_BYTES};

pub(super) struct Input<'a, 'd> {
    pub bytes: &'a [u8],
    pub reference: AssetProductRef,
    pub dependencies: &'d [AssetProductRef],
    pub kind: NpakEntryKind,
}

type Handler = for<'a> fn(Input<'a, '_>, &mut References) -> Result<Decoded<'a>, String>;

#[derive(Clone, Copy)]
pub(in crate::delivery) enum Compression {
    BySize,
    Always,
    Image,
    Audio,
    Stream,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::delivery) enum Inspection {
    Decode,
    MaterialProof,
    Declared,
    PoseClips,
    // A verified stock adapter can be skipped before reading its source.
    CopyLeaf,
    EncodedLeaf,
}

impl Inspection {
    pub(in crate::delivery) fn can_skip_decode(self) -> bool {
        match self {
            Self::Decode | Self::MaterialProof => false,
            Self::Declared | Self::PoseClips | Self::CopyLeaf | Self::EncodedLeaf => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::delivery) enum LinkPolicy {
    Additive,
    Deferred,
    Video,
    AudioMix,
}

pub(in crate::delivery) struct AssetKindSpec {
    pub kind: NpakEntryKind,
    pub byte_limit: usize,
    pub inspection: Inspection,
    pub compression: Compression,
    pub links: LinkPolicy,
    pub(super) handler: Result<Handler, &'static str>,
}

impl AssetKindSpec {
    pub(in crate::delivery) fn check_size(&self, len: usize) -> Result<(), String> {
        let limit = self.byte_limit;
        if len > limit {
            return Err(format!("{} product exceeds {limit} bytes", self.kind));
        }
        Ok(())
    }
}

// Compile a handler only when its codec is present. Disabled entries still carry
// their metadata inspection policy and the precise feature diagnostic.
macro_rules! gated {
    ($feature:literal, $handler:ident, $reason:literal) => {{
        #[cfg(feature = $feature)]
        {
            Ok(handlers::$handler as Handler)
        }
        #[cfg(not(feature = $feature))]
        {
            Err($reason)
        }
    }};
}

pub(in crate::delivery) fn spec(kind: NpakEntryKind) -> AssetKindSpec {
    use NpakEntryKind as Kind;
    use handlers as h;
    let entry = |handler| AssetKindSpec {
        kind,
        handler,
        byte_limit: kind
            .default_max_product_bytes()
            .unwrap_or(MAX_NPAK_ENTRY_BYTES)
            .min(MAX_NPAK_ENTRY_BYTES),
        compression: Compression::BySize,
        links: LinkPolicy::Additive,
        inspection: Inspection::Decode,
    };
    match kind {
        Kind::Scene => entry(Ok(h::scene)),
        Kind::Prefab => entry(Ok(h::prefab)),
        Kind::Image => AssetKindSpec {
            inspection: Inspection::EncodedLeaf,
            compression: Compression::Image,
            ..entry(Ok(h::image))
        },
        Kind::Shader2d => AssetKindSpec {
            inspection: Inspection::MaterialProof,
            ..entry(gated!(
                "2d",
                shader2d,
                "sprite shader products require the 2d Cook feature"
            ))
        },
        Kind::Material2d => AssetKindSpec {
            inspection: Inspection::MaterialProof,
            ..entry(Ok(h::material2d))
        },
        Kind::Raw => AssetKindSpec {
            inspection: Inspection::CopyLeaf,
            ..entry(Ok(h::raw))
        },
        Kind::Audio => AssetKindSpec {
            inspection: Inspection::EncodedLeaf,
            compression: Compression::Audio,
            ..entry(Ok(h::audio))
        },
        Kind::Font => AssetKindSpec {
            byte_limit: nara_asset_formats::font::MAX_FONT_CONTAINER_BYTES,
            inspection: Inspection::CopyLeaf,
            compression: Compression::Always,
            ..entry(Ok(h::font))
        },
        Kind::TileSet => entry(Ok(h::tile_set)),
        Kind::SpriteAnimation => entry(Ok(h::sprite_animation)),
        Kind::PropertyAnimation => entry(Ok(h::property_animation)),
        Kind::Mesh => AssetKindSpec {
            inspection: Inspection::Declared,
            ..entry(Ok(h::mesh))
        },
        Kind::Skeleton => AssetKindSpec {
            inspection: Inspection::Declared,
            ..entry(Ok(h::skeleton))
        },
        Kind::Material3d => AssetKindSpec {
            inspection: Inspection::MaterialProof,
            ..entry(Ok(h::material3d))
        },
        Kind::Model => entry(Ok(h::model)),
        Kind::PostProcessShader => entry(Ok(h::post_process_shader)),
        Kind::ComputeShader => entry(Ok(h::compute_shader)),
        Kind::FretBundle => AssetKindSpec {
            byte_limit: nara_asset::fret::MAX_FRET_PRODUCT_BYTES,
            ..entry(Ok(h::fret_bundle))
        },
        Kind::FretAtlas => AssetKindSpec {
            byte_limit: nara_asset::fret::MAX_FRET_PRODUCT_BYTES,
            ..entry(Ok(h::fret_atlas))
        },
        Kind::FretShader => entry(Ok(h::fret_shader)),
        Kind::NavMesh3d => entry(gated!(
            "3d",
            nav_mesh3d,
            "3D navigation requires the `3d` Cook feature"
        )),
        Kind::AnimationGraph => entry(Ok(h::animation_graph)),
        Kind::Shader3d => AssetKindSpec {
            inspection: Inspection::MaterialProof,
            ..entry(gated!(
                "3d",
                shader3d,
                "3D shader products require the 3d Cook feature"
            ))
        },
        Kind::LocalizationCatalog => AssetKindSpec {
            byte_limit: nara_content::loc::MAX_LOC_BYTES,
            ..entry(Ok(h::localization_catalog))
        },
        Kind::DataTable => AssetKindSpec {
            byte_limit: nara_content::table::MAX_TABLE_BYTES,
            links: LinkPolicy::Deferred,
            ..entry(Ok(h::data_table))
        },
        Kind::Timeline => AssetKindSpec {
            byte_limit: nara_animation::timeline::MAX_TIMELINE_COOKED_BYTES,
            ..entry(Ok(h::timeline))
        },
        Kind::Mesh2d => entry(Ok(h::mesh2d)),
        Kind::AudioMix => AssetKindSpec {
            byte_limit: nara_audio::MAX_AUDIO_MIX_COOKED_BYTES,
            links: LinkPolicy::AudioMix,
            ..entry(Ok(h::audio_mix))
        },
        Kind::Heightfield => entry(Ok(h::heightfield)),
        Kind::NavMesh2d => entry(gated!(
            "2d",
            nav_mesh2d,
            "2D navigation requires the `2d` Cook feature"
        )),
        Kind::SkeletalClip => AssetKindSpec {
            inspection: Inspection::Declared,
            ..entry(gated!(
                "3d",
                skeletal_clip,
                "skeletal clip products require the 3d Cook feature"
            ))
        },
        Kind::PoseDatabase => AssetKindSpec {
            inspection: Inspection::PoseClips,
            ..entry(gated!(
                "3d",
                pose_database,
                "pose database products require the 3d Cook feature"
            ))
        },
        Kind::CharacterRig => AssetKindSpec {
            byte_limit: nara_asset::model::MAX_CHARACTER_RIG_BYTES,
            inspection: Inspection::Declared,
            ..entry(Ok(h::character_rig))
        },
        Kind::Dialogue => entry(Ok(h::dialogue)),
        Kind::Quest => entry(Ok(h::quest)),
        Kind::VfxEffect3d => AssetKindSpec {
            byte_limit: nara_asset_formats::MAX_VFX_EFFECT_BYTES,
            ..entry(gated!(
                "3d",
                vfx_effect3d,
                "VFX products require the 3d Cook feature"
            ))
        },
        Kind::AiBundle => entry(gated!(
            "ai",
            ai_bundle,
            "AI bundles require the ai Cook feature"
        )),
        Kind::Video => AssetKindSpec {
            compression: Compression::Stream,
            links: LinkPolicy::Video,
            ..entry(Ok(h::video))
        },
        Kind::Gameplay => entry(gated!(
            "gameplay",
            gameplay,
            "Gameplay catalogs require the gameplay Cook feature"
        )),
        Kind::Spine2d => entry(gated!(
            "spine2d",
            spine2d,
            "Spine products require the spine2d Cook feature"
        )),
        Kind::Custom(_) => AssetKindSpec {
            inspection: Inspection::Declared,
            compression: Compression::Always,
            ..entry(Ok(h::custom))
        },
    }
}

#[test]
fn product_ceilings_apply_before_decode_and_after_conversion() {
    use NpakEntryKind::*;
    for (kind, limit) in [
        (Raw, MAX_NPAK_ENTRY_BYTES),
        (Font, nara_asset_formats::font::MAX_FONT_CONTAINER_BYTES),
        (AudioMix, nara_audio::MAX_AUDIO_MIX_COOKED_BYTES),
        (
            Timeline,
            nara_animation::timeline::MAX_TIMELINE_COOKED_BYTES,
        ),
        (
            NpakEntryKind::custom("studio.asset").unwrap(),
            MAX_NPAK_ENTRY_BYTES,
        ),
        (AiBundle, crate::AI_BUNDLE_MAX_BYTES),
        (Gameplay, Gameplay.default_max_product_bytes().unwrap()),
    ] {
        assert_eq!(crate::delivery::product_byte_limit(kind), Some(limit));
        assert!(spec(kind).check_size(limit).is_ok());
        assert!(spec(kind).check_size(limit + 1).is_err());
    }
}
