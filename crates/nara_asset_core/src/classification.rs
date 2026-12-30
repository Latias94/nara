//! Canonical importer IDs and source filename rules.

use crate::{AssetSourcePath, NpakEntryKind, NpakEntryKind::*};

/// Maximum size of a direct flipbook source read.
pub const MAX_SPRITE_ANIMATION_SOURCE_BYTES: usize = 32 * 1024 * 1024;

/// Maximum size of a direct `.animgraph.ron` source read.
pub const MAX_ANIMATION_GRAPH_SOURCE_BYTES: usize = 8 * 1024 * 1024;

/// Classification of the longest recognized dot-delimited filename suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuffixClassification<'a> {
    Importer {
        suffix: &'a str,
        importer: &'a str,
        /// The canonical product kind, if any. This does not promise a decoder or importer.
        primary_kind: Option<NpakEntryKind>,
    },
    RequiresExplicitMeta {
        suffix: &'static str,
        reason: &'static str,
    },
    UnsupportedDiscovery {
        suffix: &'static str,
    },
}

impl SuffixClassification<'_> {
    #[must_use]
    pub const fn suffix(&self) -> &str {
        match self {
            Self::Importer { suffix, .. } => suffix,
            Self::RequiresExplicitMeta { suffix, .. } | Self::UnsupportedDiscovery { suffix } => {
                suffix
            }
        }
    }
}

#[derive(Clone, Copy)]
enum PrimaryProduct {
    Direct(NpakEntryKind),
    Imported(NpakEntryKind),
    NoProduct,
}

impl PrimaryProduct {
    const fn kind(self) -> Option<NpakEntryKind> {
        match self {
            Self::Direct(kind) | Self::Imported(kind) => Some(kind),
            Self::NoProduct => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RawPolicy {
    Inherit,
    RequireCooked,
}

enum SuffixRule {
    Importer {
        id: &'static str,
        suffixes: &'static [&'static str],
        product: PrimaryProduct,
        raw_policy: RawPolicy,
    },
    Ambiguous {
        suffix: &'static str,
        reason: &'static str,
    },
    Explicit(&'static [&'static str]),
}

macro_rules! suffix_table {
    (
        importers {
            $($id:ident = $name:literal, $extensions:ident = $suffixes:expr, $product:expr, $policy:ident;)*
        }
        ambiguous { $($suffix:literal => $reason:literal,)* }
        explicit $explicit:expr
    ) => {
        $(
            pub const $id: &str = $name;
            pub const $extensions: &[&str] = $suffixes;
        )*

        static RULES: &[SuffixRule] = &[
            $(SuffixRule::Importer {
                id: $id,
                suffixes: $extensions,
                product: $product,
                raw_policy: RawPolicy::$policy,
            },)*
            $(SuffixRule::Ambiguous { suffix: $suffix, reason: $reason },)*
            SuffixRule::Explicit($explicit),
        ];
    };
}

use PrimaryProduct::{Direct, Imported, NoProduct};

suffix_table! {
    importers {
        IMAGE_IMPORTER = "nara.image", IMAGE_EXTENSIONS = &["png", "jpg", "jpeg", "webp"], Direct(Image), RequireCooked;
        HDR_IMAGE_IMPORTER = "nara.hdr-image", HDR_IMAGE_EXTENSIONS = &["hdr", "exr"], Direct(Image), RequireCooked;
        AUDIO_IMPORTER = "nara.audio", AUDIO_EXTENSIONS = &["ogg", "opus", "wav"], Direct(Audio), Inherit;
        AUDIO_MIX_IMPORTER = "nara.audio-mix", AUDIO_MIX_EXTENSIONS = &["audiomix.ron"], Imported(AudioMix), RequireCooked;
        FONT_IMPORTER = "nara.font", FONT_EXTENSIONS = &["ttf", "otf", "ttc"], Direct(Font), Inherit;
        SCENE_IMPORTER = "nara.scene", SCENE_EXTENSIONS = &["scene.ron"], Direct(Scene), RequireCooked;
        BAKED_SCENE_IMPORTER = "nara.baked-scene", BAKED_SCENE_EXTENSIONS = &["nscn"], Imported(Scene), RequireCooked;
        PREFAB_IMPORTER = "nara.prefab", PREFAB_EXTENSIONS = &["prefab.ron"], Direct(Prefab), RequireCooked;
        MODEL_IMPORTER = "nara.baozi", MODEL_EXTENSIONS = &["glb", "gltf", "vrm", "obj", "ply", "stl"], Imported(Model), Inherit;
        MATERIAL_2D_IMPORTER = "nara.material-2d", MATERIAL_2D_EXTENSIONS = &["mat2d.ron"], Direct(Material2d), RequireCooked;
        MATERIAL_3D_IMPORTER = "nara.material-3d", MATERIAL_3D_EXTENSIONS = &["mat3d.ron"], Imported(NpakEntryKind::Material3d), RequireCooked;
        TILESET_IMPORTER = "nara.tileset", TILESET_EXTENSIONS = &["tileset.ron"], Direct(TileSet), RequireCooked;
        SPINE_IMPORTER = "nara.spine2d", SPINE_EXTENSIONS = &["spine.json", "skel"], Imported(Spine2d), RequireCooked;
        SPINE_ATLAS_IMPORTER = "nara.spine2d-atlas", SPINE_ATLAS_EXTENSIONS = &["atlas"], NoProduct, RequireCooked;
        ASEPRITE_IMPORTER = "nara.aseprite", ASEPRITE_EXTENSIONS = &["ase", "aseprite", "aseprite.json"], Imported(SpriteAnimation), RequireCooked;
        TILED_IMPORTER = "nara.tiled", TILED_EXTENSIONS = &["tmx", "tmj", "tiled.json"], Imported(TileSet), RequireCooked;
        TILED_TILESET_IMPORTER = "nara.tiled-tileset", TILED_TILESET_EXTENSIONS = &["tsx"], NoProduct, RequireCooked;
        LDTK_LEVEL_IMPORTER = "nara.ldtk-level", LDTK_LEVEL_EXTENSIONS = &["ldtkl"], NoProduct, RequireCooked;
        LDTK_IMPORTER = "nara.ldtk", LDTK_EXTENSIONS = &["ldtk", "ldtk.json"], Imported(TileSet), RequireCooked;
        MESH_2D_IMPORTER = "nara.mesh2d", MESH_2D_EXTENSIONS = &["mesh2d.ron"], Imported(Mesh2d), RequireCooked;
        SPRITE_ANIMATION_IMPORTER = "nara.sprite-animation", SPRITE_ANIMATION_EXTENSIONS = &["flipbook.ron"], Direct(SpriteAnimation), RequireCooked;
        PROPERTY_ANIMATION_IMPORTER = "nara.property-animation", PROPERTY_ANIMATION_EXTENSIONS = &["anim.ron"], Direct(PropertyAnimation), RequireCooked;
        ANIMATION_GRAPH_IMPORTER = "nara.animation-graph", ANIMATION_GRAPH_EXTENSIONS = &["animgraph.ron"], Direct(AnimationGraph), RequireCooked;
        TIMELINE_IMPORTER = "nara.timeline", TIMELINE_EXTENSIONS = &["timeline.ron"], Imported(Timeline), RequireCooked;
        LOCALIZATION_IMPORTER = "nara.localization", LOCALIZATION_EXTENSIONS = &["loc.ron"], Imported(LocalizationCatalog), RequireCooked;
        DATA_TABLE_IMPORTER = "nara.data-table", DATA_TABLE_EXTENSIONS = &["table.ron"], Imported(DataTable), RequireCooked;
        DIALOGUE_IMPORTER = "nara.dialogue", DIALOGUE_EXTENSIONS = &["dialogue.ron"], Imported(Dialogue), RequireCooked;
        VIDEO_IMPORTER = "nara.video", VIDEO_EXTENSIONS = &["webm"], Imported(Video), RequireCooked;
        GAMEPLAY_IMPORTER = "nara.gameplay", GAMEPLAY_EXTENSIONS = &["gameplay.ron"], Imported(Gameplay), RequireCooked;
        AI_IMPORTER = "nara.ai", AI_EXTENSIONS = &["ai.ron"], Imported(AiBundle), RequireCooked;
        QUEST_IMPORTER = "nara.quest", QUEST_EXTENSIONS = &["quest.ron"], Imported(Quest), RequireCooked;
        NAV_MESH_2D_IMPORTER = "nara.nav-mesh-2d", NAV_MESH_2D_EXTENSIONS = &["nav2d.ron"], Imported(NavMesh2d), RequireCooked;
        NAV_MESH_3D_IMPORTER = "nara.nav-mesh-3d", NAV_MESH_3D_EXTENSIONS = &["nav3d.ron"], Imported(NavMesh3d), RequireCooked;
        HEIGHTFIELD_IMPORTER = "nara.heightfield", HEIGHTFIELD_EXTENSIONS = &["heightfield.ron"], Imported(Heightfield), RequireCooked;
        SHADER_2D_IMPORTER = "nara.shader-2d", SHADER_2D_EXTENSIONS = &["2d.wesl", "2d.wgsl"], Imported(Shader2d), Inherit;
        SHADER_GRAPH_IMPORTER = "nara.shader-graph", SHADER_GRAPH_EXTENSIONS = &["shadergraph.ron"], Imported(Shader3d), RequireCooked;
        VFX_GRAPH_IMPORTER = "nara.vfx-graph", VFX_GRAPH_EXTENSIONS = &["vfxgraph.ron"], Imported(VfxEffect3d), RequireCooked;
        SHADER_3D_IMPORTER = "nara.shader-3d", SHADER_3D_EXTENSIONS = &["3d.wesl", "3d.wgsl"], Imported(Shader3d), Inherit;
        POST_PROCESS_SHADER_IMPORTER = "nara.post-process-shader", POST_PROCESS_SHADER_EXTENSIONS = &["post.wesl", "post.wgsl"], Imported(PostProcessShader), Inherit;
        COMPUTE_SHADER_IMPORTER = "nara.compute-shader", COMPUTE_SHADER_EXTENSIONS = &["compute.wesl", "compute.wgsl"], Imported(ComputeShader), Inherit;
        SHADER_LIB_IMPORTER = "nara.shader-lib", SHADER_LIB_EXTENSIONS = &["wesl", "wgsl"], NoProduct, RequireCooked;
        FRET_DOCUMENT_IMPORTER = "nara.fret", FRET_DOCUMENT_EXTENSIONS = &["fret"], Imported(FretBundle), RequireCooked;
        FRET_ATLAS_IMPORTER = "nara.fret-atlas", FRET_ATLAS_EXTENSIONS = &["atlas.json"], Imported(FretAtlas), RequireCooked;
        FRET_SHADER_IMPORTER = "nara.fret-shader", FRET_SHADER_EXTENSIONS = &["ui.wesl", "ui.wgsl"], Imported(FretShader), Inherit;
        RAW_IMPORTER = "nara.raw", RAW_EXTENSIONS = &[], Direct(Raw), Inherit;
    }
    ambiguous {
        "po" => "PO catalogs require an explicit import policy",
        "csv" => "CSV files can contain data tables, localization catalogs, or raw data",
    }
    explicit &["ron", "meta", "ktx2", "mp3", "flac", "fbx", "blend", "psd"]
}

/// Returns the most specific built-in authoring rule, ignoring ASCII case.
/// Unmatched paths have no rule and can use the raw importer.
#[must_use]
pub fn classify_authoring_suffix(path: &AssetSourcePath) -> Option<SuffixClassification<'static>> {
    classify_authoring_filename(path.as_str())
}

/// Applies the same suffix table to a filename or slash-separated path.
#[must_use]
pub fn classify_authoring_filename(filename: &str) -> Option<SuffixClassification<'static>> {
    dot_suffixes(filename).find_map(|candidate| {
        RULES.iter().find_map(|rule| match rule {
            SuffixRule::Importer {
                id,
                suffixes,
                product,
                ..
            } => Some(SuffixClassification::Importer {
                suffix: matching_suffix(suffixes, candidate)?,
                importer: id,
                primary_kind: product.kind(),
            }),
            SuffixRule::Ambiguous { suffix, reason } if suffix.eq_ignore_ascii_case(candidate) => {
                Some(SuffixClassification::RequiresExplicitMeta { suffix, reason })
            }
            SuffixRule::Explicit(suffixes) => Some(SuffixClassification::UnsupportedDiscovery {
                suffix: matching_suffix(suffixes, candidate)?,
            }),
            _ => None,
        })
    })
}

/// Returns the primary kind exposed by direct source reads without an importer.
/// Import-only assets get their runtime kind from the actual imported product.
#[must_use]
pub fn builtin_importer_primary_kind(importer: &str) -> Option<NpakEntryKind> {
    RULES.iter().find_map(|rule| match rule {
        SuffixRule::Importer {
            id,
            product: Direct(kind),
            ..
        } if *id == importer => Some(*kind),
        _ => None,
    })
}

/// Resolves direct reads when a single importer accepts both runtime and authoring formats.
#[must_use]
pub fn direct_source_kind(importer: &str, path: &AssetSourcePath) -> Option<NpakEntryKind> {
    if importer == SHADER_2D_IMPORTER
        && matches!(
            classify_authoring_suffix(path),
            Some(SuffixClassification::Importer {
                suffix: "2d.wgsl",
                ..
            })
        )
    {
        return Some(Shader2d);
    }
    builtin_importer_primary_kind(importer)
}

/// Returns the primary kind declared by a built-in authoring importer, including cook-only products.
#[must_use]
pub fn authoring_importer_primary_kind(importer: &str) -> Option<NpakEntryKind> {
    RULES.iter().find_map(|rule| match rule {
        SuffixRule::Importer { id, product, .. } if *id == importer => product.kind(),
        _ => None,
    })
}

/// Tests whether Cook must reject the raw importer for this path.
/// A guarded suffix also protects compound suffixes ending in it.
#[must_use]
pub fn requires_cooked_importer(path: &AssetSourcePath) -> bool {
    dot_suffixes(path.as_str()).any(|candidate| {
        candidate.eq_ignore_ascii_case("meta")
            || RULES.iter().any(|rule| {
                let SuffixRule::Importer {
                    suffixes,
                    raw_policy: RawPolicy::RequireCooked,
                    ..
                } = rule
                else {
                    return false;
                };
                matching_suffix(suffixes, candidate).is_some()
            })
    })
}

fn matching_suffix(suffixes: &[&'static str], candidate: &str) -> Option<&'static str> {
    suffixes
        .iter()
        .copied()
        .find(|suffix| suffix.eq_ignore_ascii_case(candidate))
}

pub fn dot_suffixes(path: &str) -> impl Iterator<Item = &str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.match_indices('.').map(|(index, _)| &name[index + 1..])
}
