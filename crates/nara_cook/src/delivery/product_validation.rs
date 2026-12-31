//! Payload validity and embedded references shared by tool responses and cache admission.
//! Graph scope, delivery policy, project budgets and product contracts belong to the callers.
use nara_animation::timeline::TimelineTrack;
use nara_asset::{
    AssetProductRef, NpakEntryKind,
    fret::FretAtlasAsset,
    image::ImageAsset,
    model::{Material3dAsset, MeshAsset, ModelAsset},
    tilemap::TileSetAsset,
};
use nara_audio::{AudioCodec, AudioMixAsset};
#[cfg(feature = "3d")]
use nara_pbr_shader::Shader3dAsset;
use nara_scene::cooked::{CookedPrefab, CookedScene};
use std::collections::BTreeSet;

mod compression;
mod handlers;
pub(super) use compression::resolve_delivery_compression;
mod spec;
pub(super) use spec::{Compression, Inspection, LinkPolicy, spec};

type Link = (AssetProductRef, NpakEntryKind);

#[derive(Default, Debug)]
pub(crate) struct References {
    pub required: Vec<AssetProductRef>,
    pub deferred: Vec<AssetProductRef>,
    pub required_typed: Vec<Link>,
    pub deferred_typed: Vec<Link>,
    // LOD alternatives are checked by the model policy, never promoted to boot edges.
    pub optional_lods: Vec<(AssetProductRef, Option<AssetProductRef>)>,
}

impl References {
    pub fn all(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.required
            .iter()
            .chain(&self.deferred)
            .copied()
            .chain(self.optional_lods.iter().map(|&(mesh, _)| mesh))
            .chain(
                self.required_typed
                    .iter()
                    .chain(&self.deferred_typed)
                    .map(|&(target, _)| target),
            )
    }
}

/// Only retain decoded data that needs additional delivery-specific work.
pub(crate) enum Decoded<'a> {
    Complete,
    Scene(CookedScene<'a>),
    Prefab(CookedPrefab<'a>),
    Image(ImageAsset),
    PostProcessShader(Vec<u8>),
    FretAtlas(FretAtlasAsset),
    Audio(AudioCodec),
    TileSet(TileSetAsset),
    Mesh(MeshAsset),
    Model(ModelAsset),
    Material(Box<Material3dAsset>),
    #[cfg(feature = "3d")]
    Shader3d(Shader3dAsset),
    AudioMix(AudioMixAsset, BTreeSet<AssetProductRef>),
    #[cfg(feature = "3d")]
    PoseDatabase(nara_animation::PoseDatabaseAsset),
}

/// These reserved importers require their feature even for a same-ID host
/// adapter. Check the declared role before running it or accepting its receipt.
pub(super) fn ensure_importer_available(id: &str) -> Result<(), &'static str> {
    if matches!(
        id,
        nara_asset::SPINE_IMPORTER
            | nara_asset::GAMEPLAY_IMPORTER
            | nara_asset::AI_IMPORTER
            | nara_asset::SHADER_GRAPH_IMPORTER
            | nara_asset::VFX_GRAPH_IMPORTER
    ) && let Some(kind) = nara_asset::authoring_importer_primary_kind(id)
    {
        ensure_available(kind)?;
    }
    Ok(())
}

/// These two reserved catalogs require the declared primary kind even for a
/// same-ID host adapter. Apply the same rule when verifying an existing receipt.
pub(super) fn check_primary(importer: &str, actual: NpakEntryKind) -> Result<(), String> {
    if matches!(
        importer,
        nara_asset::GAMEPLAY_IMPORTER | nara_asset::AI_IMPORTER
    ) && let Some(expected) = nara_asset::authoring_importer_primary_kind(importer)
        && actual != expected
    {
        return Err(format!(
            "built-in {importer} importer must emit {expected:?}, found {actual:?}"
        ));
    }
    Ok(())
}

/// Shared by direct imports, external responses and receipt verification.
pub(crate) fn ensure_available(kind: NpakEntryKind) -> Result<(), &'static str> {
    spec(kind).handler.map(|_| ())
}

// Every field on these retired components is invalid, including unknown and nested paths.
const RETIRED_TRACK_COMPONENTS: [&str; 17] = [
    "nara.Transform2d",
    "nara.Transform3d",
    "nara.Camera2dSource",
    "nara.Camera3dSource",
    "nara.Projection3dSource",
    "nara.Camera2d",
    "nara.Camera3d",
    "nara.CameraBrain2d",
    "nara.CameraBrain3d",
    "nara.VirtualCamera2d",
    "nara.VirtualCamera3d",
    "nara.CameraRig2d",
    "nara.CameraFraming2d",
    "nara.CameraBounds2d",
    "nara.CameraShake2d",
    "nara.CameraShake3d",
    "nara.CameraLens3d",
];

fn is_retired_track(component: &str) -> bool {
    RETIRED_TRACK_COMPONENTS.contains(&component)
}

fn has_retired_timeline_tracks(tracks: &[TimelineTrack]) -> bool {
    // TimelineAsset::from_cooked already validates each component ID and field path.
    tracks.iter().any(|track| {
        matches!(track, TimelineTrack::Property { component_type, .. } if is_retired_track(component_type))
    })
}

pub(crate) fn decode<'a>(
    reference: AssetProductRef,
    kind: NpakEntryKind,
    bytes: &'a [u8],
    dependencies: &[AssetProductRef],
) -> Result<(Decoded<'a>, References), String> {
    let policy = spec(kind);
    let handler = policy.handler?;
    policy.check_size(bytes.len())?;
    let mut refs = References::default();
    let decoded = handler(
        spec::Input {
            reference,
            kind,
            bytes,
            dependencies,
        },
        &mut refs,
    )?;
    Ok((decoded, refs))
}

#[test]
fn cooked_tracks_reject_every_retired_component_and_allow_current_ids() {
    use nara_animation::{PropertyAnimationClip, timeline::TimelineSource};

    let reference = AssetProductRef::primary(nara_core::AssetId::try_from_bytes([1; 16]).unwrap());
    let retired = RETIRED_TRACK_COMPONENTS.map(|id| (id, true));
    let current = [
        ("nara.Transform", false),
        ("nara.Camera", false),
        ("game.Camera", false),
    ];
    for (component, reject) in retired.into_iter().chain(current) {
        let clip = PropertyAnimationClip::from_ron(&format!(
            r#"(duration_ns: 10, tracks: [(component: "{component}", path: "translation.x",
                keyframes: [(time_ns: 0, value: F32(1.0))])])"#,
        ))
        .unwrap();
        let timeline = TimelineSource::from_ron(&format!(
            r#"(version: 1, duration: 1.0, tracks: [
                Signal(name: "start", markers: [(time_secs: 0.0, name: "start")]),
                Property(target: SelfEntity, component_type: "{component}", field_path: "angle",
                    keyframes: [(time_secs: 0.0, value: F32(1.0))])])"#,
        ))
        .unwrap()
        .compile()
        .unwrap();
        for (kind, bytes) in [
            (
                NpakEntryKind::PropertyAnimation,
                clip.encode_cooked().unwrap(),
            ),
            (NpakEntryKind::Timeline, timeline.encode_cooked().unwrap()),
        ] {
            let result = decode(reference, kind, &bytes, &[]);
            if reject {
                assert!(
                    matches!(result, Err(message) if message.contains("retired")),
                    "{kind:?} {component}"
                );
            } else {
                result.unwrap();
            }
        }
    }
}
