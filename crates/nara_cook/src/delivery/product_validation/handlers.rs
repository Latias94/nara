//! Payload validators extract embedded edges while the decoded value is available.
use super::{Decoded, References, has_retired_timeline_tracks, is_retired_track, spec::Input};
use nara_animation::PropertyAnimationClip;
use nara_asset::{
    AssetProductRef, NpakEntryKind,
    convex_hull::{ConvexHullSetAsset, convex_collision_kind},
    fret::FretAtlasAsset,
    image::ImageAsset,
    model::{CharacterRigAsset, Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
    tilemap::TileSetAsset,
};
use nara_audio::{AudioMixAsset, validate_cooked_audio};
#[cfg(feature = "3d")]
use nara_pbr_shader::Shader3dAsset;
#[cfg(feature = "2d")]
use nara_render_2d::material::Shader2dAsset;
use nara_render_data::Material2dData;
use nara_render_frame::shader::{ComputeShaderAsset, PostProcessShaderAsset};
use nara_scene::cooked::{CookedPrefab, CookedScene};
use nara_sprite_anim::SpriteAnimationSet;
use std::collections::BTreeSet;

pub(super) fn scene<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let scene = CookedScene::parse(bytes).map_err(|error| error.to_string())?;
    refs.required.extend_from_slice(scene.asset_dependencies());
    refs.deferred
        .extend_from_slice(scene.deferred_asset_dependencies());
    Ok(Decoded::Scene(scene))
}

pub(super) fn prefab<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let prefab = CookedPrefab::parse(bytes).map_err(|error| error.to_string())?;
    refs.required.extend_from_slice(prefab.asset_dependencies());
    refs.deferred
        .extend_from_slice(prefab.deferred_asset_dependencies());
    Ok(Decoded::Prefab(prefab))
}

pub(super) fn image<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let image = ImageAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Image(image))
}

#[cfg(feature = "2d")]
pub(super) fn shader2d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let hook = Shader2dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    nara_render_frame::shader::wgsl::validate_hook_syntax(hook.wgsl(), "material_fragment")
        .map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn compute_shader<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    ComputeShaderAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn post_process_shader<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let cooked = PostProcessShaderAsset::cook_wgsl(
        std::str::from_utf8(bytes).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(Decoded::PostProcessShader(cooked))
}

pub(super) fn fret_bundle<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let document = nara_asset::fret::FretDocumentAsset::from_cooked(bytes)
        .map_err(|error| error.to_string())?;
    nara_ui::load_fret_bundle(&document).map_err(|error| error.to_string())?;
    refs.required_typed.extend(document.dependencies());
    Ok(Decoded::Complete)
}

pub(super) fn fret_atlas<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let atlas = FretAtlasAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    refs.required_typed.extend(atlas.dependencies());
    Ok(Decoded::FretAtlas(atlas))
}

pub(super) fn fret_shader<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_ui::authoring::validate_fret_shader(
        std::str::from_utf8(bytes).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn material2d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let material = Material2dData::decode_descriptor(bytes).map_err(|error| error.to_string())?;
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
    Ok(Decoded::Complete)
}

pub(super) fn raw<'a>(_: Input<'a, '_>, _: &mut References) -> Result<Decoded<'a>, String> {
    Ok(Decoded::Complete)
}

#[cfg(feature = "spine2d")]
pub(super) fn spine2d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let cooked =
        nara_asset::CookedSpine2d::decode_cooked(bytes).map_err(|error| error.to_string())?;
    refs.required_typed.extend(
        cooked
            .pages
            .iter()
            .flat_map(|page| page.images())
            .map(|id| (AssetProductRef::primary(id), NpakEntryKind::Image)),
    );
    Ok(Decoded::Complete)
}

pub(super) fn video<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::Complete)
}

pub(super) fn custom<'a>(
    Input {
        bytes,
        reference,
        kind,
        ..
    }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    if kind == convex_collision_kind() {
        ConvexHullSetAsset::from_cooked(bytes)
            .map_err(|error| format!("convex collision product {reference}: {error}"))?;
    }
    Ok(Decoded::Complete)
}

pub(super) fn audio<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let codec = validate_cooked_audio(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Audio(codec))
}

pub(super) fn font<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_asset_formats::font::FontContainer::validate_bytes(bytes)
        .map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn tile_set<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let tileset = TileSetAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    for dep in tileset.image_dependencies() {
        refs.required_typed
            .push((AssetProductRef::primary(dep), NpakEntryKind::Image));
    }
    Ok(Decoded::TileSet(tileset))
}

pub(super) fn sprite_animation<'a>(
    Input {
        bytes,
        reference,
        dependencies,
        ..
    }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::Complete)
}

pub(super) fn property_animation<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let clip = PropertyAnimationClip::from_cooked(bytes).map_err(|error| error.to_string())?;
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
    Ok(Decoded::Complete)
}

pub(super) fn animation_graph<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let graph = nara_animation::graph::CookedAnimationGraph::from_cooked(bytes)
        .map_err(|error| error.to_string())?;
    refs.required_typed.extend(
        graph
            .clip_dependencies()
            .iter()
            .map(|&clip| (clip, NpakEntryKind::PropertyAnimation)),
    );
    Ok(Decoded::Complete)
}

#[cfg(feature = "2d")]
pub(super) fn nav_mesh2d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_nav::NavMesh2dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

#[cfg(feature = "3d")]
pub(super) fn nav_mesh3d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_nav::NavMesh3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn heightfield<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_asset::Heightfield3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn mesh<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let mesh = MeshAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Mesh(mesh))
}

pub(super) fn skeleton<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    SkeletonAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn model<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::Model(model))
}

#[cfg(feature = "3d")]
pub(super) fn vfx_effect3d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let effect =
        nara_asset::VfxEffect3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    crate::graphs::validate_effect(&effect).map_err(|e| e.to_string())?;
    refs.required_typed.extend(effect.dependencies());
    Ok(Decoded::Complete)
}

pub(super) fn material3d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let material = Material3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    refs.required_typed.extend(material.dependencies());
    Ok(Decoded::Material(Box::new(material)))
}

#[cfg(feature = "3d")]
pub(super) fn shader3d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    let shader = Shader3dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Shader3d(shader))
}

pub(super) fn localization_catalog<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_content::loc::LocalizationCatalog::from_cooked(bytes)
        .map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn data_table<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
    let table = nara_content::table::DataTableAsset::from_cooked(bytes)
        .map_err(|error| error.to_string())?;
    refs.deferred.extend_from_slice(table.asset_dependencies());
    Ok(Decoded::Complete)
}

pub(super) fn audio_mix<'a>(
    Input {
        bytes,
        reference,
        dependencies,
        ..
    }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::AudioMix(mix, declared))
}

pub(super) fn timeline<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::Complete)
}

pub(super) fn mesh2d<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_render_data::mesh2d::Mesh2dAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

#[cfg(feature = "3d")]
pub(super) fn skeletal_clip<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_animation::SkeletalClipAsset::validate_bytes(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

#[cfg(feature = "3d")]
pub(super) fn pose_database<'a>(
    Input {
        bytes,
        reference,
        dependencies,
        ..
    }: Input<'a, '_>,
    refs: &mut References,
) -> Result<Decoded<'a>, String> {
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
    Ok(Decoded::PoseDatabase(cooked_db))
}

pub(super) fn character_rig<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    CharacterRigAsset::from_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn dialogue<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_narrative::validate_cooked_dialogue(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

#[cfg(feature = "gameplay")]
pub(super) fn gameplay<'a>(
    Input {
        bytes,
        dependencies,
        ..
    }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    if !dependencies.is_empty() {
        return Err(String::from("NGLY v1 forbids product dependencies"));
    }
    nara_gameplay::wire::validate_cooked(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

#[cfg(feature = "ai")]
pub(super) fn ai_bundle<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    crate::ai::validate_shipping(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}

pub(super) fn quest<'a>(
    Input { bytes, .. }: Input<'a, '_>,
    _: &mut References,
) -> Result<Decoded<'a>, String> {
    nara_narrative::validate_cooked_quest(bytes).map_err(|error| error.to_string())?;
    Ok(Decoded::Complete)
}
