use super::*;

use nara_cook::process::IsolatedRun;
use serde_json::json;
use worker::{bounded_report_line, finish_probe};

#[test]
fn worker_requires_success_and_matching_protocol_and_path() {
    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;
    #[cfg(windows)]
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "hero.glb".into(),
        project_root: None,
        limits: ProbeLimits::DEFAULT,
    };
    let finish = |report: &ProbeReport, status| {
        finish_probe(
            &request,
            empty_report(&request.path, "unknown"),
            IsolatedRun {
                status,
                stdout: bounded_report_line(report.clone(), request.limits.max_report_bytes)
                    .unwrap(),
                stderr: vec![],
                breach: None,
                peak_memory_bytes: None,
                cpu_time_ms: None,
            },
        )
    };
    let success = Some(ExitStatus::default());
    let mut report = empty_report(&request.path, "glb");
    assert_eq!(finish(&report, success), report);
    assert_eq!(finish(&report, None).status, ProbeStatus::Error);
    assert_eq!(
        finish(&report, Some(ExitStatus::from_raw(256))).status,
        ProbeStatus::Error
    );
    report.protocol_version += 1;
    assert_eq!(finish(&report, success).status, ProbeStatus::Error);
    report.protocol_version = PROBE_PROTOCOL_VERSION;
    report.path = "other.glb".into();
    let rejected = finish(&report, success);
    assert_eq!(rejected.status, ProbeStatus::Error);
    assert_eq!(rejected.path, request.path);
}

#[test]
fn report_budget_counts_the_final_newline_at_every_level() {
    let mut report = empty_report("hero.glb", "glb");
    report.model = Some(ProbeModelFacts {
        material_names: vec!["material".repeat(8); 128],
        ..Default::default()
    });
    let full = serde_json::to_vec(&report).unwrap().len() + 1;
    let check = |cap| {
        let bytes = bounded_report_line(report.clone(), cap).unwrap();
        assert!(bytes.len() <= cap);
        assert_eq!(bytes.last(), Some(&b'\n'));
        let parsed: ProbeReport = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.path, report.path);
        (parsed, bytes.len())
    };
    assert_eq!(check(full), (report.clone(), full));
    let (reduced, reduced_len) = check(full - 1);
    assert_eq!(reduced.status, ProbeStatus::ResourceLimit);
    assert_eq!(reduced.model.unwrap().material_names.len(), 32);
    assert_eq!(reduced.limit_breach.unwrap().observed, Some(full as u64));
    assert!(check(reduced_len).0.model.is_some());
    let (minimal, _) = check(reduced_len - 1);
    assert!(minimal.model.is_none());
    assert_eq!(
        minimal.limit_breach.unwrap().kind,
        ProbeLimitKind::ReportBytes
    );
    let (_, minimum) = check(400);
    assert_eq!(check(minimum).1, minimum);
    for cap in [minimum - 1, 1, 0] {
        assert_eq!(
            bounded_report_line(report.clone(), cap).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[test]
fn probe_capabilities_distinguish_shared_importers_and_external_formats() {
    use ProbeCapability as Probe;
    for (path, expected) in [
        ("hero.VRM", None),
        ("hero.OBJ", Some(Probe::Mesh("obj"))),
        ("hero.GLB", Some(Probe::Gltf { binary: true })),
        ("hero.gltf", Some(Probe::Gltf { binary: false })),
        ("image.KTX2", Some(Probe::Image)),
        ("lib.wgsl", None),
        ("lib.wesl", None),
        ("a.shadergraph.ron", Some(Probe::Graph)),
        ("a.csv", None),
    ] {
        assert_eq!(
            capability(classify_authoring_filename(path)),
            expected,
            "{path}"
        );
        assert_eq!(is_probable_media_path(path), expected.is_some(), "{path}");
    }
}

#[test]
fn animation_probes_accept_the_exact_byte_limit_and_report_the_first_excess_byte() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["walk.flipbook.ron", "walk.anim.ron"] {
        let path = dir.path().join(name);
        let request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits {
                max_gltf_json_bytes: 2,
                ..ProbeLimits::DEFAULT
            },
        };
        fs::write(&path, b"()").unwrap();
        assert_eq!(probe_asset_in_process(&request).status, ProbeStatus::Ok);
        fs::write(&path, b"() ").unwrap();
        let report = probe_asset_in_process(&request);
        assert_eq!(report.status, ProbeStatus::ResourceLimit);
        let breach = report.limit_breach.unwrap();
        assert_eq!(breach.kind, ProbeLimitKind::GltfJsonBytes);
        assert_eq!((breach.limit, breach.observed), (2, Some(3)));
    }
}

#[test]
fn png_decompression_bomb_header_is_rejected_before_decode() {
    let dir = tempfile::tempdir().unwrap();
    let bomb = dir.path().join("bomb.png");
    // Valid PNG signature + IHDR claiming 20000x20000 (400M texels) in a 33-byte file.
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&20_000u32.to_be_bytes());
    bytes.extend_from_slice(&20_000u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&0u32.to_be_bytes());
    fs::write(&bomb, &bytes).unwrap();

    let report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: bomb.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(report.status, ProbeStatus::ResourceLimit);
    assert_eq!(
        report.limit_breach.as_ref().map(|b| b.kind),
        Some(ProbeLimitKind::ImageDimension)
    );
    let img = report.image.expect("partial header facts preserved");
    assert_eq!(
        (img.width, img.height, img.texels),
        (20_000, 20_000, 400_000_000)
    );
}

#[test]
fn gltf_json_depth_bomb_is_blocked_without_stack_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep.gltf");
    let depth = 128usize;
    let payload = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    fs::write(&path, payload).unwrap();

    let report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(report.status, ProbeStatus::ResourceLimit);
    assert_eq!(
        report.limit_breach.as_ref().map(|b| b.kind),
        Some(ProbeLimitKind::GltfJsonDepth)
    );
}

#[test]
fn gltf_rigged_clip_probe_extracts_skeleton_root_motion_and_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hero.gltf");
    let doc = json!({
        "asset": { "version": "2.0" },
        "scenes": [{ "nodes": [0] }],
        "nodes": [
            { "name": "Hips", "children": [1] },
            { "name": "Spine" }
        ],
        "skins": [{ "name": "HeroRig", "joints": [0, 1] }],
        "accessors": [
            { "type": "SCALAR", "count": 4, "min": [0.0], "max": [1.25] },
            { "type": "VEC3", "count": 4, "min": [-0.5, 0.0, -0.5], "max": [0.5, 1.8, 0.5] },
            { "type": "SCALAR", "count": 0, "min": [-1.0], "max": [1.0] }
        ],
        "meshes": [{
            "primitives": [{ "attributes": { "POSITION": 1 } }]
        }],
        "animations": [{
            "name": "Walk",
            "samplers": [
                { "input": 0, "output": 1, "interpolation": "LINEAR" },
                { "input": 2, "output": 1, "interpolation": "CUBICSPLINE" }
            ],
            "channels": [
                { "sampler": 0, "target": { "node": 0, "path": "translation" } },
                { "sampler": 1, "target": { "node": 99, "path": "rotation" } }
            ]
        }]
    });
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

    let report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(report.status, ProbeStatus::Ok);
    let model = report.model.expect("model facts");
    assert_eq!(model.skeletons.len(), 1);
    assert_eq!(model.skeletons[0].root_joint.as_deref(), Some("Hips"));
    assert_eq!(model.clips.len(), 1);
    assert!(model.clips[0].has_root_motion);
    assert!((model.clips[0].duration_seconds - 1.25).abs() < 1e-4);
    assert!(
        model.animation_preflight_issues.len() >= 2,
        "expected preflight catches for zero keyframes / negative min / out-of-range node: {:?}",
        model.animation_preflight_issues
    );
}

#[test]
fn empty_scene_excludes_unreferenced_meshes_and_explicit_root_must_exist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty.gltf");
    let mut doc = json!({"asset":{"version":"2.0"},
        "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
        "accessors":[{"type":"VEC3","componentType":5126,"count":3,"min":[0,0,0],"max":[1,1,1]}]});
    let mut request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_str().unwrap().into(),
        project_root: None,
        limits: Default::default(),
    };
    fs::write(&path, doc.to_string()).unwrap();
    assert!(
        probe_asset_in_process(&request)
            .model
            .unwrap()
            .rest_bounds
            .is_some()
    );
    doc["scenes"] = json!([{"nodes":[]}]);
    fs::write(&path, doc.to_string()).unwrap();
    assert!(
        probe_asset_in_process(&request)
            .model
            .unwrap()
            .rest_bounds
            .is_none()
    );
    doc["nodes"] = json!([{}]);
    doc["scenes"] = json!([{"nodes":[0]}]);
    fs::write(&path, doc.to_string()).unwrap();
    assert!(
        probe_asset_in_process(&request)
            .model
            .unwrap()
            .rest_bounds
            .is_none()
    );
    for root in [dir.path().join("missing"), path] {
        request.project_root = Some(root.to_str().unwrap().into());
        let report = probe_asset_in_process(&request);
        assert_eq!(report.status, ProbeStatus::InvalidInput);
        assert_eq!(
            report.diagnostics[0].code,
            "nara.probe.invalid_project_root"
        );
    }
}

#[test]
fn rejects_inconsistent_glb_headers_chunks_and_padding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invalid.glb");
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_str().unwrap().into(),
        project_root: None,
        limits: Default::default(),
    };
    let mut doc = json!({"asset":{"version":"2.0"},"buffers":[{"byteLength":1}]})
        .to_string()
        .into_bytes();
    doc.resize(doc.len().next_multiple_of(4), b' ');
    let chunk = 20 + doc.len();
    let total = (chunk + 12) as u32;
    let mut valid = b"glTF".to_vec();
    valid.extend(2u32.to_le_bytes());
    valid.extend(total.to_le_bytes());
    valid.extend((doc.len() as u32).to_le_bytes());
    valid.extend(b"JSON");
    valid.extend(&doc);
    valid.extend(4u32.to_le_bytes());
    valid.extend(b"BIN\0\x01\0\0\0");
    fs::write(&path, &valid).unwrap();
    assert_eq!(probe_asset_in_process(&request).status, ProbeStatus::Ok);
    let reject = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        let report = probe_asset_in_process(&request);
        assert_eq!(report.status, ProbeStatus::InvalidInput);
        assert_eq!(report.diagnostics[0].code, "nara.probe.invalid_glb");
    };
    for (at, n) in [
        (8, total + 4),
        (8, total - 4),
        (12, doc.len() as u32 - 1),
        (12, u32::MAX - 3),
        (chunk, 8),
        (chunk, 3),
        (chunk, 0),
        (chunk + 8, 257),
    ] {
        let mut bytes = valid.clone();
        bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
        reject(&bytes);
    }
    for end in [chunk, chunk + 4, chunk + 8] {
        let mut bytes = valid[..end].to_vec();
        bytes[8..12].copy_from_slice(&(end as u32).to_le_bytes());
        reject(&bytes);
    }
}

#[test]
fn glb_samples_interleaved_geometry_rig_and_animation_without_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hero.glb");
    let doc = json!({
        "asset":{"version":"2.0"},"scenes":[{"nodes":[0]}],"scene":0,
        "nodes":[{"name":"mixamorig:Hips","children":[1],"translation":[2,3,4]},
        {"name":"mixamorig:Spine","mesh":0,"rotation":[0,0,1,0]}],
        "skins":[{"joints":[0,1]}],"buffers":[{"byteLength":100}],
        "bufferViews":[{"buffer":0,"byteLength":60,"byteStride":20},
            {"buffer":0,"byteOffset":60,"byteLength":6},
            {"buffer":0,"byteOffset":68,"byteLength":8},
            {"buffer":0,"byteOffset":76,"byteLength":24}],
        "accessors":[
            {"bufferView":0,"type":"VEC3","componentType":5126,"count":3,"min":[0,0,0],"max":[1,4,0]},
            {"bufferView":0,"byteOffset":12,"type":"VEC2","componentType":5126,"count":3},
            {"bufferView":1,"type":"SCALAR","componentType":5123,"count":3},
            {"bufferView":2,"type":"SCALAR","componentType":5126,"count":2},
            {"bufferView":3,"type":"VEC3","componentType":5126,"count":2}],
        "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"indices":2},
            {"attributes":{"POSITION":0}}]}],
        "animations":[{"name":"walk","channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}],
            "samplers":[{"input":3,"output":4}]}]
    });
    let mut header = serde_json::to_vec(&doc).unwrap();
    header.resize(header.len().next_multiple_of(4), b' ');
    let mut bin = Vec::new();
    for v in [
        0f32, 0., 0., 0., 0., 1., 0., 0., 0.5, 0., 0., 4., 0., 1., 0.,
    ] {
        bin.extend(v.to_le_bytes());
    }
    bin.extend([0, 0, 1, 0, 2, 0, 0, 0]);
    for v in [0f32, 1.25, 0., 0., 0., 1., 0., 0.] {
        bin.extend(v.to_le_bytes());
    }
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(((28 + header.len() + bin.len()) as u32).to_le_bytes());
    bytes.extend((header.len() as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(header);
    bytes.extend((bin.len() as u32).to_le_bytes());
    bytes.extend(b"BIN\0");
    bytes.extend(bin);
    fs::write(&path, &bytes).unwrap();
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_str().unwrap().to_owned(),
        project_root: Some(dir.path().to_str().unwrap().to_owned()),
        limits: Default::default(),
    };
    let report = probe_asset_in_process(&request);
    assert_eq!(report.status, ProbeStatus::Ok);
    let m = report.model.as_ref().unwrap();
    assert_eq!(m.rest_bounds, Some([[1., -1., 4.], [2., 3., 4.]]));
    assert_eq!(m.lod0_triangles, 2);
    assert_eq!(m.missing_base_color_textures, 2);
    assert_eq!(m.duplicate_geometry_groups, 1);
    assert_eq!(m.degenerate_uv_triangles, 1);
    assert_eq!(m.missing_texcoord_primitives, 1);
    assert_eq!(m.unchecked_primitives, 0);
    let rig = &m.skeletons[0];
    assert_eq!(rig.rig_convention.as_deref(), Some("mixamo"));
    assert_eq!(rig.matched_humanoid_bones, ["Hips", "Spine"]);
    assert!(rig.missing_core_humanoid_bones.iter().any(|b| b == "Head"));
    assert_eq!(m.clips[0].duration_seconds, 1.25);
    assert!(m.clips[0].has_root_motion);
    let fit = m.recommended_placement.as_ref().unwrap();
    assert_eq!(fit.uniform_scale, 0.45);
    assert_eq!(fit.fitted_min[1], 0.);
    let plan = build_asset_plan(&report, None);
    assert_eq!(plan["placement"], json!(fit));
    let wire = serde_json::to_value(&report).unwrap();
    let clip = &wire["model"]["clips"][0];
    assert_eq!(clip["duration_seconds"], 1.25);
    assert!(clip.get("duration_secs").is_none());
    assert_eq!(serde_json::from_value::<ProbeReport>(wire).unwrap(), report);
    let mut limited = request.clone();
    limited.limits.max_decoded_buffer_bytes = 99;
    assert_eq!(
        probe_asset_in_process(&limited).status,
        ProbeStatus::ResourceLimit
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn gltf_only_inspects_bounded_companions_and_never_fits_cyclic_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("assets");
    fs::create_dir(&root).unwrap();
    let path = root.join("mesh.gltf");
    fs::write(root.join("mesh.bin"), [0; 36]).unwrap();
    fs::write(dir.path().join("outside.bin"), [0; 36]).unwrap();
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.to_string_lossy().into_owned(),
        project_root: Some(root.to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    };
    let mut doc = json!({
        "asset": {"version": "2.0"}, "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}], "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3", "count": 3,
            "min": [0,0,0], "max": [0,0,0]}],
        "bufferViews": [{"buffer": 0, "byteLength": 36}],
        "buffers": [{"byteLength": 36}]
    });
    let inspect = |doc: &Value| {
        fs::write(&path, doc.to_string()).unwrap();
        probe_asset_in_process(&request).model.unwrap()
    };
    for (uri, unchecked) in [
        ("mesh.bin", 0),
        (
            "data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            0,
        ),
        ("../outside.bin", 1),
    ] {
        doc["buffers"][0]["uri"] = json!(uri);
        let model = inspect(&doc);
        assert_eq!(model.unchecked_primitives, unchecked);
        assert_eq!(model.recommended_placement.unwrap().uniform_scale, 1.);
        assert!(gltf::placement(model.rest_bounds.unwrap(), Some(1.8)).is_none());
    }
    doc["nodes"][0]["children"] = json!([0]);
    assert!(inspect(&doc).rest_bounds.is_none());
}

#[test]
fn gltf_vertex_limit_and_exact_boundary_behave_honestly() {
    let dir = tempfile::tempdir().unwrap();
    let make = |name: &str, verts: u64| {
        let p = dir.path().join(name);
        let doc = json!({
            "asset": { "version": "2.0" },
            "accessors": [{ "type": "VEC3", "count": verts }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }]
        });
        fs::write(&p, serde_json::to_vec(&doc).unwrap()).unwrap();
        p
    };
    let ok_path = make("boundary.gltf", ProbeLimits::DEFAULT.max_gltf_vertices);
    let ok_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: ok_path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(ok_report.status, ProbeStatus::Ok);

    let bomb_path = make("over.gltf", ProbeLimits::DEFAULT.max_gltf_vertices + 1);
    let bomb_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: bomb_path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(bomb_report.status, ProbeStatus::ResourceLimit);
    assert_eq!(
        bomb_report.limit_breach.as_ref().map(|b| b.kind),
        Some(ProbeLimitKind::GltfVertices)
    );
}

#[test]
fn probes_radiance_hdr_and_openexr_headers_and_catches_dimension_bombs() {
    let dir = tempfile::tempdir().unwrap();
    assert!(is_probable_media_path("sky.hdr"));
    assert!(is_probable_media_path("studio.exr"));

    let hdr_path = dir.path().join("sky.hdr");
    fs::write(
        &hdr_path,
        b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 512 +X 1024\n",
    )
    .unwrap();
    let hdr_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: hdr_path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(hdr_report.status, ProbeStatus::Ok);
    assert_eq!(hdr_report.detected_kind, "nara.hdr-image");
    let hdr_facts = hdr_report.image.unwrap();
    assert_eq!(hdr_facts.format, "hdr");
    assert_eq!((hdr_facts.width, hdr_facts.height), (1024, 512));

    let mut exr = vec![0x76, 0x2F, 0x31, 0x01];
    exr.extend_from_slice(&2u32.to_le_bytes());
    exr.extend_from_slice(b"displayWindow\0box2i\0");
    exr.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 511, 255] {
        exr.extend_from_slice(&v.to_le_bytes());
    }
    exr.extend_from_slice(b"dataWindow\0box2i\0");
    exr.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 511, 255] {
        exr.extend_from_slice(&v.to_le_bytes());
    }
    exr.push(0);
    let exr_path = dir.path().join("studio.exr");
    fs::write(&exr_path, &exr).unwrap();
    let exr_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: exr_path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(exr_report.status, ProbeStatus::Ok);
    assert_eq!(exr_report.detected_kind, "nara.hdr-image");
    let exr_facts = exr_report.image.unwrap();
    assert_eq!(exr_facts.format, "exr");
    assert_eq!((exr_facts.width, exr_facts.height), (512, 256));

    // Oversized dataWindow EXR triggers ResourceLimit.
    let mut exr_bomb = vec![0x76, 0x2F, 0x31, 0x01];
    exr_bomb.extend_from_slice(&2u32.to_le_bytes());
    exr_bomb.extend_from_slice(b"displayWindow\0box2i\0");
    exr_bomb.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 7, 3] {
        exr_bomb.extend_from_slice(&v.to_le_bytes());
    }
    exr_bomb.extend_from_slice(b"dataWindow\0box2i\0");
    exr_bomb.extend_from_slice(&16i32.to_le_bytes());
    for v in [0i32, 0, 20_000, 10_000] {
        exr_bomb.extend_from_slice(&v.to_le_bytes());
    }
    exr_bomb.push(0);
    let bomb_path = dir.path().join("bomb.exr");
    fs::write(&bomb_path, &exr_bomb).unwrap();
    let bomb_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: bomb_path.to_string_lossy().into_owned(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(bomb_report.status, ProbeStatus::ResourceLimit);
    assert_eq!(
        bomb_report.limit_breach.as_ref().map(|b| b.kind),
        Some(ProbeLimitKind::ImageDimension)
    );
}

#[test]
fn canonical_verbatim_root_resolves_nested_targets_and_gltf_companions() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().join("assets").join("models");
    let textures = models.join("textures");
    let buffers = models.join("buffers");
    fs::create_dir_all(&textures).unwrap();
    fs::create_dir_all(&buffers).unwrap();

    // Write a tiny valid 1x1 PNG companion and a 3-vertex binary buffer (36 bytes)
    // plus a 2-keyframe translation animation buffer (24 + 8 = 32 bytes) so Buffers::read
    // exercises external nested URI loading under a CanonicalPath verbatim root.
    let mut buffer_bytes = Vec::new();
    for pos in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for c in pos {
            buffer_bytes.extend_from_slice(&c.to_le_bytes());
        }
    }
    for t in [0.0f32, 1.0] {
        buffer_bytes.extend_from_slice(&t.to_le_bytes());
    }
    for tr in [[0.0f32, 0.0, 0.0], [0.0, 2.0, 0.0]] {
        for c in tr {
            buffer_bytes.extend_from_slice(&c.to_le_bytes());
        }
    }
    let bin_path = buffers.join("mesh.bin");
    fs::write(&bin_path, &buffer_bytes).unwrap();
    let tex_path = textures.join("albedo.png");
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    fs::write(&tex_path, &png_bytes).unwrap();

    let gltf_json = json!({
        "asset": { "version": "2.0" },
        "buffers": [{ "uri": "buffers/mesh.bin", "byteLength": buffer_bytes.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 36, "byteLength": 8 },
            { "buffer": 0, "byteOffset": 44, "byteLength": 24 }
        ],
        "accessors": [
            {
                "bufferView": 0,
                "componentType": 5126,
                "count": 3,
                "type": "VEC3",
                "min": [0.0, 0.0, 0.0],
                "max": [1.0, 1.0, 0.0]
            },
            {
                "bufferView": 1,
                "componentType": 5126,
                "count": 2,
                "type": "SCALAR",
                "min": [0.0],
                "max": [1.0]
            },
            {
                "bufferView": 2,
                "componentType": 5126,
                "count": 2,
                "type": "VEC3"
            }
        ],
        "images": [{ "uri": "textures/albedo.png" }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
        "nodes": [{ "name": "Root", "mesh": 0 }],
        "skins": [{ "joints": [0] }],
        "animations": [{
            "name": "Move",
            "samplers": [{ "input": 1, "output": 2 }],
            "channels": [{ "sampler": 0, "target": { "node": 0, "path": "translation" } }]
        }]
    });
    let gltf_path = models.join("hero.gltf");
    fs::write(&gltf_path, serde_json::to_vec(&gltf_json).unwrap()).unwrap();
    let glb_path = models.join("hero.glb");
    fs::write(&glb_path, b"glTF").unwrap();

    let canonical_root = CanonicalPath::resolve_existing(dir.path()).unwrap();
    let resolved_glb =
        resolve_probe_target(canonical_root.as_path(), "models/hero.glb", Some("assets"));
    assert!(
        CanonicalPath::resolve_existing(&resolved_glb)
            .unwrap()
            .same_as(&CanonicalPath::resolve_existing(&glb_path).unwrap())
    );

    let resolved_gltf =
        resolve_probe_target(canonical_root.as_path(), "models/hero.gltf", Some("assets"));
    let canonical_gltf = CanonicalPath::resolve_existing(&resolved_gltf).unwrap();
    let report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: canonical_gltf.as_path().to_string_lossy().into_owned(),
        project_root: Some(canonical_root.as_path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(report.status, ProbeStatus::Ok, "{:?}", report.diagnostics);
    assert!(
        report
            .diagnostics
            .iter()
            .all(|d| d.code != "nara.probe.unsafe_companion_uri"),
        "{:?}",
        report.diagnostics
    );
    // Main .gltf + buffers/mesh.bin + textures/albedo.png = 3 files in closure.
    assert_eq!(report.closure_files, 3);
    let model = report.model.expect("model facts");
    assert_eq!(model.vertex_count, 3);
    assert_eq!(model.clips.len(), 1);
    assert!((model.clips[0].duration_seconds - 1.0).abs() < 1e-4);
    assert!(model.clips[0].has_root_motion);

    // Relative request.path against a verbatim project_root must also succeed.
    let relative_report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "assets/models/hero.gltf".into(),
        project_root: Some(canonical_root.as_path().to_string_lossy().into_owned()),
        limits: ProbeLimits::DEFAULT,
    });
    assert_eq!(
        relative_report.status,
        ProbeStatus::Ok,
        "{:?}",
        relative_report.diagnostics
    );
    assert_eq!(relative_report.closure_files, 3);
}

#[test]
fn oversized_worker_budgets_are_rejected_before_launch() {
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "asset.png".into(),
        project_root: None,
        limits: ProbeLimits {
            max_report_bytes: usize::MAX,
            ..ProbeLimits::DEFAULT
        },
    };
    let report = run_isolated_probe(Path::new("unused"), &[], &request, || {
        panic!("unexpected launch")
    });
    assert_eq!(report.status, ProbeStatus::InvalidInput);
    assert_eq!(report.diagnostics[0].code, "nara.probe.invalid_request");
}

#[cfg(unix)]
#[test]
fn supervisor_enforces_wall_clock_and_both_pipe_budgets() {
    let root = tempfile::tempdir().unwrap();
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "asset.png".into(),
        project_root: Some(root.path().to_string_lossy().into_owned()),
        limits: ProbeLimits {
            worker_wall_secs: 1,
            max_report_bytes: 1024,
            ..ProbeLimits::DEFAULT
        },
    };
    let shell = PathBuf::from("/bin/sh");
    for (script, kind) in [
        (
            "while :; do printf '1234567890'; done",
            ProbeLimitKind::ReportBytes,
        ),
        (
            "while :; do printf '1234567890' >&2; done",
            ProbeLimitKind::ReportBytes,
        ),
        ("while :; do :; done", ProbeLimitKind::WorkerWallTime),
    ] {
        let report = run_isolated_probe(&shell, &["-c".into(), script.into()], &request, || false);
        assert_eq!(report.status, ProbeStatus::ResourceLimit, "{report:?}");
        assert_eq!(report.limit_breach.unwrap().kind, kind);
    }
}

#[test]
fn repeated_joint_names_cannot_amplify_a_small_model_past_the_report_budget() {
    let dir = tempfile::tempdir().unwrap();
    let doc = json!({"nodes":[{"name":"x".repeat(256)}],"skins":[{"joints":vec![0;32]}]});
    fs::write(dir.path().join("hero.gltf"), doc.to_string()).unwrap();
    let report = probe_asset_in_process(&ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "hero.gltf".into(),
        project_root: Some(dir.path().to_string_lossy().into_owned()),
        limits: ProbeLimits {
            max_report_bytes: 1024,
            ..ProbeLimits::DEFAULT
        },
    });
    assert_eq!(report.model.unwrap().node_count, 1);
    assert_eq!(
        report.limit_breach.unwrap().kind,
        ProbeLimitKind::ReportBytes
    );
}

#[test]
fn closure_budgets_count_the_main_file_and_only_existing_companions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hero.gltf");
    let mut request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: "hero.gltf".into(),
        project_root: Some(dir.path().to_str().unwrap().into()),
        limits: ProbeLimits::DEFAULT,
    };
    fs::write(&path, b"{}").unwrap();
    request.limits.max_closure_bytes = 1;
    assert_eq!(
        probe_asset_in_process(&request).limit_breach.unwrap().kind,
        ProbeLimitKind::ClosureBytes
    );
    request.limits = ProbeLimits {
        max_closure_files: 0,
        ..ProbeLimits::DEFAULT
    };
    assert_eq!(
        probe_asset_in_process(&request).limit_breach.unwrap().kind,
        ProbeLimitKind::ClosureFiles
    );
    request.limits.max_closure_files = 1;
    fs::write(
        &path,
        json!({"nodes":[{}], "images":[{"uri":"missing.png"}]}).to_string(),
    )
    .unwrap();
    let report = probe_asset_in_process(&request);
    assert_eq!(report.status, ProbeStatus::Ok);
    assert_eq!(report.closure_files, 1);
    assert_eq!(report.model.unwrap().companion_uris, ["missing.png"]);
    fs::write(dir.path().join("missing.png"), b"image").unwrap();
    let report = probe_asset_in_process(&request);
    assert_eq!(
        report.limit_breach.unwrap().kind,
        ProbeLimitKind::ClosureFiles
    );
    assert_eq!(report.model.unwrap().node_count, 1);
    let images: Vec<_> = (0..=ProbeLimits::DEFAULT.max_closure_files)
        .map(|i| json!({"uri":format!("{i}.png")}))
        .collect();
    fs::write(path, json!({"nodes":[{}],"images":images}).to_string()).unwrap();
    let report = probe_asset_in_process(&request);
    assert_eq!(
        report.limit_breach.unwrap().kind,
        ProbeLimitKind::ClosureFiles
    );
    assert_eq!(report.model.unwrap().node_count, 1);
}

#[test]
fn small_nonzero_height_fits_and_stl_read_errors_are_reported() {
    let placement = gltf::placement([[0.; 3], [1., 1e-8, 1.]], Some(1.)).unwrap();
    assert_eq!(placement.uniform_scale, 1e8);
    assert_eq!(placement.fitted_max[1], 1.);
    let dir = tempfile::tempdir().unwrap();
    let report = probe_mesh_container(
        &dir.path().join("gone.stl"),
        "stl",
        &ProbeLimits::DEFAULT,
        empty_report("gone.stl", "stl"),
    );
    assert_eq!(report.status, ProbeStatus::Error);
    assert_eq!(report.diagnostics[0].code, "nara.probe.read_error");
}

#[cfg(unix)]
#[test]
fn isolated_relative_paths_match_in_process_probe() {
    if std::env::var_os("NARA_TEST_PROBE_CHILD").is_some() {
        println!();
        execute_probe_worker_stdio().unwrap();
        return;
    }
    // Strip libtest's progress lines, leaving the worker's single JSON line.
    let args = ["-c".into(), r#"NARA_TEST_PROBE_CHILD=1 "$1" --exact dev_session::probe::tests::isolated_relative_paths_match_in_process_probe --nocapture | /usr/bin/sed -n '/^{/p'"#.into(),
        "probe".into(), std::env::current_exe().unwrap().into_os_string()];
    for (root, path) in [
        (
            Some("tests/fixtures".to_owned()),
            "baozi_extended/pixel.png",
        ),
        (None, "tests/fixtures/baozi_extended/pixel.png"),
    ] {
        let mut request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.into(),
            project_root: root,
            limits: ProbeLimits::DEFAULT,
        };
        let expected = probe_asset_in_process(&request);
        assert_eq!(expected.status, ProbeStatus::Ok);
        let isolated = run_isolated_probe(Path::new("/bin/sh"), &args, &request, || false);
        assert_eq!(isolated, expected);
        request.limits.worker_wall_secs = 0;
        assert_eq!(
            run_isolated_probe(Path::new("unused"), &[], &request, || panic!()),
            probe_asset_in_process(&request)
        );
        assert_eq!(
            probe_asset_in_process(&request).status,
            ProbeStatus::InvalidInput
        );
    }
}
