//! Resolve old bindings before folding the source columns. A shared track must work on
//! every instance. The scene migrator owns all retired IDs and field translations.
use super::*;
use nara_animation::{KeyframeValue, timeline::SharedTimelinePreviewSession};
use nara_reflect::SchemaValue;
use nara_render_data::{Camera, RenderLayers};
use nara_scene::authoring::{SceneEntity, camera_track_destination};
use nara_scene::components::CameraSource;

pub(super) fn error(message: String) -> Diagnostic {
    Diagnostic::error("nara.camera.migration", "camera", message)
}

pub(super) fn retired(component: &ComponentTypeId, path: &ComponentFieldPath) -> bool {
    camera_track_destination(component.as_str(), &path.to_string(), Vec::new).is_err()
}

struct Instance {
    scene: ExpandedScene,
    is_prefab: bool,
    // Every UUID which denotes this row in its enclosing prefab namespaces.
    aliases: BTreeMap<EntityUuid, BTreeSet<EntityUuid>>,
}

pub(super) struct Bindings {
    scenes: Vec<Instance>,
    ambiguous: BTreeSet<EntityUuid>,
}

impl Bindings {
    pub(super) fn new(
        sources: &MigrationDocumentSet,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<Self, String> {
        let load = |id| {
            sources
                .prefabs
                .get(&id)
                .cloned()
                .ok_or("missing prefab source")
        };
        let mut declared = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        // Count declarations, not instances. Inherited variant rows belong to the base.
        for doc in sources.documents.iter().chain(sources.prefabs.values()) {
            for row in doc
                .entities
                .iter()
                .chain(doc.variant.iter().flat_map(|v| &v.added_children))
            {
                if !declared.insert(row.id) {
                    ambiguous.insert(row.id);
                }
            }
            if let Some(variant) = &doc.variant {
                ambiguous.extend(&variant.removed_children);
            }
        }
        let templates = sources
            .prefabs
            .iter()
            .map(|(&id, doc)| {
                resolve_prefab_variant_chain(id, doc, catalog, load)
                    .map(|resolved| (id, resolved))
                    .map_err(|e| format!("prefab {id}: {e}"))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let mut scenes = Vec::new();
        for (doc, is_prefab) in sources
            .documents
            .iter()
            .map(|d| (d, false))
            .chain(templates.values().map(|d| (d, true)))
        {
            let scene = expand_prefabs_for_editor(doc, catalog, load)
                .map_err(|e| format!("document {}: {e}", doc.id))?;
            let mut aliases = BTreeMap::<_, BTreeSet<_>>::new();
            for row in &doc.entities {
                aliases.entry(row.id).or_default().insert(row.id);
                let Some(mount) = &row.prefab else { continue };
                let mut pending = vec![(mount.asset, Vec::new())];
                while let Some((asset, path)) = pending.pop() {
                    let root = scene
                        .resolve_target(row.id, &path)
                        .ok_or_else(|| format!("missing mount {} {path:?}", row.id))?;
                    for local in &templates[&asset].entities {
                        let mut address = path.clone();
                        if local.parent.is_some() {
                            address.push(local.id);
                        }
                        let target = scene
                            .resolve_target(row.id, &address)
                            .ok_or_else(|| format!("missing {asset} target {}", local.id))?;
                        if scene.local_entity_reference_in(root.id, asset, target.id)
                            != Some(local.id)
                        {
                            return Err(format!("unverified prefab {asset} scope on {}", root.id));
                        }
                        aliases.entry(target.id).or_default().insert(local.id);
                        if let Some(nested) = &local.prefab {
                            pending.push((nested.asset, address));
                        }
                    }
                }
            }
            scenes.push(Instance {
                scene,
                is_prefab,
                aliases,
            });
        }
        Ok(Self { scenes, ambiguous })
    }

    pub(super) fn clip(&self, clip: AssetId, child: Option<EntityUuid>) -> Vec<&SceneEntity> {
        let mut targets = Vec::new();
        let mut external = BTreeSet::<EntityUuid>::new();
        let mut covered = BTreeSet::<EntityUuid>::new();
        for instance in &self.scenes {
            let doc = &instance.scene.document;
            for owner in &doc.entities {
                let Ok(binding) = owner.typed::<AnimationSource>() else {
                    return Vec::new();
                };
                if binding.is_none_or(|a| a.clip != clip) {
                    continue;
                }
                let id = child.map_or(owner.id, |id| doc.animation_targets.resolve(owner.id, id));
                match doc.entities.binary_search_by_key(&id, |row| row.id) {
                    Ok(index) => {
                        if !instance.is_prefab {
                            covered.extend(&instance.aliases[&owner.id]);
                        }
                        targets.push(&doc.entities[index]);
                    }
                    // Only a real mounting scene can prove an external template binding.
                    Err(_) if instance.is_prefab => external.extend(&instance.aliases[&owner.id]),
                    Err(_) => return Vec::new(),
                }
            }
        }
        if !external.is_subset(&covered) || !external.is_disjoint(&self.ambiguous) {
            return Vec::new();
        }
        targets
    }

    pub(super) fn timeline(&self, target: &TimelineTarget) -> Vec<&SceneEntity> {
        // Runtime-only player bindings and unrelated declarations sharing an ID
        // have no unique source namespace. Never infer one from a matching row.
        let TimelineTarget::EntityUuid(id) = target else {
            return Vec::new();
        };
        if self.ambiguous.contains(id) {
            return Vec::new();
        }
        self.scenes
            .iter()
            .flat_map(|instance| {
                instance
                    .scene
                    .document
                    .entities
                    .iter()
                    .filter(move |row| instance.aliases[&row.id].contains(id))
            })
            .collect()
    }
}

impl Bindings {
    pub(super) fn validate_clip(
        &self,
        destinations: &Self,
        id: AssetId,
        before: &PropertyAnimationClip,
        after: &PropertyAnimationClip,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<(), String> {
        // Clip construction sorts by destination, so the old and new indices may differ.
        let mut groups = BTreeMap::new();
        for (index, old) in before.tracks().iter().enumerate() {
            if !retired(&old.component, &old.path) {
                continue;
            }
            let (component, path) =
                camera_track_destination(old.component.as_str(), &old.path.to_string(), || {
                    self.clip(id, old.target_child)
                })?;
            let track = after
                .tracks()
                .iter()
                .find(|t| {
                    t.target_child == old.target_child
                        && t.component.as_str() == component
                        && t.path.to_string() == path
                })
                .ok_or_else(|| format!("track {index} missing after rewrite"))?;
            if component == CameraSource::COMPONENT_ID && track.keyframes() != old.keyframes() {
                return Err(format!("track {index} changed camera interpolation"));
            }
            groups
                .entry((track.target_child, &track.component))
                .or_insert_with(Vec::new)
                .push((index, track));
        }
        for ((child, component), tracks) in groups {
            let rows = destinations.clip(id, child);
            let mut times = BTreeSet::new();
            for (_, track) in &tracks {
                for (i, key) in track.keyframes().iter().enumerate() {
                    times.insert(key.time);
                    if let Some(next) = track.keyframes().get(i + 1) {
                        times.insert(key.time + (next.time - key.time) / 2);
                    }
                }
            }
            for time in times {
                let values = tracks
                    .iter()
                    .map(|(index, track)| {
                        (*index, track.path.clone(), track.sample(time).into_owned())
                    })
                    .collect::<Vec<_>>();
                validate_samples(&rows, component, &values, catalog)
                    .map_err(|e| format!("{e} at {time:?}"))?;
            }
        }
        Ok(())
    }

    pub(super) fn validate_timeline(
        &self,
        before: &TimelineSource,
        after: &TimelineSource,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<(), String> {
        let mut groups = BTreeMap::new();
        for (index, track) in after.tracks.iter().enumerate() {
            let TimelineTrack::Property {
                target,
                component_type,
                keyframes,
                field_path,
            } = track
            else {
                continue;
            };
            let TimelineTrack::Property {
                component_type: old_id,
                field_path: old_path,
                keyframes: old,
                ..
            } = &before.tracks[index]
            else {
                return Err(format!("track {index} changed kind"));
            };
            if old_id == component_type && old_path == field_path {
                continue;
            }
            if component_type == CameraSource::COMPONENT_ID && old != keyframes {
                return Err(format!("track {index} changed camera interpolation"));
            }
            groups
                .entry((target, ComponentTypeId::new(component_type.as_str())))
                .or_insert_with(Vec::new)
                .push(index);
        }
        for ((target, component), indices) in groups {
            let rows = self.timeline(target);
            let mut times = BTreeSet::new();
            let mut tracks = Vec::new();
            for &index in &indices {
                let track = &after.tracks[index];
                if let TimelineTrack::Property { keyframes, .. } = track {
                    for (i, key) in keyframes.iter().enumerate() {
                        times.insert(key.time_secs.to_bits());
                        if let Some(next) = keyframes.get(i + 1) {
                            times.insert(key.time_secs.midpoint(next.time_secs).to_bits());
                        }
                    }
                }
                tracks.push(track.clone());
            }
            let asset = nara_animation::timeline::TimelineAsset::new(after.duration, tracks)
                .map_err(|e| e.to_string())?;
            let mut preview = SharedTimelinePreviewSession::new(asset);
            for time in times.into_iter().map(f32::from_bits) {
                let frame = preview.seek(time);
                let mut values = Vec::new();
                for (sample, &index) in frame.properties.into_iter().zip(&indices) {
                    let path = sample
                        .field_path
                        .parse::<ComponentFieldPath>()
                        .map_err(|e| e.to_string())?;
                    values.push((index, path, sample.value));
                }
                validate_samples(&rows, &component, &values, catalog)
                    .map_err(|e| format!("{e} at {time}"))?;
            }
        }
        Ok(())
    }
}

type Sample = (usize, ComponentFieldPath, KeyframeValue);

fn validate_samples(
    rows: &[&SceneEntity],
    component: &ComponentTypeId,
    samples: &[Sample],
    catalog: &ComponentSchemaCatalog,
) -> Result<(), String> {
    let location = samples
        .iter()
        .map(|(index, path, _)| format!("track {index} {path}"))
        .collect::<Vec<_>>()
        .join(", ");
    if rows.is_empty() {
        return Err(format!("{location}: missing camera binding"));
    }
    for row in rows {
        let result = if component.as_str() == CameraSource::COMPONENT_ID {
            validate_camera(row, samples)
        } else {
            validate_rig(row, component, samples, catalog)
        };
        result.map_err(|e| format!("{location} on {}: {e}", row.id))?;
    }
    Ok(())
}

fn validate_rig(
    row: &SceneEntity,
    component: &ComponentTypeId,
    samples: &[Sample],
    catalog: &ComponentSchemaCatalog,
) -> Result<(), String> {
    let schema = catalog
        .get(component.as_str())
        .ok_or_else(|| format!("missing schema {component}"))?;
    let mut staged = row
        .components
        .get(component)
        .and_then(|record| record.value())
        .ok_or_else(|| format!("missing {component}"))?
        .clone();
    for (_, path, sample) in samples {
        let value = match sample {
            KeyframeValue::F32(x) => x.encode(),
            KeyframeValue::Bool(x) => x.encode(),
            KeyframeValue::Vec2(x) => x.encode(),
            KeyframeValue::Vec3(x) => x.encode(),
            KeyframeValue::I64(x)
                if matches!(
                    staged.read_path(path),
                    Ok(nara_reflect::ComponentValue::U64(_))
                ) =>
            {
                u64::try_from(*x).map_err(|e| e.to_string())?.encode()
            }
            KeyframeValue::I64(x) => x.encode(),
            _ => return Err(format!("invalid {component} key type")),
        }
        .map_err(|e| e.to_string())?;
        staged
            .replace_path(path, value)
            .map_err(|e| e.to_string())?;
    }
    nara_reflect::validate_component_value(schema, &staged).map_err(|e| e.to_string())
}

fn validate_camera(row: &SceneEntity, samples: &[Sample]) -> Result<(), String> {
    let rest = row
        .typed::<CameraSource>()
        .map_err(|e| e.to_string())?
        .ok_or("missing camera")?;
    let layers = row.typed::<RenderLayers>().map_err(|e| e.to_string())?;
    // The document migrator has already compared the folded source and destination
    // snapshots. Apply all simultaneous fields before validating near/far together.
    let mut staged = rest.encode_component().map_err(|e| e.to_string())?;
    let mut expected = rest;
    for (_, path, sample) in samples {
        let value = match sample {
            KeyframeValue::Bool(x) => x.encode(),
            KeyframeValue::F32(x) => x.encode(),
            KeyframeValue::I64(x) if path.top_level_field() == Some("render_layers") => {
                u64::try_from(*x).map_err(|e| e.to_string())?.encode()
            }
            KeyframeValue::I64(x) => x.encode(),
            KeyframeValue::Color(x) => x.encode(),
            _ => return Err("invalid camera value type".into()),
        }
        .map_err(|e| e.to_string())?;
        staged
            .replace_path(path, value)
            .map_err(|e| e.to_string())?;
        match (path.top_level_field(), sample) {
            (Some("orthographic_height"), KeyframeValue::F32(x)) => {
                expected.orthographic_height = Some(*x)
            }
            (Some("near"), KeyframeValue::F32(x)) => expected.near = *x,
            (Some("far"), KeyframeValue::F32(x)) => expected.far = Some(*x),
            (Some("fov_y"), KeyframeValue::F32(x)) => expected.fov_y = *x,
            (Some("aspect_ratio"), KeyframeValue::F32(x)) => expected.aspect_ratio = Some(*x),
            (Some("zoom"), KeyframeValue::F32(x)) => expected.zoom = *x,
            _ => (),
        }
    }
    nara_reflect::validate_component_value(
        CameraSource::cached_type_schema()
            .map_err(|e| e.to_string())?
            .as_ref(),
        &staged,
    )
    .map_err(|e| e.to_string())?;
    let source = CameraSource::decode_component((&staged).into()).map_err(|e| e.to_string())?;
    let camera = Camera::from_source(&source, layers).map_err(|e| e.to_string())?;
    let baseline = Camera::from_source(&expected, layers).map_err(|e| e.to_string())?;
    if camera.kind() != rest.pipeline
        || camera.render_layers.bits() != source.effective_layers(layers.map(|l| l.bits()))
    {
        return Err("camera binding changed".into());
    }
    for (width, height) in [(1600, 900), (900, 1600)] {
        let rect = nara_core::ViewportRect::new(0, 0, width, height).ok_or("invalid viewport")?;
        let matrix = camera
            .projection
            .projection_matrix_for_aspect(rect, source.aspect_ratio);
        if !matrix.is_some_and(|m| m.is_finite())
            || matrix
                != baseline
                    .projection
                    .projection_matrix_for_aspect(rect, expected.aspect_ratio)
        {
            return Err("invalid or inequivalent projection".into());
        }
    }
    Ok(())
}

// TimelineSource is Deserialize-only. Write the typed values and require an exact
// round trip before staging, including unrelated tracks and camera cut markers.
pub(super) fn timeline_text(source: &TimelineSource) -> Result<String, String> {
    use nara_animation::{KeyframeValue as Value, timeline::TimelineInterpolation as Curve};
    fn target(t: &TimelineTarget) -> String {
        match t {
            TimelineTarget::SelfEntity => "SelfEntity".into(),
            TimelineTarget::EntityUuid(id) => format!(r#"EntityUuid("{id}")"#),
            TimelineTarget::Named(name) => format!("Named({name:?})"),
        }
    }
    fn value(v: &Value) -> String {
        match v {
            Value::Vec2(v) => format!("Vec2(({:?},{:?}))", v.x, v.y),
            Value::Vec3(v) => format!("Vec3(({:?},{:?},{:?}))", v.x, v.y, v.z),
            Value::Vec4(v) => format!("Vec4(({:?},{:?},{:?},{:?}))", v.x, v.y, v.z, v.w),
            Value::Quat(v) => format!("Quat(({:?},{:?},{:?},{:?}))", v.x, v.y, v.z, v.w),
            Value::Color(c) => format!("Color((r:{:?},g:{:?},b:{:?},a:{:?}))", c.r, c.g, c.b, c.a),
            Value::Bool(v) => format!("Bool({v})"),
            Value::I64(v) => format!("I64({v})"),
            Value::F32(v) => format!("F32({v:?})"),
            Value::String(v) => format!("String({v:?})"),
        }
    }
    fn list<T>(rows: &[T], render: impl Fn(&T) -> String) -> String {
        rows.iter().map(render).collect::<Vec<_>>().join(", ")
    }
    let tracks = list(&source.tracks, |track| match track {
        TimelineTrack::Property {
            target: t,
            component_type,
            field_path,
            keyframes,
        } => {
            let keys = list(keyframes, |key| {
                let interpolation = match &key.interpolation {
                    Curve::Step => "Step".to_owned(),
                    Curve::Linear => "Linear".to_owned(),
                    Curve::CubicBezier { x1, y1, x2, y2 } => {
                        format!("CubicBezier(x1:{x1:?},y1:{y1:?},x2:{x2:?},y2:{y2:?})")
                    }
                    Curve::Hermite(t) => format!(
                        "Hermite((incoming:{},outgoing:{}))",
                        value(&t.incoming),
                        value(&t.outgoing)
                    ),
                };
                format!(
                    "(time_secs:{:?},value:{},interpolation:{interpolation})",
                    key.time_secs,
                    value(&key.value)
                )
            });
            format!(
                "Property(target:{},component_type:{component_type:?},field_path:{field_path:?},keyframes:[{keys}])",
                target(t)
            )
        }
        TimelineTrack::Signal { name, markers } => format!(
            "Signal(name:{name:?},markers:[{}])",
            list(markers, |m| format!(
                "(time_secs:{:?},name:{:?},payload:{:?})",
                m.time_secs, m.name, m.payload
            ))
        ),
        TimelineTrack::AudioCue { markers } => format!(
            "AudioCue(markers:[{}])",
            list(markers, |m| format!(
                r#"(time_secs:{:?},clip:"{}",bus:{:?},volume:{:?},pitch:{:?},target:{})"#,
                m.time_secs,
                m.clip,
                m.bus,
                m.volume,
                m.pitch,
                target(&m.target)
            ))
        ),
        TimelineTrack::Activation {
            target: t,
            intervals,
            restore_on_stop,
        } => format!(
            "Activation(target:{},intervals:[{}],restore_on_stop:{restore_on_stop})",
            target(t),
            list(intervals, |i| format!(
                "(start_secs:{:?},end_secs:{:?})",
                i.start_secs, i.end_secs
            ))
        ),
        TimelineTrack::CameraCut { markers } => format!(
            "CameraCut(markers:[{}])",
            list(markers, |m| format!(
                "(time_secs:{:?},camera:{},blend_secs:{:?})",
                m.time_secs,
                target(&m.camera),
                m.blend_secs
            ))
        ),
    });
    let text = format!(
        "(version:{},duration:{:?},tracks:[{tracks}])",
        source.version, source.duration
    );
    let parsed = TimelineSource::from_ron(&text).map_err(|e| e.to_string())?;
    if parsed.tracks != source.tracks || parsed.duration != source.duration {
        return Err("timeline changed during serialization".into());
    }
    Ok(text)
}

#[test]
fn timeline_writer_preserves_interpolation_and_camera_cut_bindings() {
    let text = r#"(version:1,duration:2.0,tracks:[
        Property(target:EntityUuid("0513a100-1111-7000-8000-000000000006"),component_type:"nara.CameraShake",field_path:"max_translation",keyframes:[
            (time_secs:0.0,value:Vec3((1.,2.,0.)),interpolation:Hermite((incoming:Vec3((0.,0.,0.)),outgoing:Vec3((2.,3.,0.))))),
            (time_secs:1.0,value:Vec3((0.,0.,0.)))]),
        CameraCut(markers:[(time_secs:0.5,camera:Named("Main"),blend_secs:0.25)]),
        Signal(name:"fx",markers:[(time_secs:1.,name:"pan",payload:Some("right"))])])"#;
    let source = TimelineSource::from_ron(text).unwrap();
    let text = timeline_text(&source).unwrap();
    assert_eq!(
        TimelineSource::from_ron(&text).unwrap().tracks,
        source.tracks
    );
}
