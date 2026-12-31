//! Payload validity and embedded references shared by tool responses and cache admission.
//! Graph scope, delivery policy, project budgets and product contracts belong to the callers.
use nara_animation::{PropertyAnimationClip, timeline::TimelineTrack};
use nara_asset::{
    AssetProductRef, NpakEntryKind,
    convex_hull::{ConvexHullSetAsset, convex_collision_kind},
    fret::FretAtlasAsset,
    image::ImageAsset,
    model::{CharacterRigAsset, Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
    tilemap::TileSetAsset,
};
use nara_audio::{AudioCodec, AudioMixAsset, validate_cooked_audio};
#[cfg(feature = "3d")]
use nara_pbr_shader::Shader3dAsset;
#[cfg(feature = "2d")]
use nara_render_2d::material::Shader2dAsset;
use nara_render_data::Material2dData;
use nara_render_frame::shader::{ComputeShaderAsset, PostProcessShaderAsset};
use nara_scene::cooked::{CookedPrefab, CookedScene};
use nara_sprite_anim::SpriteAnimationSet;
use std::collections::BTreeSet;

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

/// Shared by direct imports, external responses and receipt verification.
pub(crate) fn ensure_available(kind: NpakEntryKind) -> Result<(), &'static str> {
    match kind {
        NpakEntryKind::Shader2d if !cfg!(feature = "2d") => {
            Err("sprite shader products require the 2d Cook feature")
        }
        NpakEntryKind::NavMesh2d if !cfg!(feature = "2d") => {
            Err("2D navigation requires the `2d` Cook feature")
        }
        NpakEntryKind::NavMesh3d if !cfg!(feature = "3d") => {
            Err("3D navigation requires the `3d` Cook feature")
        }
        NpakEntryKind::VfxEffect3d if !cfg!(feature = "3d") => {
            Err("VFX products require the 3d Cook feature")
        }
        NpakEntryKind::Shader3d if !cfg!(feature = "3d") => {
            Err("3D shader products require the 3d Cook feature")
        }
        NpakEntryKind::SkeletalClip if !cfg!(feature = "3d") => {
            Err("skeletal clip products require the 3d Cook feature")
        }
        NpakEntryKind::PoseDatabase if !cfg!(feature = "3d") => {
            Err("pose database products require the 3d Cook feature")
        }
        NpakEntryKind::Spine2d if !cfg!(feature = "spine2d") => {
            Err("Spine products require the spine2d Cook feature")
        }
        NpakEntryKind::Gameplay if !cfg!(feature = "gameplay") => {
            Err("Gameplay catalogs require the gameplay Cook feature")
        }
        NpakEntryKind::AiBundle if !cfg!(feature = "ai") => {
            Err("AI bundles require the ai Cook feature")
        }
        _ => Ok(()),
    }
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
    ensure_available(kind)?;
    let mut refs = References::default();
    let mut decoded = Decoded::Complete;
    match kind {
        NpakEntryKind::Scene => {
            let scene = CookedScene::parse(bytes).map_err(|error| error.to_string())?;
            refs.required.extend_from_slice(scene.asset_dependencies());
            refs.deferred
                .extend_from_slice(scene.deferred_asset_dependencies());
            decoded = Decoded::Scene(scene);
        }
        NpakEntryKind::Prefab => {
            let prefab = CookedPrefab::parse(bytes).map_err(|error| error.to_string())?;
            refs.required.extend_from_slice(prefab.asset_dependencies());
            refs.deferred
                .extend_from_slice(prefab.deferred_asset_dependencies());
            decoded = Decoded::Prefab(prefab);
        }
        NpakEntryKind::Image => {
            let image = ImageAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            decoded = Decoded::Image(image);
        }
        NpakEntryKind::Shader2d => {
            #[cfg(feature = "2d")]
            {
                let hook = Shader2dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
                nara_render_frame::shader::wgsl::validate_hook_syntax(
                    hook.wgsl(),
                    "material_fragment",
                )
                .map_err(|error| error.to_string())?;
            }
        }

        NpakEntryKind::ComputeShader => {
            ComputeShaderAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::PostProcessShader => {
            let cooked = PostProcessShaderAsset::cook_wgsl(
                std::str::from_utf8(bytes).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
            decoded = Decoded::PostProcessShader(cooked);
        }
        NpakEntryKind::FretBundle => {
            let document = nara_asset::fret::FretDocumentAsset::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
            nara_ui::load_fret_bundle(&document).map_err(|error| error.to_string())?;
            refs.required_typed.extend(document.dependencies());
        }
        NpakEntryKind::FretAtlas => {
            let atlas = FretAtlasAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            refs.required_typed.extend(atlas.dependencies());
            decoded = Decoded::FretAtlas(atlas);
        }
        NpakEntryKind::FretShader => {
            nara_ui::authoring::validate_fret_shader(
                std::str::from_utf8(bytes).map_err(|error| error.to_string())?,
            )
            .map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Material2d => {
            let material =
                Material2dData::decode_descriptor(bytes).map_err(|error| error.to_string())?;
            refs.required_typed.push((
                AssetProductRef::primary(material.shader()),
                NpakEntryKind::Shader2d,
            ));
            refs.required_typed.extend(
                material
                    .textures()
                    .values()
                    .map(|&id| (AssetProductRef::primary(id), NpakEntryKind::Image)),
            );
        }
        NpakEntryKind::Raw => {}
        NpakEntryKind::Spine2d => {
            let cooked = nara_asset::CookedSpine2d::decode_cooked(bytes)
                .map_err(|error| error.to_string())?;
            refs.required_typed.extend(
                cooked
                    .pages
                    .iter()
                    .flat_map(|page| page.images())
                    .map(|id| (AssetProductRef::primary(id), NpakEntryKind::Image)),
            );
        }
        NpakEntryKind::Video => {
            let v = nara_asset::video::CookedVideoLayout::inspect_prefix(bytes, bytes.len() as u64)
                .map_err(|e| e.to_string())?;
            if let Some(p) = v.poster {
                refs.required_typed.push((p, NpakEntryKind::Image))
            }
            if let Some(audio) = v.audio {
                refs.deferred_typed.push((audio, NpakEntryKind::Audio));
            }
            refs.deferred.extend(
                v.segments
                    .iter()
                    .map(|s| s.reference)
                    .collect::<BTreeSet<_>>(),
            );
        }
        NpakEntryKind::Custom(_) => {
            if kind == convex_collision_kind() {
                ConvexHullSetAsset::from_cooked(bytes)
                    .map_err(|error| format!("convex collision product {reference}: {error}"))?;
            }
        }
        NpakEntryKind::Audio => {
            let codec = validate_cooked_audio(bytes).map_err(|error| error.to_string())?;
            decoded = Decoded::Audio(codec);
        }
        NpakEntryKind::Font => {
            nara_asset_formats::font::FontContainer::validate_bytes(bytes)
                .map_err(|error| error.to_string())?;
        }
        NpakEntryKind::TileSet => {
            let tileset = TileSetAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            for dep in tileset.image_dependencies() {
                refs.required_typed
                    .push((AssetProductRef::primary(dep), NpakEntryKind::Image));
            }
            decoded = Decoded::TileSet(tileset);
        }
        NpakEntryKind::SpriteAnimation => {
            SpriteAnimationSet::from_cooked(bytes).map_err(|error| error.to_string())?;
            for &dep in dependencies {
                if dep.source_id() != reference.source_id() {
                    continue;
                }
                for name in [
                    "sheet",
                    "sheet_normal",
                    "sheet_emissive",
                    "sheet_mask",
                    "atlas",
                ] {
                    if AssetProductRef::named(reference.source_id(), name) == Some(dep) {
                        refs.required_typed.push((
                            dep,
                            if name == "atlas" {
                                NpakEntryKind::FretAtlas
                            } else {
                                NpakEntryKind::Image
                            },
                        ));
                    }
                }
            }
        }
        NpakEntryKind::PropertyAnimation => {
            let clip =
                PropertyAnimationClip::from_cooked(bytes).map_err(|error| error.to_string())?;
            if let Some(track) = clip
                .tracks()
                .iter()
                .find(|track| is_retired_track(track.component.as_str()))
            {
                return Err(format!(
                    "property animation targets retired spatial field or camera binding {}.{}; migrate the source and recook",
                    track.component, track.path,
                ));
            }
        }
        NpakEntryKind::AnimationGraph => {
            let graph = nara_animation::graph::CookedAnimationGraph::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
            refs.required_typed.extend(
                graph
                    .clip_dependencies()
                    .iter()
                    .map(|&clip| (clip, NpakEntryKind::PropertyAnimation)),
            );
        }
        // Both NPAK kinds carry bare HODXBN frames. Validate against the
        // declared dimension even when the importer supplied cached bytes.
        NpakEntryKind::NavMesh2d => {
            #[cfg(feature = "2d")]
            nara_nav::NavMesh2dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::NavMesh3d => {
            #[cfg(feature = "3d")]
            nara_nav::NavMesh3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Heightfield => {
            nara_asset::Heightfield3dAsset::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Mesh => {
            let mesh = MeshAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            decoded = Decoded::Mesh(mesh);
        }
        NpakEntryKind::Skeleton => {
            SkeletonAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Model => {
            let model = ModelAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            for node in model.nodes() {
                for primitive in &node.primitives {
                    refs.optional_lods.extend(
                        primitive
                            .lods(&model)
                            .iter()
                            .filter(|lod| lod.mesh != primitive.mesh)
                            .map(|lod| (lod.mesh, primitive.material)),
                    );
                }
            }
            refs.required_typed.extend(model.dependencies());
            decoded = Decoded::Model(model);
        }
        NpakEntryKind::VfxEffect3d => {
            #[cfg(feature = "3d")]
            {
                let effect = nara_asset::VfxEffect3dAsset::from_cooked(bytes)
                    .map_err(|error| error.to_string())?;
                crate::graphs::validate_effect(&effect).map_err(|e| e.to_string())?;
                refs.required_typed.extend(effect.dependencies());
            }
        }

        NpakEntryKind::Material3d => {
            let material =
                Material3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            refs.required_typed.extend(material.dependencies());
            decoded = Decoded::Material(Box::new(material));
        }
        NpakEntryKind::Shader3d => {
            #[cfg(feature = "3d")]
            {
                let shader =
                    Shader3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
                decoded = Decoded::Shader3d(shader);
            }
        }

        NpakEntryKind::LocalizationCatalog => {
            nara_content::loc::LocalizationCatalog::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
        }
        NpakEntryKind::DataTable => {
            let table = nara_content::table::DataTableAsset::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
            refs.deferred.extend_from_slice(table.asset_dependencies());
        }
        NpakEntryKind::AudioMix => {
            let mix = AudioMixAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
            let mut declared: BTreeSet<_> = dependencies.iter().copied().collect();
            for edge in mix.audio_edges() {
                let target = edge.target;
                if target == reference {
                    return Err(format!("audio mix {reference} links to itself"));
                }
                if !declared.contains(&target) {
                    return Err(format!("missing audio mix dependency {target}"));
                }
                let links = if edge.kind.is_required() {
                    &mut refs.required_typed
                } else {
                    declared.remove(&target);
                    &mut refs.deferred_typed
                };
                links.push((target, NpakEntryKind::Audio));
            }
            decoded = Decoded::AudioMix(mix, declared);
        }
        NpakEntryKind::Timeline => {
            let timeline = nara_animation::timeline::TimelineAsset::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
            if has_retired_timeline_tracks(timeline.tracks()) {
                return Err(String::from(
                    "timeline targets a retired spatial field or camera binding; migrate the source and recook",
                ));
            }
            refs.required_typed.extend(
                timeline
                    .asset_dependencies()
                    .iter()
                    .map(|&clip| (clip, NpakEntryKind::Audio)),
            );
        }
        NpakEntryKind::Mesh2d => {
            nara_render_data::mesh2d::Mesh2dAsset::from_cooked(bytes)
                .map_err(|error| error.to_string())?;
        }
        NpakEntryKind::SkeletalClip => {
            #[cfg(feature = "3d")]
            {
                nara_animation::SkeletalClipAsset::validate_bytes(bytes)
                    .map_err(|error| error.to_string())?;
            }
        }

        NpakEntryKind::PoseDatabase => {
            #[cfg(feature = "3d")]
            {
                let parsed = if bytes.starts_with(b"NPDB") {
                    nara_animation::PoseDatabaseAsset::from_cooked(bytes)
                } else {
                    nara_animation::PoseDatabaseAsset::from_bytes(bytes.to_vec())
                }
                .map_err(|error| error.to_string())?;
                let expected_clips = parsed.clip_count() as usize;
                let hot_clips: Vec<AssetProductRef> = if !parsed.hot_clips().is_empty() {
                    if !dependencies.is_empty() && dependencies != parsed.hot_clips() {
                        return Err(format!(
                            "pose database {reference} product dependencies do not match embedded NPDB hot clip table"
                        ));
                    }
                    parsed.hot_clips().to_vec()
                } else {
                    if dependencies.len() != expected_clips {
                        return Err(format!(
                            "pose database {reference} declares {expected_clips} clips but lists {} hot clip dependencies",
                            dependencies.len()
                        ));
                    }
                    dependencies.to_vec()
                };
                if hot_clips.len() != expected_clips {
                    return Err(format!(
                        "pose database {reference} declares {expected_clips} clips but binds {} hot clips",
                        hot_clips.len()
                    ));
                }
                let cooked_db = parsed
                    .with_hot_clips(hot_clips)
                    .map_err(|error| error.to_string())?;
                refs.required_typed.extend(
                    cooked_db
                        .hot_clips()
                        .iter()
                        .copied()
                        .map(|target| (target, NpakEntryKind::SkeletalClip)),
                );
                decoded = Decoded::PoseDatabase(cooked_db);
            }
        }

        NpakEntryKind::CharacterRig => {
            CharacterRigAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Dialogue => {
            nara_narrative::validate_cooked_dialogue(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Gameplay => {
            #[cfg(feature = "gameplay")]
            {
                if !dependencies.is_empty() {
                    return Err(String::from("NGLY v1 forbids product dependencies"));
                }
                nara_gameplay::wire::validate_cooked(bytes).map_err(|error| error.to_string())?;
            }
        }
        NpakEntryKind::AiBundle => {
            #[cfg(feature = "ai")]
            crate::ai::validate_shipping(bytes).map_err(|error| error.to_string())?;
        }
        NpakEntryKind::Quest => {
            nara_narrative::validate_cooked_quest(bytes).map_err(|error| error.to_string())?;
        }
    }
    Ok((decoded, refs))
}

#[test]
fn cooked_tracks_reject_every_retired_component_and_allow_current_ids() {
    use nara_animation::timeline::TimelineSource;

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
