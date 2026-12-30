//! Modular GridMap kit metadata and conservative boundary masks.
#![forbid(unsafe_code)]
use baozi::{
    Scene,
    scene::{AlphaMode, MetadataMap, MetadataValue, TopologyKind},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionMode {
    None,
    Col,
    ConvexCol,
    ColOnly,
    ConvexColOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CubeFace {
    PosX,
    NegX,
    PosY,
    NegY,
    PosZ,
    NegZ,
}
impl CubeFace {
    pub const ALL: [Self; 6] = [
        Self::PosX,
        Self::NegX,
        Self::PosY,
        Self::NegY,
        Self::PosZ,
        Self::NegZ,
    ];
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KitTriangle {
    pub vertices: [[f32; 3]; 3],
    pub opaque: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceOcclusionMask {
    pub cell: [u8; 3],
    pub face: CubeFace,
    pub coverage_out: u8,
    pub occlusion_in: u8,
}
#[derive(Clone, Debug, PartialEq)]
pub struct GridMapKitMetadata {
    pub name: String,
    pub collision: CollisionMode,
    pub footprint: [u8; 3],
    pub pivot_brush: [f32; 3],
    pub cover_edges: bool,
    pub nav_area: Option<String>,
    pub double_sided: bool,
    pub casts_shadow: bool,
    pub triangles: Vec<KitTriangle>,
    pub masks: Vec<FaceOcclusionMask>,
}
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum GridMapKitError {
    #[error("kit metadata field {0} is invalid")]
    InvalidField(&'static str),
    #[error("kit footprint must be within 1..=16")]
    InvalidFootprint,
    #[error("invalid glTF scene: {0}")]
    Gltf(String),
    #[error("kit metadata contains a non-finite value in {0}")]
    NonFinite(&'static str),
    #[error("mesh {0} contains malformed triangle data")]
    MalformedMesh(usize),
}
/// Read a self-contained glTF or GLB through Baozi, preserving extras and source names.
pub fn import_gridmap_kit(bytes: &[u8]) -> Result<Vec<GridMapKitMetadata>, GridMapKitError> {
    let report = baozi::Importer::default()
        .with_format_id("gltf")
        .read_bytes("kit.glb", bytes)
        .map_err(|e| GridMapKitError::Gltf(e.to_string()))?;
    extract_gridmap_kit_metadata(&report.scene)
}
fn extras(metadata: &MetadataMap) -> Result<&MetadataMap, GridMapKitError> {
    let root = match metadata.get("extras") {
        Some(MetadataValue::Map(v)) => v,
        None => metadata,
        _ => return Err(GridMapKitError::InvalidField("extras")),
    };
    match root.get("gridmap_kit") {
        Some(MetadataValue::Map(v)) => Ok(v),
        None => Ok(root),
        _ => Err(GridMapKitError::InvalidField("gridmap_kit")),
    }
}
/// Each rigid mesh placement is a separate piece. Node fields override mesh fields.
/// Collision precedence is node extras, node suffix, mesh extras, mesh suffix.
pub fn extract_gridmap_kit_metadata(
    scene: &Scene,
) -> Result<Vec<GridMapKitMetadata>, GridMapKitError> {
    scene
        .validate()
        .map_err(|e| GridMapKitError::Gltf(e.to_string()))?;
    let worlds = scene.compute_world_transforms_f64();
    let mut out = Vec::new();
    for (id, instance) in scene.mesh_instances_iter() {
        let node = &scene[instance.node];
        let mesh = &scene[instance.mesh];
        if instance.skin.is_some() || !mesh.morph_targets.is_empty() {
            return Err(GridMapKitError::InvalidField("rigid mesh"));
        }
        let node_meta = extras(&node.metadata)?;
        let mesh_meta = extras(&mesh.metadata)?;
        let collision = collision_field(node_meta)?
            .or_else(|| suffix_mode(node.name.as_deref().unwrap_or_default()))
            .or(collision_field(mesh_meta)?)
            .or_else(|| suffix_mode(mesh.name.as_deref().unwrap_or_default()))
            .unwrap_or(CollisionMode::None);
        let mut fields = mesh_meta.clone();
        fields.extend(node_meta.clone());
        let name = node
            .name
            .clone()
            .or_else(|| mesh.name.clone())
            .unwrap_or_else(|| format!("kit-{}", instance.mesh.index()));
        let template = read_metadata(&fields, name, collision)?;
        for matrix in scene.instance_transforms_f64(id, &worlds) {
            let mut kit = template.clone();
            for primitive in &mesh.primitives {
                if primitive.topology != TopologyKind::Triangles {
                    continue;
                }
                let opaque = !matches!(
                    collision,
                    CollisionMode::ColOnly | CollisionMode::ConvexColOnly
                ) && node.visible
                    && primitive
                        .material
                        .into_iter()
                        .chain(primitive.material_variants.iter().map(|p| p.1))
                        .all(|m| {
                            let mat = &scene[m];
                            mat.alpha_mode == AlphaMode::Opaque
                                && mat.transmission.is_none()
                                && mat.diffuse_transmission.is_none()
                        });
                for face in 0..primitive.face_count() {
                    let mut vertices = [[0.; 3]; 3];
                    for (corner, point) in vertices.iter_mut().enumerate() {
                        let index = primitive
                            .try_vertex_index(face * 3 + corner)
                            .ok_or(GridMapKitError::MalformedMesh(instance.mesh.index()))?;
                        let [x, y, z] = primitive.positions.get_f64(index);
                        *point = std::array::from_fn(|i| {
                            (matrix[0][i] * x
                                + matrix[1][i] * y
                                + matrix[2][i] * z
                                + matrix[3][i]
                                + f64::from(kit.pivot_brush[i])) as f32
                        });
                        if !point.iter().all(|p| p.is_finite()) {
                            return Err(GridMapKitError::NonFinite("mesh"));
                        }
                    }
                    kit.triangles.push(KitTriangle { vertices, opaque });
                }
            }
            kit.masks = bake_occlusion_masks(kit.footprint, &kit.triangles);
            out.push(kit);
        }
    }
    Ok(out)
}
fn collision_field(fields: &MetadataMap) -> Result<Option<CollisionMode>, GridMapKitError> {
    match fields.get("collision") {
        None => Ok(None),
        Some(MetadataValue::String(v)) if v == "none" => Ok(Some(CollisionMode::None)),
        Some(MetadataValue::String(v)) => suffix_mode(&format!("-{v}"))
            .map(Some)
            .ok_or(GridMapKitError::InvalidField("collision")),
        _ => Err(GridMapKitError::InvalidField("collision")),
    }
}
fn suffix_mode(name: &str) -> Option<CollisionMode> {
    let suffixes = [
        ("-convcolonly", CollisionMode::ConvexColOnly),
        ("-colonly", CollisionMode::ColOnly),
        ("-convcol", CollisionMode::ConvexCol),
        ("-col", CollisionMode::Col),
    ];
    suffixes
        .into_iter()
        .find_map(|(suffix, mode)| name.ends_with(suffix).then_some(mode))
}
fn read_metadata(
    map: &MetadataMap,
    name: String,
    collision: CollisionMode,
) -> Result<GridMapKitMetadata, GridMapKitError> {
    let footprint = match map.get("footprint") {
        None => [1; 3],
        Some(MetadataValue::Array(a)) if a.len() == 3 => {
            let mut out = [0; 3];
            for (i, v) in a.iter().enumerate() {
                out[i] = as_u8(v).ok_or(GridMapKitError::InvalidField("footprint"))?;
            }
            if out.iter().any(|v| !(1..=16).contains(v)) {
                return Err(GridMapKitError::InvalidFootprint);
            }
            out
        }
        _ => return Err(GridMapKitError::InvalidField("footprint")),
    };
    let pivot = match map.get("pivot_brush") {
        None => [
            f32::from(footprint[0]) * 0.5,
            0.,
            f32::from(footprint[2]) * 0.5,
        ],
        Some(MetadataValue::Vec3(v)) => *v,
        Some(MetadataValue::Array(a)) if a.len() == 3 => {
            let mut out = [0.; 3];
            for (i, v) in a.iter().enumerate() {
                out[i] = as_f32(v).ok_or(GridMapKitError::InvalidField("pivot_brush"))?;
            }
            out
        }
        _ => return Err(GridMapKitError::InvalidField("pivot_brush")),
    };
    if pivot.iter().any(|v| !v.is_finite()) {
        return Err(GridMapKitError::NonFinite("pivot_brush"));
    }
    if pivot
        .iter()
        .zip(footprint)
        .any(|(&p, n)| !(0.0..=f32::from(n)).contains(&p))
    {
        return Err(GridMapKitError::InvalidField("pivot_brush"));
    }
    let bool_field = |key: &'static str, default: bool| match map.get(key) {
        None => Ok(default),
        Some(MetadataValue::Bool(v)) => Ok(*v),
        _ => Err(GridMapKitError::InvalidField(key)),
    };
    let nav_area = match map.get("nav_area") {
        None => None,
        Some(MetadataValue::String(v))
            if !v.trim().is_empty() && v.len() <= 128 && !v.chars().any(char::is_control) =>
        {
            Some(v.clone())
        }
        _ => return Err(GridMapKitError::InvalidField("nav_area")),
    };
    Ok(GridMapKitMetadata {
        name,
        collision,
        footprint,
        pivot_brush: pivot,
        nav_area,
        cover_edges: bool_field("cover_edges", false)?,
        double_sided: bool_field("double_sided", false)?,
        casts_shadow: bool_field("casts_shadow", true)?,
        triangles: vec![],
        masks: vec![],
    })
}
fn as_u8(v: &MetadataValue) -> Option<u8> {
    match v {
        MetadataValue::Uint(v) => (*v).try_into().ok(),
        MetadataValue::Int(v) if *v >= 0 => (*v).try_into().ok(),
        _ => None,
    }
}
fn as_f32(v: &MetadataValue) -> Option<f32> {
    match v {
        MetadataValue::Float(v) if v.is_finite() => Some(*v as f32),
        MetadataValue::Int(v) => Some(*v as f32),
        MetadataValue::Uint(v) => Some(*v as f32),
        _ => None,
    }
}
pub fn bake_occlusion_masks(
    footprint: [u8; 3],
    triangles: &[KitTriangle],
) -> Vec<FaceOcclusionMask> {
    let mut out = Vec::new();
    if footprint.iter().any(|n| !(1..=16).contains(n)) {
        return out;
    }
    for x in 0..footprint[0] {
        for y in 0..footprint[1] {
            for z in 0..footprint[2] {
                let cell = [x, y, z];
                for face in CubeFace::ALL {
                    let axis = face as usize / 2;
                    if cell[axis]
                        != if (face as usize).is_multiple_of(2) {
                            footprint[axis] - 1
                        } else {
                            0
                        }
                    {
                        continue;
                    }
                    let (coverage, occlusion) = bake_face(cell, face, triangles);
                    if coverage != 0 {
                        out.push(FaceOcclusionMask {
                            cell,
                            face,
                            coverage_out: coverage,
                            occlusion_in: occlusion,
                        });
                    }
                }
            }
        }
    }
    out
}
fn bake_face(cell: [u8; 3], face: CubeFace, triangles: &[KitTriangle]) -> (u8, u8) {
    const COVERAGE_EPSILON: f32 = 1e-4;
    const OCCLUSION_EPSILON: f32 = 1e-6;
    let axis = match face {
        CubeFace::PosX | CubeFace::NegX => 0,
        CubeFace::PosY | CubeFace::NegY => 1,
        CubeFace::PosZ | CubeFace::NegZ => 2,
    };
    let boundary = if matches!(face, CubeFace::PosX | CubeFace::PosY | CubeFace::PosZ) {
        f32::from(cell[axis] + 1)
    } else {
        f32::from(cell[axis])
    };
    let axes = match axis {
        0 => [2, 1],
        1 => [0, 2],
        _ => [0, 1],
    };
    let mut projected = Vec::new();
    let mut coverage = 0;
    for triangle in triangles.iter().filter(|t| {
        t.opaque
            && t.vertices
                .iter()
                .all(|p| (p[axis] - boundary).abs() <= COVERAGE_EPSILON)
    }) {
        let points = triangle
            .vertices
            .map(|v| axes.map(|i| f64::from(v[i]) - f64::from(cell[i])));
        if (0..2).any(|i| points.iter().all(|p| p[i] < 0.) || points.iter().all(|p| p[i] > 1.)) {
            continue;
        }
        let depths = triangle.vertices.map(|p| p[axis] - boundary);
        projected.push((points, depths));
    }
    if projected.is_empty() {
        return (0, 0);
    }
    // Use the largest safe dyadic scale. Unrepresentable coordinates can contribute
    // to outward coverage only. Never round an opening away.
    let mut scale = 1_i128 << 30;
    let extent = projected
        .iter()
        .flat_map(|(points, _)| points)
        .flatten()
        .fold(1.0_f64, |m, v| m.max(v.abs()));
    while scale > 2 && extent * scale as f64 > (1_i128 << 30) as f64 {
        scale /= 2;
    }
    let mut blockers = Vec::new();
    for (tri, depths) in projected {
        let scaled = tri.map(|p| p.map(|v| v * scale as f64));
        if scaled
            .iter()
            .flatten()
            .any(|v| !v.is_finite() || v.fract() != 0. || v.abs() > (1_i128 << 30) as f64)
        {
            coverage = 255;
            continue;
        }
        let mut points = scaled.map(|p| [p[0] as i128, p[1] as i128, 1]);
        let winding = dot(cross(points[0], points[1]), points[2]);
        if winding == 0 {
            continue;
        }
        if winding < 0 {
            points.swap(1, 2)
        }
        blockers.push((points, depths));
    }
    let mut occlusion = 0;
    for (bit, octant) in octants().into_iter().enumerate() {
        let target =
            octant.map(|[x, y]| [(x * scale as f32) as i128, (y * scale as f32) as i128, 1]);
        let mut gaps = vec![polygon(target)];
        let (mut near, mut far) = (0.0_f32, 0.0_f32);
        for &(blocker, depths) in &blockers {
            if separated(target, blocker) || separated(blocker, target) {
                continue;
            }
            coverage |= 1 << bit;
            if depths.iter().any(|d| d.abs() > OCCLUSION_EPSILON) {
                continue;
            }
            // Include the boundary and every touching blocker in a single depth
            // interval, even after projection has filled the octant.
            for depth in depths {
                near = near.min(depth);
                far = far.max(depth);
            }
            if far - near > OCCLUSION_EPSILON {
                break;
            }
            if gaps.is_empty() {
                continue;
            }
            let mut next = vec![];
            for mut gap in gaps {
                // Subtract a convex triangle. Each rejected half-plane leaves one
                // convex fragment. Overlapping blockers cannot count area twice.
                for edge in polygon(blocker) {
                    let (inside, outside) = split(gap, edge.incoming);
                    if !outside.is_empty() {
                        next.push(outside)
                    }
                    gap = inside;
                    if gap.is_empty() {
                        break;
                    }
                }
            }
            gaps = next;
            if gaps.len() > 4096 {
                break;
            }
        }
        if gaps.is_empty() && far - near <= OCCLUSION_EPSILON {
            occlusion |= 1 << bit;
        }
    }
    (coverage, occlusion)
}
fn octants() -> [[[f32; 2]; 3]; 8] {
    let c = [0.5, 0.5];
    [
        [[0., 0.], [0.5, 0.], c],
        [[0.5, 0.], [1., 0.], c],
        [[1., 0.], [1., 0.5], c],
        [[1., 0.5], [1., 1.], c],
        [[1., 1.], [0.5, 1.], c],
        [[0.5, 1.], [0., 1.], c],
        [[0., 1.], [0., 0.5], c],
        [[0., 0.5], [0., 0.], c],
    ]
}
// Homogeneous integer coordinates. Every cut intersects two original supporting
// lines. The 30-bit bound keeps even a line/line/line determinant within i128.
type Triple = [i128; 3];
fn cross([a, b, c]: Triple, [x, y, z]: Triple) -> Triple {
    [b * z - c * y, c * x - a * z, a * y - b * x]
}
fn dot(a: Triple, b: Triple) -> i128 {
    a.into_iter().zip(b).map(|(x, y)| x * y).sum()
}
#[derive(Clone, Copy)]
struct Vertex {
    point: Triple,
    incoming: Triple,
}
fn polygon(t: [Triple; 3]) -> Vec<Vertex> {
    (0..3)
        .map(|i| Vertex {
            point: t[i],
            incoming: cross(t[(i + 2) % 3], t[i]),
        })
        .collect()
}
fn separated(a: [Triple; 3], b: [Triple; 3]) -> bool {
    (0..3).any(|i| {
        let line = cross(a[i], a[(i + 1) % 3]);
        b.iter().all(|&p| dot(line, p) < 0)
    })
}
fn split(poly: Vec<Vertex>, line: Triple) -> (Vec<Vertex>, Vec<Vertex>) {
    let mut inside = vec![];
    let mut outside = vec![];
    let mut prev = dot(line, poly.last().unwrap().point);
    for vertex in poly {
        let side = dot(line, vertex.point);
        if prev.signum() * side.signum() == -1 {
            let mut point = cross(line, vertex.incoming);
            if point[2] < 0 {
                point = point.map(|n| -n)
            }
            let hit = Vertex {
                point,
                incoming: vertex.incoming,
            };
            let cut = Vertex {
                point,
                incoming: line,
            };
            inside.push(if prev > 0 { hit } else { cut });
            outside.push(if prev < 0 { hit } else { cut });
        }
        if side >= 0 {
            inside.push(if prev < 0 && side == 0 {
                Vertex {
                    incoming: line,
                    ..vertex
                }
            } else {
                vertex
            })
        }
        if side <= 0 {
            outside.push(if prev > 0 && side == 0 {
                Vertex {
                    incoming: line,
                    ..vertex
                }
            } else {
                vertex
            })
        }
        prev = side;
    }
    if inside.len() < 3 {
        inside.clear()
    }
    if outside.len() < 3 {
        outside.clear()
    }
    (inside, outside)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_wall_is_full() {
        let t = KitTriangle {
            vertices: [[0., 0., 0.], [1., 0., 0.], [1., 0., 1.]],
            opaque: true,
        };
        let u = KitTriangle {
            vertices: [[0., 0., 0.], [1., 0., 1.], [0., 0., 1.]],
            opaque: true,
        };
        let masks = bake_occlusion_masks([1; 3], &[t, u]);
        let top = masks.iter().find(|m| m.face == CubeFace::NegY).unwrap();
        assert_eq!((top.coverage_out, top.occlusion_in), (0xff, 0xff));
    }
    #[test]
    fn suffixes_are_ordered() {
        assert_eq!(suffix_mode("wall-colonly").unwrap(), CollisionMode::ColOnly);
        assert_eq!(
            suffix_mode("wall-convcolonly").unwrap(),
            CollisionMode::ConvexColOnly
        );
    }
    fn rectangle(l: f32, r: f32, b: f32, t: f32) -> [KitTriangle; 2] {
        let [a, b, c, d] = [[l, b, 0.], [r, b, 0.], [r, t, 0.], [l, t, 0.]];
        [[a, b, c], [c, d, a]].map(|vertices| KitTriangle {
            vertices,
            opaque: true,
        })
    }
    #[test]
    fn no_double_count_or_slit_closure() {
        let wall = |triangles: &[KitTriangle]| bake_face([0; 3], CubeFace::NegZ, triangles);
        let left = rectangle(0., 0.5, 0., 1.);
        let right = rectangle(0.5_f32.next_up(), 1., 0., 1.);
        let mut slit = [left, left, right, right].concat();
        assert_eq!(wall(&slit), (255, 0b1110_0001));
        slit.reverse();
        assert_eq!(wall(&slit).1, 0b1110_0001);
        let door = [
            rectangle(0., 0.375, 0., 1.),
            rectangle(0.625, 1., 0., 1.),
            rectangle(0.375, 0.625, 0.75, 1.),
        ]
        .concat();
        assert_eq!(wall(&door), (255, 0));
        let mut glass = rectangle(0., 1., 0., 1.);
        for t in &mut glass {
            t.opaque = false;
        }
        assert_eq!(wall(&glass), (0, 0));
        assert_eq!(wall(&rectangle(0., 0.5, 0., 1.)).1, 0b1110_0001);
        let mut wide = rectangle(0., 2., 0., 1.);
        for t in &mut wide {
            for p in &mut t.vertices {
                p[2] = 0.00009;
            }
        }
        let masks = bake_occlusion_masks([2, 1, 1], &wide);
        assert_eq!(masks.len(), 2);
        assert!(
            masks
                .iter()
                .all(|m| (m.coverage_out, m.occlusion_in) == (255, 0))
        );
    }
    fn half_walls(left: f32, right: f32) -> Vec<KitTriangle> {
        let mut triangles = [rectangle(0., 0.5, 0., 1.), rectangle(0.5, 1., 0., 1.)];
        for (half, depth) in triangles.iter_mut().zip([left, right]) {
            for triangle in half {
                for point in &mut triangle.vertices {
                    point[2] = depth;
                }
            }
        }
        triangles.concat()
    }
    #[test]
    fn stepped_half_walls_only_occlude_the_boundary_half() {
        let wall = |triangles: &[KitTriangle]| bake_face([0; 3], CubeFace::NegZ, triangles);
        let mut stepped = half_walls(0., 0.00009);
        assert_eq!(wall(&stepped), (0xff, 0b1110_0001));
        stepped.reverse();
        assert_eq!(wall(&stepped), (0xff, 0b1110_0001));
        // Each half meets the boundary tolerance alone, but the pair spans more.
        assert_ne!(wall(&half_walls(-8e-7, 8e-7)).1, 0xff);
    }
    #[test]
    fn coplanar_half_walls_preserve_full_occlusion_at_float_precision() {
        assert_eq!(
            bake_face([0; 3], CubeFace::NegZ, &half_walls(1e-7, 1e-7)),
            (0xff, 0xff)
        );
    }
    fn glb(node: &str, extras: &str) -> Vec<u8> {
        let json=r#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{"name":"NODE","mesh":0,"extras":EXTRAS}],"meshes":[{"name":"wall-colonly","primitives":[{"attributes":{"POSITION":0}}]}],"buffers":[{"byteLength":36}],"bufferViews":[{"buffer":0,"byteLength":36}],"accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[-0.5,0,-0.5],"max":[0.5,1,-0.5]}]}"#.replace("NODE",node).replace("EXTRAS",extras);
        let mut json = json.into_bytes();
        json.resize(json.len().next_multiple_of(4), b' ');
        let mut bytes = b"glTF".to_vec();
        for n in [2, 64 + json.len() as u32, json.len() as u32] {
            bytes.extend(n.to_le_bytes());
        }
        bytes.extend(b"JSON");
        bytes.extend(json);
        bytes.extend(36u32.to_le_bytes());
        bytes.extend(b"BIN\0");
        for n in [-0.5_f32, 0., -0.5, 0.5, 0., -0.5, 0.5, 1., -0.5] {
            bytes.extend(n.to_le_bytes())
        }
        bytes
    }
    #[test]
    fn glb_mesh_suffix_node_overrides_and_bounds() {
        let kit = import_gridmap_kit(&glb("wall", "{}")).unwrap().remove(0);
        assert_eq!(kit.collision, CollisionMode::ColOnly);
        assert!(kit.masks.is_empty());
        let kit=import_gridmap_kit(&glb("wall-convcol",r#"{"footprint":[1,1,1],"pivot_brush":[0.5,0,0.5],"cover_edges":true,"nav_area":"floor","double_sided":true,"casts_shadow":false}"#)).unwrap().remove(0);
        assert_eq!(kit.collision, CollisionMode::ConvexCol);
        assert!(kit.cover_edges && kit.double_sided && !kit.casts_shadow);
        assert_eq!(kit.nav_area.as_deref(), Some("floor"));
        assert_eq!(kit.masks[0].occlusion_in, 15);
        for extras in [
            r#"{"footprint":[1,17,1]}"#,
            r#"{"pivot_brush":[1,2,1]}"#,
            r#"{"casts_shadow":1}"#,
        ] {
            assert!(import_gridmap_kit(&glb("wall", extras)).is_err());
        }
    }
}
