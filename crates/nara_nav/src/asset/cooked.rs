use nara_core::{Vec2, Vec3};

use super::{MAX_ROWS, NavMesh2dAsset, NavMeshAsset, NavMeshError, OffMeshLink2d, validate_counts};
use crate::query::{AREA_COUNT, LinkDeclaration, NavAreaId, OffMeshLink3d};

const MAGIC: &[u8; 4] = b"NNAV";
const VERSION: u32 = 1;
const DIMENSION_2D: u32 = 2;
const DIMENSION_3D: u32 = 3;
const HEADER_BYTES: usize = 24;
const TRIANGLE_BYTES: usize = 12;
const COST_BYTES: usize = AREA_COUNT * 4;

/// The coordinate layout of a validated NNAV v1 product.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavMeshDimension {
    TwoD,
    ThreeD,
}

/// Validates a complete NNAV v1 product using the decoder for its declared dimension.
pub fn validate_cooked_nav_mesh(bytes: &[u8]) -> Result<NavMeshDimension, NavMeshError> {
    match header(bytes)?.0[0] {
        DIMENSION_2D => NavMesh2dAsset::from_cooked(bytes).map(|_| NavMeshDimension::TwoD),
        DIMENSION_3D => NavMeshAsset::from_cooked(bytes).map(|_| NavMeshDimension::ThreeD),
        dimension => Err(NavMeshError::UnsupportedDimension(dimension)),
    }
}

fn header(bytes: &[u8]) -> Result<([u32; 4], &[u8]), NavMeshError> {
    let bytes = bytes
        .strip_prefix(MAGIC)
        .ok_or(NavMeshError::InvalidCooked)?;
    let (version, bytes) = bytes
        .split_first_chunk::<4>()
        .ok_or(NavMeshError::InvalidCooked)?;
    let version = u32::from_le_bytes(*version);
    if version != VERSION {
        return Err(NavMeshError::UnsupportedVersion(version));
    }
    let (header, payload) = bytes
        .split_first_chunk::<16>()
        .ok_or(NavMeshError::InvalidCooked)?;
    let (words, _) = header.as_chunks::<4>();
    Ok((
        std::array::from_fn(|i| u32::from_le_bytes(words[i])),
        payload,
    ))
}

const fn link_bytes(axes: usize) -> usize {
    4 * (2 * axes + 5)
}

impl NavMeshAsset {
    /// Encodes a 3D product in little-endian NNAV v1 using the source coordinates.
    ///
    /// The header is `NNAV` followed by five u32 values (version, dimension, vertex count,
    /// triangle count, link count). The payload is XYZ f32 vertices, u32 index triples, a u8
    /// area per triangle, 64 f32 area costs, and links in declaration order. A link stores its
    /// two vertices, f32 cost multiplier and snap distance, then u32 tag, area, and direction
    /// (0 for forward or 1 for both ways).
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        encode(
            self.source_vertices
                .iter()
                .map(|vertex| vertex.as_vec3().to_array()),
            &self.triangles,
            &self.triangle_areas,
            &self.area_costs,
            self.links.iter().map(|entry| {
                let LinkDeclaration {
                    link,
                    max_snap_distance,
                } = entry.declaration;
                LinkRow {
                    start: link.start.to_array(),
                    end: link.end.to_array(),
                    cost_multiplier: link.cost_multiplier,
                    max_snap_distance,
                    tag: link.tag,
                    area: link.area,
                    bidirectional: link.bidirectional,
                }
            }),
        )
    }

    /// Validates and decodes one complete 3D NNAV v1 product.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, NavMeshError> {
        let rows = CookedRows::<3>::decode(bytes, DIMENSION_3D)?;
        let mesh = Self::new(
            rows.vertices().map(Vec3::from_array).collect(),
            rows.triangles().collect(),
        )?;
        let links = rows
            .links()
            .map(|row| {
                row.map(|row| LinkDeclaration {
                    link: OffMeshLink3d {
                        start: Vec3::from_array(row.start),
                        end: Vec3::from_array(row.end),
                        cost_multiplier: row.cost_multiplier,
                        tag: row.tag,
                        area: row.area,
                        bidirectional: row.bidirectional,
                    },
                    max_snap_distance: row.max_snap_distance,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        mesh.with_navigation(rows.areas(), rows.costs, links)
    }
}

impl NavMesh2dAsset {
    /// Encodes an XY product in NNAV v1, using the same layout as
    /// [`NavMeshAsset::encode_cooked`] with two f32 coordinates per vertex and link endpoint.
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        encode(
            self.vertices.iter().map(|vertex| vertex.to_array()),
            &self.triangles,
            &self.triangle_areas,
            &self.area_costs,
            self.off_mesh_links().map(|link| LinkRow {
                start: link.start.to_array(),
                end: link.end.to_array(),
                cost_multiplier: link.cost_multiplier,
                max_snap_distance: link.max_snap_distance,
                tag: link.tag,
                area: link.area,
                bidirectional: link.bidirectional,
            }),
        )
    }

    /// Validates and decodes one complete 2D NNAV v1 product.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, NavMeshError> {
        let rows = CookedRows::<2>::decode(bytes, DIMENSION_2D)?;
        let mesh = Self::new(
            rows.vertices().map(Vec2::from_array).collect(),
            rows.triangles().collect(),
        )?;
        let links = rows
            .links()
            .map(|row| {
                row.map(|row| OffMeshLink2d {
                    start: Vec2::from_array(row.start),
                    end: Vec2::from_array(row.end),
                    cost_multiplier: row.cost_multiplier,
                    max_snap_distance: row.max_snap_distance,
                    tag: row.tag,
                    area: row.area,
                    bidirectional: row.bidirectional,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        mesh.with_navigation(rows.areas(), rows.costs, links)
    }
}

fn encode<const AXES: usize>(
    vertices: impl ExactSizeIterator<Item = [f32; AXES]>,
    triangles: &[[u32; 3]],
    areas: &[NavAreaId],
    costs: &[f32; AREA_COUNT],
    links: impl ExactSizeIterator<Item = LinkRow<AXES>>,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(
        HEADER_BYTES
            + 4 * AXES * vertices.len()
            + (TRIANGLE_BYTES + 1) * triangles.len()
            + COST_BYTES
            + link_bytes(AXES) * links.len(),
    );
    bytes.extend_from_slice(MAGIC);
    for value in [
        VERSION,
        AXES as u32,
        vertices.len() as u32,
        triangles.len() as u32,
        links.len() as u32,
    ] {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    for coordinate in vertices.flatten() {
        bytes.extend_from_slice(&coordinate.to_le_bytes());
    }
    for index in triangles.iter().flatten() {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    bytes.extend(areas.iter().map(|area| area.0));
    for cost in costs {
        bytes.extend_from_slice(&cost.to_le_bytes());
    }
    for link in links {
        link.encode(&mut bytes);
    }
    bytes
}

struct CookedRows<'a, const AXES: usize> {
    vertex_words: &'a [[[u8; 4]; AXES]],
    triangle_words: &'a [[[u8; 4]; 3]],
    area_bytes: &'a [u8],
    costs: [f32; AREA_COUNT],
    link_bytes: &'a [u8],
}

impl<'a, const AXES: usize> CookedRows<'a, AXES> {
    fn decode(bytes: &'a [u8], expected: u32) -> Result<Self, NavMeshError> {
        let ([actual, vertices, triangles, links], payload) = header(bytes)?;
        if actual != expected {
            return Err(NavMeshError::DimensionMismatch { expected, actual });
        }
        let (vertices, triangles, links) = (vertices as usize, triangles as usize, links as usize);
        validate_counts(vertices, triangles)?;
        if links > MAX_ROWS {
            return Err(NavMeshError::TooManyLinks);
        }
        let vertex_len = vertices * 4 * AXES;
        let triangle_len = triangles * TRIANGLE_BYTES;
        if payload.len()
            != vertex_len + triangle_len + triangles + COST_BYTES + links * link_bytes(AXES)
        {
            return Err(NavMeshError::InvalidCooked);
        }
        let (vertex_bytes, payload) = payload.split_at(vertex_len);
        let (triangle_bytes, payload) = payload.split_at(triangle_len);
        let (area_bytes, payload) = payload.split_at(triangles);
        let (cost_bytes, link_bytes) = payload.split_at(COST_BYTES);
        Ok(Self {
            vertex_words: vertex_bytes.as_chunks::<4>().0.as_chunks::<AXES>().0,
            triangle_words: triangle_bytes.as_chunks::<4>().0.as_chunks::<3>().0,
            area_bytes,
            costs: std::array::from_fn(|area| {
                f32::from_le_bytes(cost_bytes.as_chunks::<4>().0[area])
            }),
            link_bytes,
        })
    }

    fn vertices(&self) -> impl Iterator<Item = [f32; AXES]> + '_ {
        self.vertex_words
            .iter()
            .map(|words| words.map(f32::from_le_bytes))
    }

    fn triangles(&self) -> impl Iterator<Item = [u32; 3]> + '_ {
        self.triangle_words
            .iter()
            .map(|words| words.map(u32::from_le_bytes))
    }

    fn areas(&self) -> Vec<NavAreaId> {
        self.area_bytes.iter().copied().map(NavAreaId).collect()
    }

    fn links(&self) -> impl Iterator<Item = Result<LinkRow<AXES>, NavMeshError>> + '_ {
        self.link_bytes
            .chunks_exact(link_bytes(AXES))
            .map(LinkRow::decode)
    }
}

struct LinkRow<const AXES: usize> {
    start: [f32; AXES],
    end: [f32; AXES],
    cost_multiplier: f32,
    max_snap_distance: f32,
    tag: u32,
    area: NavAreaId,
    bidirectional: bool,
}

impl<const AXES: usize> LinkRow<AXES> {
    fn encode(self, bytes: &mut Vec<u8>) {
        for float in self
            .start
            .into_iter()
            .chain(self.end)
            .chain([self.cost_multiplier, self.max_snap_distance])
        {
            bytes.extend_from_slice(&float.to_le_bytes());
        }
        for word in [
            self.tag,
            u32::from(self.area.0),
            u32::from(self.bidirectional),
        ] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, NavMeshError> {
        let (words, _) = bytes.as_chunks::<4>();
        let position =
            |offset| std::array::from_fn(|axis| f32::from_le_bytes(words[offset + axis]));
        let meta = 2 * AXES;
        let area = u8::try_from(u32::from_le_bytes(words[meta + 3]))
            .map_err(|_| NavMeshError::InvalidCooked)?;
        let bidirectional = match u32::from_le_bytes(words[meta + 4]) {
            0 => false,
            1 => true,
            _ => return Err(NavMeshError::InvalidCooked),
        };
        Ok(Self {
            start: position(0),
            end: position(AXES),
            cost_multiplier: f32::from_le_bytes(words[meta]),
            max_snap_distance: f32::from_le_bytes(words[meta + 1]),
            tag: u32::from_le_bytes(words[meta + 2]),
            area: NavAreaId(area),
            bidirectional,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::DEFAULT_AREA_COSTS;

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
    fn v1_stores_the_dimension_and_default_annotations() {
        let mut wire = Vec::from(*b"NNAV");
        for word in [
            1,
            3,
            3,
            1,
            0,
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
        wire.push(0);
        for cost in DEFAULT_AREA_COSTS {
            wire.extend_from_slice(&cost.to_le_bytes());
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
        wire[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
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
    fn decoder_rejects_duplicate_crossings_and_inbound_link_overflow() {
        let vertices = [
            Vec3::ZERO,
            Vec3::X,
            Vec3::Z,
            Vec3::X * 3.0,
            Vec3::X * 4.0,
            Vec3::X * 3.0 + Vec3::Z,
        ];
        let triangles = [[0, 1, 2], [3, 4, 5]];
        let row = |tag| LinkRow {
            start: vertices[0].to_array(),
            end: vertices[3].to_array(),
            cost_multiplier: 1.0,
            max_snap_distance: 0.0,
            tag,
            area: NavAreaId(0),
            bidirectional: false,
        };
        let cooked = |count, link: fn(u32) -> u32| {
            encode(
                vertices.iter().map(|vertex| vertex.to_array()),
                &triangles,
                &[NavAreaId(0); 2],
                &DEFAULT_AREA_COSTS,
                (0..count).map(|index| row(link(index))),
            )
        };
        assert!(matches!(
            NavMeshAsset::from_cooked(&cooked(2, |_| 0)),
            Err(NavMeshError::DuplicateLink(1))
        ));
        let mesh = NavMeshAsset::from_cooked(&cooked(64, |tag| tag)).unwrap();
        let mut nav = crate::NavMeshQuery::new(std::sync::Arc::new(mesh)).unwrap();
        let mut probe = OffMeshLink3d {
            start: vertices[3],
            end: vertices[0],
            bidirectional: false,
            cost_multiplier: 1.0,
            area: NavAreaId(0),
            tag: 64,
        };
        assert_eq!(
            nav.add_off_mesh_link(probe, 0.0),
            Err(crate::NavQueryError::LinkDegree(1))
        );
        probe.start = vertices[0];
        probe.end = vertices[3];
        probe.tag = 0;
        assert_eq!(
            nav.add_off_mesh_link(probe, 0.0),
            Err(crate::NavQueryError::DuplicateLink)
        );
        assert!(matches!(
            validate_cooked_nav_mesh(&cooked(65, |tag| tag)),
            Err(NavMeshError::LinkDegree(_))
        ));
    }

    #[test]
    fn v1_roundtrips_annotations_and_rejects_malformed_values() {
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
        assert_eq!(&wire[4..8], &1_u32.to_le_bytes());
        let mut unsupported = wire.clone();
        unsupported[4..8].copy_from_slice(&2_u32.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&unsupported),
            Err(NavMeshError::UnsupportedVersion(2))
        ));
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
        let area = HEADER_BYTES + TRIANGLE_BYTES * 4;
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
        let snap_distance = invalid.len() - link_bytes(3) + 7 * 4;
        invalid[snap_distance..snap_distance + 4].copy_from_slice(&0.0_f32.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&invalid),
            Err(NavMeshError::InvalidLink { index: 0, .. })
        ));
    }
}
