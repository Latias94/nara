use nara_core::Vec3;

use super::{MAX_ROWS, NavMeshAsset, NavMeshError, validate_counts};
use crate::query::{AREA_COUNT, DEFAULT_AREA_COSTS, LinkDeclaration, NavAreaId, OffMeshLink3d};

const MAGIC: &[u8; 4] = b"NNAV";
const GEOMETRY_VERSION: u32 = 1;
const ANNOTATED_VERSION: u32 = 2;
const DIMENSION_3D: u32 = 3;
const HEADER_BYTES: usize = 16;
const ANNOTATED_HEADER_BYTES: usize = 8;
const ROW_BYTES: usize = 12;
const COST_BYTES: usize = AREA_COUNT * 4;
const LINK_BYTES: usize = 44;

impl NavMeshAsset {
    /// Encodes NNAV in little endian. Geometry-only assets use v1. V2 adds a dimension and a
    /// link count to the header, followed by the same XYZ f32 vertices and u32 triangle indices.
    /// V2 then stores one u8 area per triangle, 64 f32 area costs, and links in declaration order.
    /// Each link stores eight f32 values (XYZ start, XYZ end, cost multiplier and snap distance)
    /// and three u32 values (tag, area and direction, with 0 for forward and 1 for both ways).
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        let annotated = !self.links.is_empty()
            || self.area_costs != DEFAULT_AREA_COSTS
            || self.triangle_areas.iter().any(|area| area.0 != 0);
        let version = if annotated {
            ANNOTATED_VERSION
        } else {
            GEOMETRY_VERSION
        };
        let mut size = HEADER_BYTES + ROW_BYTES * (self.vertices.len() + self.triangles.len());
        if annotated {
            size += ANNOTATED_HEADER_BYTES + self.triangles.len() + COST_BYTES;
            size += LINK_BYTES * self.links.len();
        }
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&(self.vertices.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.triangles.len() as u32).to_le_bytes());
        if annotated {
            bytes.extend_from_slice(&DIMENSION_3D.to_le_bytes());
            bytes.extend_from_slice(&(self.links.len() as u32).to_le_bytes());
        }
        for vertex in self.vertices.iter() {
            for coordinate in vertex.to_array() {
                bytes.extend_from_slice(&coordinate.to_le_bytes());
            }
        }
        for triangle in self.triangles.iter() {
            for index in triangle {
                bytes.extend_from_slice(&index.to_le_bytes());
            }
        }
        if annotated {
            bytes.extend(self.triangle_areas.iter().map(|area| area.0));
            for cost in self.area_costs {
                bytes.extend_from_slice(&cost.to_le_bytes());
            }
            for link in &*self.links {
                encode_link(&mut bytes, link.declaration);
            }
        }
        bytes
    }

    /// Decodes one complete NNAV v1 or v2 3D product. Validates lengths before allocation and
    /// validates topology, area costs and links before returning a resident asset.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, NavMeshError> {
        let (header, payload) = bytes
            .split_at_checked(HEADER_BYTES)
            .ok_or(NavMeshError::InvalidCooked)?;
        if &header[..4] != MAGIC {
            return Err(NavMeshError::InvalidCooked);
        }
        let (words, _) = header[4..].as_chunks::<4>();
        let [version, vertices, triangles] = [words[0], words[1], words[2]].map(u32::from_le_bytes);
        if !matches!(version, GEOMETRY_VERSION | ANNOTATED_VERSION) {
            return Err(NavMeshError::UnsupportedVersion(version));
        }
        let (vertices, triangles) = (vertices as usize, triangles as usize);
        validate_counts(vertices, triangles)?;
        let geometry_size = (vertices + triangles) * ROW_BYTES;
        if version == ANNOTATED_VERSION {
            return decode_annotated(payload, vertices, triangles, geometry_size);
        }
        if payload.len() != geometry_size {
            return Err(NavMeshError::InvalidCooked);
        }
        decode_geometry(payload, vertices)
    }
}

fn decode_geometry(payload: &[u8], vertices: usize) -> Result<NavMeshAsset, NavMeshError> {
    let (rows, _) = payload.as_chunks::<4>();
    let (vertices, triangles) = rows.split_at(vertices * 3);
    let (vertices, _) = vertices.as_chunks::<3>();
    let (triangles, _) = triangles.as_chunks::<3>();
    NavMeshAsset::new(
        vertices
            .iter()
            .map(|row| Vec3::from_array(row.map(f32::from_le_bytes)))
            .collect(),
        triangles
            .iter()
            .map(|row| row.map(u32::from_le_bytes))
            .collect(),
    )
}

fn decode_annotated(
    payload: &[u8],
    vertices: usize,
    triangles: usize,
    geometry_size: usize,
) -> Result<NavMeshAsset, NavMeshError> {
    let (extra, payload) = payload
        .split_at_checked(ANNOTATED_HEADER_BYTES)
        .ok_or(NavMeshError::InvalidCooked)?;
    let (words, _) = extra.as_chunks::<4>();
    if u32::from_le_bytes(words[0]) != DIMENSION_3D {
        return Err(NavMeshError::InvalidCooked);
    }
    let link_count = u32::from_le_bytes(words[1]) as usize;
    if link_count > MAX_ROWS {
        return Err(NavMeshError::TooManyLinks);
    }
    if payload.len() != geometry_size + triangles + COST_BYTES + LINK_BYTES * link_count {
        return Err(NavMeshError::InvalidCooked);
    }
    let (geometry, metadata) = payload.split_at(geometry_size);
    let (areas, metadata) = metadata.split_at(triangles);
    let (costs, links) = metadata.split_at(COST_BYTES);
    let (costs, _) = costs.as_chunks::<4>();
    let area_costs = std::array::from_fn(|area| f32::from_le_bytes(costs[area]));
    let (links, _) = links.as_chunks::<LINK_BYTES>();
    let links = links.iter().map(decode_link).collect::<Result<_, _>>()?;
    decode_geometry(geometry, vertices)?.with_navigation(
        areas.iter().copied().map(NavAreaId).collect(),
        area_costs,
        links,
    )
}

fn encode_link(bytes: &mut Vec<u8>, declaration: LinkDeclaration) {
    let LinkDeclaration {
        link,
        max_snap_distance,
    } = declaration;
    for coordinate in link.start.to_array().into_iter().chain(link.end.to_array()) {
        bytes.extend_from_slice(&coordinate.to_le_bytes());
    }
    bytes.extend_from_slice(&link.cost_multiplier.to_le_bytes());
    bytes.extend_from_slice(&max_snap_distance.to_le_bytes());
    bytes.extend_from_slice(&link.tag.to_le_bytes());
    bytes.extend_from_slice(&u32::from(link.area.0).to_le_bytes());
    bytes.extend_from_slice(&u32::from(link.bidirectional).to_le_bytes());
}

fn decode_link(bytes: &[u8; LINK_BYTES]) -> Result<LinkDeclaration, NavMeshError> {
    let (words, _) = bytes.as_chunks::<4>();
    let position = |offset| {
        Vec3::from_array(std::array::from_fn(|axis| {
            f32::from_le_bytes(words[offset + axis])
        }))
    };
    let area =
        u8::try_from(u32::from_le_bytes(words[9])).map_err(|_| NavMeshError::InvalidCooked)?;
    let bidirectional = match u32::from_le_bytes(words[10]) {
        0 => false,
        1 => true,
        _ => return Err(NavMeshError::InvalidCooked),
    };
    Ok(LinkDeclaration {
        link: OffMeshLink3d {
            start: position(0),
            end: position(3),
            cost_multiplier: f32::from_le_bytes(words[6]),
            tag: u32::from_le_bytes(words[8]),
            area: NavAreaId(area),
            bidirectional,
        },
        max_snap_distance: f32::from_le_bytes(words[7]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_zero_has_one_encoding_and_subnormal_xz_area_is_rejected() {
        let make = |a, b| NavMeshAsset::new(vec![a, b, Vec3::Z], vec![[0, 1, 2]]);
        assert_eq!(
            make(-Vec3::ZERO, Vec3::X).unwrap().encode_cooked(),
            make(Vec3::ZERO, Vec3::X).unwrap().encode_cooked()
        );
        for width in [f32::from_bits(1), f32::MIN_POSITIVE] {
            assert!(matches!(
                make(Vec3::ZERO, Vec3::X * width),
                Err(NavMeshError::InvalidTriangle(0))
            ));
        }
    }

    #[test]
    fn v1_geometry_still_loads_and_cooks_byte_for_byte() {
        let mut wire = Vec::from(*b"NNAV");
        for word in [
            1,
            3,
            1,
            0,
            0,
            0,
            1.0_f32.to_bits(),
            0,
            0,
            0,
            0,
            1.0_f32.to_bits(),
            0,
            1,
            2,
        ] {
            wire.extend_from_slice(&word.to_le_bytes());
        }
        let mesh = NavMeshAsset::from_cooked(&wire).unwrap();
        assert_eq!(mesh.triangle_areas(), &[NavAreaId(0)]);
        assert_eq!(mesh.area_cost(NavAreaId(0)), Some(1.0));
        assert_eq!(mesh.off_mesh_links().len(), 0);
        assert_eq!(mesh.encode_cooked(), wire);
        assert!(matches!(
            NavMeshAsset::from_cooked(&wire[..wire.len() - 1]),
            Err(NavMeshError::InvalidCooked)
        ));
        wire[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&wire),
            Err(NavMeshError::InvalidCount)
        ));
        assert!(matches!(
            NavMeshAsset::new(mesh.vertices().into(), vec![[0, 1, 3]]),
            Err(NavMeshError::InvalidTriangle(0))
        ));
        assert!(matches!(
            NavMeshAsset::new(mesh.vertices().into(), vec![[0, 1, 2], [0, 2, 1]]),
            Err(NavMeshError::InvalidEdge(_))
        ));
    }

    #[test]
    fn v2_roundtrips_annotations_and_rejects_malformed_values() {
        let mut costs = DEFAULT_AREA_COSTS;
        costs[3] = 2.5;
        let mesh = NavMeshAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]])
            .unwrap()
            .with_navigation(
                vec![NavAreaId(3)],
                costs,
                vec![LinkDeclaration {
                    link: OffMeshLink3d {
                        start: Vec3::Y * 0.25,
                        end: Vec3::Z,
                        bidirectional: true,
                        cost_multiplier: 0.5,
                        area: NavAreaId(3),
                        tag: 9,
                    },
                    max_snap_distance: 0.5,
                }],
            )
            .unwrap();
        let wire = mesh.encode_cooked();
        assert_eq!(&wire[4..8], &2_u32.to_le_bytes());
        assert_eq!(NavMeshAsset::from_cooked(&wire).unwrap(), mesh);
        assert_eq!(
            NavMeshAsset::from_cooked(&wire).unwrap().encode_cooked(),
            wire
        );
        assert!(matches!(
            NavMeshAsset::from_cooked(&wire[..wire.len() - 1]),
            Err(NavMeshError::InvalidCooked)
        ));

        let mut invalid = wire.clone();
        let area = HEADER_BYTES + ANNOTATED_HEADER_BYTES + ROW_BYTES * 4;
        invalid[area] = 64;
        assert!(matches!(
            NavMeshAsset::from_cooked(&invalid),
            Err(NavMeshError::InvalidTriangleArea { triangle: 0, .. })
        ));
        let mut invalid = wire.clone();
        let cost = area + 1 + 3 * 4;
        invalid[cost..cost + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&invalid),
            Err(NavMeshError::InvalidAreaCost(NavAreaId(3)))
        ));
        let mut invalid = wire;
        let snap_distance = invalid.len() - LINK_BYTES + 7 * 4;
        invalid[snap_distance..snap_distance + 4].copy_from_slice(&0.0_f32.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&invalid),
            Err(NavMeshError::InvalidLink { index: 0, .. })
        ));
    }
}
