use super::*;

const MAX_SKIN_JOINTS_RUNTIME: usize = 256;
fn invalid_glb(mut report: ProbeReport, reason: impl Into<String>) -> ProbeReport {
    failure(
        &mut report,
        ProbeStatus::InvalidInput,
        "nara.probe.invalid_glb",
        reason,
    );
    report
}

pub(super) fn probe_gltf_or_glb(
    path: &Path,
    request: &ProbeRequest,
    root: Option<CanonicalPath>,
    is_glb: bool,
    mut report: ProbeReport,
) -> ProbeReport {
    let limits = &request.limits;
    let mut budget = ModelBudget::new(request);
    let mut container = None;
    let json_bytes = if is_glb {
        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(error) => {
                failure(
                    &mut report,
                    ProbeStatus::Error,
                    "nara.probe.read_error",
                    format!("Could not open GLB: {error}"),
                );
                return report;
            }
        };
        let mut header = [0u8; 20];
        if let Err(error) = file.read_exact(&mut header) {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.invalid_glb",
                format!("Truncated GLB header: {error}"),
            );
            return report;
        }
        if &header[0..4] != b"glTF" {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.invalid_glb",
                "Invalid GLB magic bytes (expected 'glTF')",
            );
            return report;
        }
        let version = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let chunk_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        let chunk_type = &header[16..20];
        if version != 2 || chunk_type != b"JSON" {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.invalid_glb",
                format!("Unsupported GLB version ({version}) or non-JSON leading chunk"),
            );
            return report;
        }
        let total = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
        if total != report.file_bytes
            || !total.is_multiple_of(4)
            || !chunk_len.is_multiple_of(4)
            || (chunk_len as u64)
                .checked_add(20)
                .is_none_or(|end| end > total)
        {
            return invalid_glb(report, "Inconsistent GLB header or JSON chunk length");
        }
        if chunk_len > limits.max_gltf_json_bytes {
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonBytes,
                limits.max_gltf_json_bytes as u64,
                Some(chunk_len as u64),
                format!(
                    "GLB JSON chunk ({chunk_len} bytes) exceeds cap ({} bytes)",
                    limits.max_gltf_json_bytes
                ),
            );
        }
        let mut buf = vec![0u8; chunk_len];
        if let Err(error) = file.read_exact(&mut buf) {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.invalid_glb",
                format!("Truncated GLB JSON chunk: {error}"),
            );
            return report;
        }
        container = Some(file);
        buf
    } else {
        if report.file_bytes as usize > limits.max_gltf_json_bytes {
            let observed = report.file_bytes;
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonBytes,
                limits.max_gltf_json_bytes as u64,
                Some(observed),
                format!(
                    "glTF JSON file ({observed} bytes) exceeds cap ({} bytes)",
                    limits.max_gltf_json_bytes
                ),
            );
        }
        match read_prefix(path, limits.max_gltf_json_bytes + 1) {
            Ok(bytes) if bytes.len() > limits.max_gltf_json_bytes => {
                return fail_limit(
                    report,
                    ProbeLimitKind::GltfJsonBytes,
                    limits.max_gltf_json_bytes as u64,
                    Some(bytes.len() as u64),
                    "glTF JSON grew beyond the byte cap".into(),
                );
            }
            Ok(b) => b,
            Err(error) => {
                failure(
                    &mut report,
                    ProbeStatus::Error,
                    "nara.probe.read_error",
                    format!("Could not read glTF: {error}"),
                );
                return report;
            }
        }
    };

    if let Err(depth) = check_json_depth(&json_bytes, limits.max_gltf_json_depth) {
        return fail_limit(
            report,
            ProbeLimitKind::GltfJsonDepth,
            limits.max_gltf_json_depth as u64,
            Some(depth as u64),
            format!(
                "glTF JSON nesting depth ({depth}) exceeds cap ({})",
                limits.max_gltf_json_depth
            ),
        );
    }

    let doc: Value = match serde_json::from_slice(&json_bytes) {
        Ok(v) => v,
        Err(error) => {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.invalid_gltf_json",
                format!("Malformed glTF JSON: {error}"),
            );
            return report;
        }
    };

    let bin = match container {
        Some(file) => match gltf::glb_bin(file, &doc) {
            Ok(bin) => bin,
            Err(e) => return invalid_glb(report, e.to_string()),
        },
        None => None,
    };
    let gltf_version = doc
        .get("asset")
        .and_then(|a| a.get("version"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let scenes = doc.get("scenes").and_then(Value::as_array);
    let nodes = doc.get("nodes").and_then(Value::as_array);
    let meshes = doc.get("meshes").and_then(Value::as_array);
    let materials = doc.get("materials").and_then(Value::as_array);
    let textures = doc.get("textures").and_then(Value::as_array);
    let skins = doc.get("skins").and_then(Value::as_array);
    let accessors = doc.get("accessors").and_then(Value::as_array);
    let buffers = doc.get("buffers").and_then(Value::as_array);
    let images = doc.get("images").and_then(Value::as_array);
    let animations = doc.get("animations").and_then(Value::as_array);

    let node_count = nodes.map_or(0, Vec::len);
    let mesh_count = meshes.map_or(0, Vec::len);
    let mut facts = ProbeModelFacts {
        format: if is_glb { "glb".into() } else { "gltf".into() },
        gltf_version,
        scene_count: scenes.map_or(0, Vec::len),
        node_count,
        mesh_count,
        primitive_count: 0,
        material_count: materials.map_or(0, Vec::len),
        texture_count: textures.map_or(0, Vec::len),
        skin_count: skins.map_or(0, Vec::len),
        vertex_count: 0,
        index_count: 0,
        triangle_count: 0,
        bounds_min: None,
        bounds_max: None,
        skeletons: Vec::new(),
        clips: Vec::new(),
        material_names: materials
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(idx, m)| {
                m.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("material_{idx}"))
            })
            .collect(),
        companion_uris: Vec::new(),
        ..Default::default()
    };

    // Enforce node count before deep traversal.
    if node_count > limits.max_gltf_nodes {
        report.model = Some(facts);
        return fail_limit(
            report,
            ProbeLimitKind::GltfNodes,
            limits.max_gltf_nodes as u64,
            Some(node_count as u64),
            format!(
                "glTF node count ({node_count}) exceeds cap ({})",
                limits.max_gltf_nodes
            ),
        );
    }

    // Check companion closure (external buffers & images) strictly inside root.
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let root_canon = root.or_else(|| {
        CanonicalPath::resolve_existing(path)
            .ok()?
            .parent()
            .and_then(|parent| CanonicalPath::resolve_existing(parent).ok())
    });
    let mut seen_companions = BTreeSet::new();
    let mut decoded_buffer_bytes = 0u64;
    if let Some(buffers) = buffers {
        for buf in buffers {
            let declared = buf.get("byteLength").and_then(Value::as_u64).unwrap_or(0);
            decoded_buffer_bytes = decoded_buffer_bytes.saturating_add(declared);
            if let Some(uri) = buf.get("uri").and_then(Value::as_str)
                && !uri.starts_with("data:")
            {
                seen_companions.insert(uri.to_owned());
            }
        }
    }
    if let Some(images) = images {
        for img in images {
            if let Some(uri) = img.get("uri").and_then(Value::as_str)
                && !uri.starts_with("data:")
            {
                seen_companions.insert(uri.to_owned());
            }
        }
    }
    if seen_companions.len().saturating_add(1) > limits.max_closure_files {
        return fail_limit(
            report,
            ProbeLimitKind::ClosureFiles,
            limits.max_closure_files as u64,
            Some((seen_companions.len() + 1) as u64),
            "Too many distinct glTF companion URIs".into(),
        );
    }
    facts.companion_uris = seen_companions.iter().cloned().collect();
    for uri in &seen_companions {
        if is_unsafe_companion_uri(uri) {
            warning(
                &mut report,
                "nara.probe.unsafe_companion_uri",
                format!("Ignoring unsafe companion URI '{uri}'"),
            );
            continue;
        }
        let candidate = normalize_joined_path(base_dir, uri);
        if let (Some(root), Ok(canon)) = (&root_canon, CanonicalPath::resolve_existing(&candidate))
            && !root.contains(&canon)
        {
            warning(
                &mut report,
                "nara.probe.unsafe_companion_uri",
                format!("Companion '{uri}' escapes allowed root"),
            );
            continue;
        }
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
        {
            report.closure_files += 1;
            report.closure_bytes = report.closure_bytes.saturating_add(meta.len());
            if report.closure_bytes > limits.max_closure_bytes {
                let observed = report.closure_bytes;
                report.model = Some(facts);
                return fail_limit(
                    report,
                    ProbeLimitKind::ClosureBytes,
                    limits.max_closure_bytes,
                    Some(observed),
                    format!(
                        "Asset closure ({observed} bytes) exceeds cap ({} bytes)",
                        limits.max_closure_bytes
                    ),
                );
            }
        }
    }

    if decoded_buffer_bytes > limits.max_decoded_buffer_bytes {
        report.model = Some(facts);
        return fail_limit(
            report,
            ProbeLimitKind::DecodedBuffers,
            limits.max_decoded_buffer_bytes,
            Some(decoded_buffer_bytes),
            format!(
                "Declared glTF buffer bytes ({decoded_buffer_bytes}) exceed cap ({})",
                limits.max_decoded_buffer_bytes
            ),
        );
    }

    // Inspect meshes, primitives, vertices, indices, and conservative POSITION bounds.
    let accessor_count_at = |idx: usize| -> u64 {
        accessors
            .and_then(|arr| arr.get(idx))
            .and_then(|acc| acc.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let mut bounds_min = [f32::INFINITY; 3];
    let mut bounds_max = [f32::NEG_INFINITY; 3];
    let mut has_bounds = false;
    if let Some(meshes) = meshes {
        for mesh in meshes {
            let Some(prims) = mesh.get("primitives").and_then(Value::as_array) else {
                continue;
            };
            for prim in prims {
                facts.primitive_count += 1;
                if facts.primitive_count > limits.max_gltf_primitives {
                    let observed = facts.primitive_count as u64;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfPrimitives,
                        limits.max_gltf_primitives as u64,
                        Some(observed),
                        format!(
                            "glTF primitive count ({observed}) exceeds cap ({})",
                            limits.max_gltf_primitives
                        ),
                    );
                }
                let pos_idx = prim
                    .get("attributes")
                    .and_then(|a| a.get("POSITION"))
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let prim_verts = pos_idx.map_or(0, accessor_count_at);
                facts.vertex_count = facts.vertex_count.saturating_add(prim_verts);
                if facts.vertex_count > limits.max_gltf_vertices {
                    let observed = facts.vertex_count;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfVertices,
                        limits.max_gltf_vertices,
                        Some(observed),
                        format!(
                            "glTF vertex count ({observed}) exceeds cap ({})",
                            limits.max_gltf_vertices
                        ),
                    );
                }
                if let Some(acc) = pos_idx.and_then(|i| accessors.and_then(|a| a.get(i)))
                    && let (Some(mn), Some(mx)) = (
                        vec3_from_json(acc.get("min")),
                        vec3_from_json(acc.get("max")),
                    )
                {
                    for axis in 0..3 {
                        bounds_min[axis] = bounds_min[axis].min(mn[axis]);
                        bounds_max[axis] = bounds_max[axis].max(mx[axis]);
                    }
                    has_bounds = true;
                }
                let prim_indices = prim
                    .get("indices")
                    .and_then(Value::as_u64)
                    .map(|idx| accessor_count_at(idx as usize))
                    .unwrap_or(0);
                facts.index_count = facts.index_count.saturating_add(prim_indices);
                if facts.index_count > limits.max_gltf_indices {
                    let observed = facts.index_count;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfIndices,
                        limits.max_gltf_indices,
                        Some(observed),
                        format!(
                            "glTF index count ({observed}) exceeds cap ({})",
                            limits.max_gltf_indices
                        ),
                    );
                }
                let mode = prim.get("mode").and_then(Value::as_u64).unwrap_or(4);
                let count = if prim_indices > 0 {
                    prim_indices
                } else {
                    prim_verts
                };
                let tris = match mode {
                    4 => count / 3,
                    5 | 6 => count.saturating_sub(2),
                    _ => 0,
                };
                facts.triangle_count = facts.triangle_count.saturating_add(tris);
            }
        }
    }
    if has_bounds && bounds_min.iter().chain(&bounds_max).all(|v| v.is_finite()) {
        facts.bounds_min = Some(bounds_min);
        facts.bounds_max = Some(bounds_max);
    }

    // Build parent table for skeleton & root-motion inspection.
    let mut parent_of = vec![None; node_count];
    if let Some(nodes) = nodes {
        for (parent_idx, node) in nodes.iter().enumerate() {
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                for child in children {
                    if let Some(c) = child.as_u64().map(|v| v as usize)
                        && c < node_count
                    {
                        parent_of[c] = Some(parent_idx);
                    }
                }
            }
        }
    }

    let mut root_joint_nodes = BTreeSet::new();
    if let Some(skins) = skins {
        for (skin_idx, skin) in skins.iter().enumerate() {
            let joints_raw = skin.get("joints").and_then(Value::as_array);
            if !budget.charge(joints_raw.map_or(0, Vec::len)) {
                return budget.exceeded(report);
            }
            let joint_indices: Vec<usize> = joints_raw
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect();
            if joint_indices.len() > MAX_SKIN_JOINTS_RUNTIME {
                budget.issue(format!(
                    "skin[{skin_idx}] has {} joints, exceeding runtime skinning limit ({MAX_SKIN_JOINTS_RUNTIME})",
                    joint_indices.len()
                ));
            }
            let joint_set: BTreeSet<usize> = joint_indices.iter().copied().collect();
            let mut joints = Vec::with_capacity(joint_indices.len());
            let mut root_joint = None;
            for &j in &joint_indices {
                if j >= node_count {
                    budget.issue(format!(
                        "skin[{skin_idx}] references out-of-range joint node {j} (node_count={node_count})"
                    ));
                    continue;
                }
                let name = nodes
                    .and_then(|arr| arr.get(j))
                    .and_then(|n| n.get("name"))
                    .and_then(Value::as_str);
                if !budget.charge(name.map_or(0, str::len)) {
                    return budget.exceeded(report);
                }
                let name = name.map(str::to_owned);
                let parent_joint = parent_of[j].filter(|p| joint_set.contains(p));
                if parent_joint.is_none() {
                    root_joint_nodes.insert(j);
                    if root_joint.is_none() {
                        root_joint = name.clone().or_else(|| Some(format!("node_{j}")));
                    }
                }
                joints.push(ProbeJointNode {
                    node_index: j,
                    name,
                    parent_node_index: parent_joint,
                });
            }
            let (rig_convention, matched_humanoid_bones, missing_core_humanoid_bones) =
                gltf::rig(&joints);
            facts.skeletons.push(ProbeSkeletonFacts {
                rig_convention,
                matched_humanoid_bones,
                missing_core_humanoid_bones,
                name: skin.get("name").and_then(Value::as_str).map(str::to_owned),
                joint_count: joint_indices.len(),
                root_joint,
                joints,
            });
        }
    }

    let buffers = gltf::Buffers::read(path, &doc, bin, root_canon.as_deref(), limits);
    gltf::inspect(&doc, &parent_of, &buffers, &mut facts);
    // Bound work across channels, including repeated references to the same accessor.
    let mut motion_budget = 65_536;
    // Inspect animation clips, root motion, and animation.rs hard-fail preflight checks.
    if let Some(animations) = animations {
        for (clip_idx, anim) in animations.iter().enumerate() {
            let name = anim.get("name").and_then(Value::as_str).map(str::to_owned);
            let samplers = anim.get("samplers").and_then(Value::as_array);
            let channels = anim.get("channels").and_then(Value::as_array);
            let sampler_count = samplers.map_or(0, Vec::len);
            let channel_count = channels.map_or(0, Vec::len);
            let mut duration = 0.0f32;
            let mut has_root_motion = false;
            let mut targeted = BTreeSet::new();

            if let Some(samplers) = samplers {
                for (s_idx, sampler) in samplers.iter().enumerate() {
                    let input_idx = sampler
                        .get("input")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let output_idx = sampler
                        .get("output")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let interp = sampler
                        .get("interpolation")
                        .and_then(Value::as_str)
                        .unwrap_or("LINEAR");
                    if !matches!(interp, "LINEAR" | "STEP" | "CUBICSPLINE") {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] uses unsupported interpolation '{interp}'"
                        ));
                    }
                    let in_acc = input_idx.and_then(|i| accessors.and_then(|a| a.get(i)));
                    let out_acc = output_idx.and_then(|i| accessors.and_then(|a| a.get(i)));
                    let Some(in_acc) = in_acc else {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] references missing input accessor"
                        ));
                        continue;
                    };
                    let Some(out_acc) = out_acc else {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] references missing output accessor"
                        ));
                        continue;
                    };
                    if in_acc.get("type").and_then(Value::as_str) != Some("SCALAR") {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] input accessor is not SCALAR"
                        ));
                    }
                    let in_count = in_acc.get("count").and_then(Value::as_u64).unwrap_or(0);
                    let out_count = out_acc.get("count").and_then(Value::as_u64).unwrap_or(0);
                    if in_count == 0 {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] has zero keyframes"
                        ));
                    }
                    let expected_out = if interp == "CUBICSPLINE" {
                        in_count.saturating_mul(3)
                    } else {
                        in_count
                    };
                    if out_count < expected_out {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] output count ({out_count}) < expected ({expected_out}) for {interp}"
                        ));
                    }
                    if let Some(t) = buffers.end_time(in_acc) {
                        duration = duration.max(t);
                    } else if let Some(max_t) = in_acc
                        .get("max")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_f64)
                    {
                        if !(max_t as f32).is_finite() || max_t < 0.0 {
                            budget.issue(format!(
                                "animation[{clip_idx}].samplers[{s_idx}] has invalid max timestamp {max_t}"
                            ));
                        } else {
                            duration = duration.max(max_t as f32);
                        }
                    }
                    if let Some(min_t) = in_acc
                        .get("min")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_f64)
                        && (!min_t.is_finite() || min_t < 0.0)
                    {
                        budget.issue(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] has negative or non-finite min timestamp {min_t}"
                        ));
                    }
                }
            }

            if let Some(channels) = channels {
                for (c_idx, channel) in channels.iter().enumerate() {
                    let sampler_idx = channel
                        .get("sampler")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    if sampler_idx.is_none_or(|i| i >= sampler_count) {
                        budget.issue(format!(
                            "animation[{clip_idx}].channels[{c_idx}] references out-of-range sampler"
                        ));
                    }
                    if let Some(target) = channel.get("target") {
                        let node_idx = target
                            .get("node")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        let target_path = target.get("path").and_then(Value::as_str).unwrap_or("");
                        if let Some(n) = node_idx {
                            if n >= node_count {
                                budget.issue(format!(
                                    "animation[{clip_idx}].channels[{c_idx}] targets out-of-range node {n}"
                                ));
                            } else {
                                targeted.insert(n);
                                if target_path == "translation" && root_joint_nodes.contains(&n) {
                                    has_root_motion = has_root_motion
                                        || sampler_idx
                                            .and_then(|i| samplers?.get(i))
                                            .and_then(|sampler| {
                                                buffers.moves(sampler, &mut motion_budget)
                                            })
                                            .unwrap_or(true);
                                }
                            }
                        }
                    }
                }
            }

            facts.clips.push(ProbeClipFacts {
                name,
                channel_count,
                sampler_count,
                duration_seconds: duration,
                has_root_motion,
                targeted_nodes: targeted.len(),
            });
        }
    }

    budget.finish(report, facts)
}

pub(super) fn is_unsafe_companion_uri(uri: &str) -> bool {
    if uri.is_empty()
        || uri.contains("://")
        || uri.starts_with('/')
        || uri.starts_with('\\')
        || uri.contains(':')
    {
        return true;
    }
    Path::new(uri).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

pub(super) fn vec3_from_json(value: Option<&Value>) -> Option<[f32; 3]> {
    let arr = value?.as_array()?;
    if arr.len() < 3 {
        return None;
    }
    let x = arr[0].as_f64()? as f32;
    let y = arr[1].as_f64()? as f32;
    let z = arr[2].as_f64()? as f32;
    (x.is_finite() && y.is_finite() && z.is_finite()).then_some([x, y, z])
}
