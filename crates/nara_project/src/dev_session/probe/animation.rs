use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnimationSource {
    Sprite(&'static str),
    Property(&'static str),
}

pub(super) fn probe_animation(
    path: &Path,
    limits: &ProbeLimits,
    mut report: ProbeReport,
    source: AnimationSource,
) -> ProbeReport {
    let (label, too_large) = match source {
        AnimationSource::Sprite(_) => ("sprite animation", "Sprite animation metadata exceeds cap"),
        AnimationSource::Property(_) => ("animation asset", "Animation authoring file exceeds cap"),
    };
    let bytes = match read_prefix(path, limits.max_gltf_json_bytes.saturating_add(1)) {
        Ok(b) => b,
        Err(error) => {
            failure(
                &mut report,
                ProbeStatus::Error,
                "nara.probe.read_error",
                format!("Failed to read {label}: {error}"),
            );
            return report;
        }
    };
    if bytes.len() > limits.max_gltf_json_bytes {
        return fail_limit(
            report,
            ProbeLimitKind::GltfJsonBytes,
            limits.max_gltf_json_bytes as u64,
            Some(bytes.len() as u64),
            too_large.into(),
        );
    }
    match source {
        AnimationSource::Sprite(format) => probe_sprite_anim(&bytes, format, limits, report),
        AnimationSource::Property(format) => probe_animation_ron(&bytes, format, report),
    }
}

fn probe_sprite_anim(
    bytes: &[u8],
    format: &str,
    limits: &ProbeLimits,
    mut report: ProbeReport,
) -> ProbeReport {
    if format == "aseprite.json" {
        if let Err(depth) = check_json_depth(bytes, limits.max_gltf_json_depth) {
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonDepth,
                limits.max_gltf_json_depth as u64,
                Some(depth as u64),
                format!("Aseprite JSON nesting depth ({depth}) exceeds cap"),
            );
        }
        let doc: Value = match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(error) => {
                failure(
                    &mut report,
                    ProbeStatus::InvalidInput,
                    "nara.probe.invalid_aseprite",
                    format!("Malformed Aseprite JSON: {error}"),
                );
                return report;
            }
        };
        let frame_count = match doc.get("frames") {
            Some(Value::Array(arr)) => arr.len(),
            Some(Value::Object(map)) => map.len(),
            _ => 0,
        };
        let tags = doc
            .get("meta")
            .and_then(|m| m.get("frameTags"))
            .and_then(Value::as_array);
        let clip_names: Vec<String> = tags
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let sheet_image = doc
            .get("meta")
            .and_then(|m| m.get("image"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        report.sprite_animation = Some(ProbeSpriteAnimFacts {
            format: "aseprite.json".into(),
            frame_count,
            tag_count: clip_names.len(),
            clip_names,
            sheet_image,
        });
    } else {
        let text = String::from_utf8_lossy(bytes);
        let frame_count = text
            .matches("duration")
            .count()
            .max(text.matches("rect:").count());
        report.sprite_animation = Some(ProbeSpriteAnimFacts {
            format: "flipbook.ron".into(),
            frame_count,
            tag_count: 0,
            clip_names: Vec::new(),
            sheet_image: None,
        });
    }
    report
}

fn probe_animation_ron(bytes: &[u8], format: &str, mut report: ProbeReport) -> ProbeReport {
    let Ok(text) = std::str::from_utf8(bytes) else {
        failure(
            &mut report,
            ProbeStatus::InvalidInput,
            "nara.probe.invalid_utf8",
            "Animation RON asset is not valid UTF-8",
        );
        return report;
    };
    let mut summary = BTreeMap::new();
    summary.insert("lines".into(), text.lines().count());
    if format == "animgraph.ron" {
        summary.insert("states_approx".into(), text.matches("state").count());
        summary.insert(
            "transitions_approx".into(),
            text.matches("transition").count(),
        );
    } else if format == "timeline.ron" {
        summary.insert("tracks_approx".into(), text.matches("track").count());
    } else {
        summary.insert("tracks_approx".into(), text.matches("keyframes").count());
    }
    report.animation = Some(ProbeAnimationFacts {
        format: format.into(),
        summary,
    });
    report
}
