use super::*;

mod buffers;
pub(super) use buffers::{Buffers, glb_bin};

pub(super) fn default_height(model: &ProbeModelFacts) -> Option<f32> {
    model
        .skeletons
        .iter()
        .any(|s| {
            s.matched_humanoid_bones.len() >= 2
                && s.matched_humanoid_bones.iter().any(|b| b == "Hips")
        })
        .then_some(1.8)
}

pub(super) fn placement(
    [min, max]: [[f32; 3]; 2],
    height: Option<f32>,
) -> Option<ProbePlacementPlan> {
    // Mirror ModelPlacement3d::compute (FitHeight / Preserve + AlignMinYToZero).
    let size: [f32; 3] = std::array::from_fn(|i| max[i] - min[i]);
    if size.iter().any(|d| !d.is_finite() || *d < 0.) {
        return None;
    }
    let uniform_scale = match height {
        None => 1.,
        Some(h) if h.is_finite() && h > 0. && size[1] > f32::EPSILON => h / size[1],
        _ => return None,
    };
    let lo = min.map(|v| v * uniform_scale);
    let hi = max.map(|v| v * uniform_scale);
    let pivot_offset = [-(lo[0] + hi[0]) * 0.5, -lo[1], -(lo[2] + hi[2]) * 0.5];
    let fitted_min = std::array::from_fn(|i| lo[i] + pivot_offset[i]);
    let fitted_max = std::array::from_fn(|i| hi[i] + pivot_offset[i]);
    if fitted_min.iter().chain(&fitted_max).any(|v| !v.is_finite()) {
        return None;
    }
    Some(ProbePlacementPlan {
        uniform_scale,
        pivot_offset,
        fitted_min,
        fitted_max,
    })
}

pub(super) fn rig(joints: &[ProbeJointNode]) -> (Option<String>, Vec<String>, Vec<String>) {
    const CORE: [(&str, &str); 16] = [
        ("Hips", "pelvis"),
        ("Spine", "spine01"),
        ("Neck", "neck01"),
        ("Head", "head"),
        ("LeftArm", "upperarml"),
        ("RightArm", "upperarmr"),
        ("LeftForeArm", "lowerarml"),
        ("RightForeArm", "lowerarmr"),
        ("LeftHand", "handl"),
        ("RightHand", "handr"),
        ("LeftUpLeg", "thighl"),
        ("RightUpLeg", "thighr"),
        ("LeftLeg", "calfl"),
        ("RightLeg", "calfr"),
        ("LeftFoot", "footl"),
        ("RightFoot", "footr"),
    ];
    let mut names = BTreeSet::new();
    let mut mixamo = false;
    for name in joints.iter().filter_map(|j| j.name.as_ref()) {
        let name = name.to_ascii_lowercase();
        mixamo |= name.contains("mixamorig");
        let name = name.rsplit([':', '|']).next().unwrap_or_default();
        names.insert(
            name.trim_start_matches("mixamorig")
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>(),
        );
    }
    let mut matched = vec![];
    let mut missing = vec![];
    for (bone, alias) in CORE {
        if names.contains(&bone.to_ascii_lowercase()) || names.contains(alias) {
            matched.push(bone.to_owned());
        } else {
            missing.push(bone.to_owned());
        }
    }
    let convention = if mixamo {
        Some("mixamo")
    } else if names.contains("pelvis") && names.contains("spine01") {
        Some("unreal")
    } else if matched.len() >= 2 {
        Some("humanoid")
    } else {
        None
    };
    (convention.map(str::to_owned), matched, missing)
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}
fn index(v: &Value) -> Option<usize> {
    usize::try_from(v.as_u64()?).ok()
}
fn array<const N: usize>(v: &Value) -> Option<[f32; N]> {
    if v.as_array()?.len() != N {
        return None;
    }
    let mut out = [0.; N];
    for (i, x) in out.iter_mut().enumerate() {
        *x = v[i].as_f64()? as f32;
        if !x.is_finite() {
            return None;
        }
    }
    Some(out)
}
// Column-major glTF affine matrix, with the implicit homogeneous row omitted.
type Affine = [[f32; 3]; 4];
const IDENTITY: Affine = [[1., 0., 0.], [0., 1., 0.], [0., 0., 1.], [0.; 3]];
fn transform(m: Affine, [x, y, z]: [f32; 3], point: bool) -> [f32; 3] {
    std::array::from_fn(|i| {
        m[0][i] * x + m[1][i] * y + m[2][i] * z + if point { m[3][i] } else { 0. }
    })
}
fn local(node: &Value) -> Option<Affine> {
    if let Some(matrix) = node.get("matrix") {
        let m = array::<16>(matrix)?;
        if [m[3], m[7], m[11], m[15]] != [0., 0., 0., 1.] {
            return None;
        }
        return Some(std::array::from_fn(|i| {
            [m[4 * i], m[4 * i + 1], m[4 * i + 2]]
        }));
    }
    let [x, y, z, w] = node.get("rotation").map_or(Some([0., 0., 0., 1.]), array)?;
    if (x * x + y * y + z * z + w * w - 1.).abs() > 1e-4 {
        return None;
    }
    let [a, b, c] = node.get("scale").map_or(Some([1.; 3]), array)?;
    let t = node.get("translation").map_or(Some([0.; 3]), array)?;
    Some([
        [
            (1. - 2. * (y * y + z * z)) * a,
            2. * (x * y + w * z) * a,
            2. * (x * z - w * y) * a,
        ],
        [
            2. * (x * y - w * z) * b,
            (1. - 2. * (x * x + z * z)) * b,
            2. * (y * z + w * x) * b,
        ],
        [
            2. * (x * z + w * y) * c,
            2. * (y * z - w * x) * c,
            (1. - 2. * (x * x + y * y)) * c,
        ],
        t,
    ])
}

// Walk iteratively. A cycle or repeated child cannot expand the traversal unboundedly.
fn rest(
    doc: &Value,
    parents: &[Option<usize>],
    facts: &mut ProbeModelFacts,
) -> Option<[[f32; 3]; 2]> {
    let nodes = list(doc, "nodes");
    let meshes = list(doc, "meshes");
    let mut stack = Vec::new();
    if let Some(scene) = list(doc, "scenes").get(index(&doc["scene"]).unwrap_or(0)) {
        for node in list(scene, "nodes") {
            stack.push((index(node)?, IDENTITY));
        }
    } else {
        for (i, p) in parents.iter().enumerate() {
            if p.is_none() {
                stack.push((i, IDENTITY));
            }
        }
    }
    let mut seen = vec![false; nodes.len()];
    let mut hosts = Vec::new();
    while let Some((i, parent)) = stack.pop() {
        let node = nodes.get(i)?;
        if std::mem::replace(&mut seen[i], true) {
            return None;
        }
        let m = local(node)?;
        let pose: Affine = std::array::from_fn(|i| transform(parent, m[i], i == 3));
        if let Some(mesh) = node.get("mesh") {
            hosts.push((index(mesh)?, pose));
        }
        for child in list(node, "children") {
            stack.push((index(child)?, pose));
        }
        if stack.len() > nodes.len() {
            return None;
        }
    }
    if nodes.is_empty() && list(doc, "scenes").is_empty() {
        hosts.extend((0..meshes.len()).map(|i| (i, IDENTITY)));
    }
    let mut bounds: Option<[[f32; 3]; 2]> = None;
    let mut used = BTreeSet::new();
    let mut budget = 65536usize;
    let mut complete = true;
    for (mesh, pose) in hosts {
        let first = used.insert(mesh);
        for p in list(meshes.get(mesh)?, "primitives") {
            budget = budget.checked_sub(1)?;
            let acc = list(doc, "accessors").get(index(&p["attributes"]["POSITION"])?)?;
            if first {
                let count = index(&p["indices"])
                    .and_then(|i| list(doc, "accessors").get(i))
                    .unwrap_or(acc)["count"]
                    .as_u64()
                    .unwrap_or(0);
                facts.lod0_triangles =
                    facts
                        .lod0_triangles
                        .saturating_add(match p["mode"].as_u64().unwrap_or(4) {
                            4 => count / 3,
                            5 | 6 => count.saturating_sub(2),
                            _ => 0,
                        });
            }
            let Some((min, max)) =
                vec3_from_json(acc.get("min")).zip(vec3_from_json(acc.get("max")))
            else {
                complete = false;
                continue;
            };
            if (0..3).any(|i| min[i] > max[i]) {
                return None;
            }
            for bits in 0..8 {
                let corner =
                    std::array::from_fn(|i| if bits & (1 << i) == 0 { min[i] } else { max[i] });
                let p = transform(pose, corner, true);
                if !p.iter().all(|v| v.is_finite()) {
                    return None;
                }
                let [lo, hi] = bounds.get_or_insert([p, p]);
                for i in 0..3 {
                    lo[i] = lo[i].min(p[i]);
                    hi[i] = hi[i].max(p[i]);
                }
            }
        }
    }
    bounds.filter(|_| complete)
}

pub(super) fn inspect(
    doc: &Value,
    parents: &[Option<usize>],
    buffers: &Buffers<'_>,
    facts: &mut ProbeModelFacts,
) {
    facts.rest_bounds = rest(doc, parents, facts);
    facts.recommended_placement = facts
        .rest_bounds
        .and_then(|b| placement(b, default_height(facts)));
    let mut geometry = BTreeMap::new();
    for prim in list(doc, "meshes")
        .iter()
        .flat_map(|m| list(m, "primitives"))
    {
        let texture = index(&prim["material"])
            .and_then(|i| list(doc, "materials").get(i))
            .map(|m| &m["pbrMetallicRoughness"]["baseColorTexture"])
            .unwrap_or(&Value::Null);
        if index(&texture["index"])
            .and_then(|i| list(doc, "textures").get(i))
            .is_none()
        {
            facts.missing_base_color_textures += 1;
        }
        let set = index(&texture["extensions"]["KHR_texture_transform"]["texCoord"])
            .or_else(|| index(&texture["texCoord"]))
            .unwrap_or(0);
        let uv = index(&prim["attributes"][format!("TEXCOORD_{set}")]);
        if uv.is_none() {
            facts.missing_texcoord_primitives += 1;
        }
        if let Some((hash, degenerate)) = buffers.geometry(prim, uv) {
            let n = geometry.entry(hash).or_insert(0);
            *n += 1;
            if *n == 2 {
                facts.duplicate_geometry_groups += 1;
            }
            if let Some(bad) = degenerate {
                facts.degenerate_uv_triangles += bad;
            } else {
                facts.unchecked_primitives += 1;
            }
        } else {
            facts.unchecked_primitives += 1;
        }
    }
}
