use std::{collections::BTreeMap, sync::Arc};

use hodox::{
    filter::{NavAreaId as Area, NavTraversalKind as Traversal},
    identity::{AgentProfile, OffMeshLinkId, WallClearanceConvention},
    wire::WireError,
};
use hodox_cook::{
    AuthoredLink, BinaryLimits, CookError, CookedBundle, ProfileProduct, RawMesh, TileGridSpec,
};

#[cfg(feature = "3d")]
use super::{LinkDeclaration, NavMesh3dAsset, OffMeshLink3d};
use super::{MAX_COORDINATE, MAX_ROWS, NavMeshError, validate_counts};
#[cfg(feature = "2d")]
use super::{NavMesh2dAsset, OffMeshLink2d};
use crate::{NavAreaId, NavTraversalKind, filter::AREA_COUNT};

// One product per standalone surface. Leave a margin around the legal coordinate
// range so even extreme source vertices are strictly inside the same tile.
const EXTENT: f64 = MAX_COORDINATE as f64 * 2.;
/// Grid for standalone meshes in the Nara source coordinate range.
pub const SURFACE_GRID: TileGridSpec = TileGridSpec::new([-EXTENT; 2], EXTENT * 2.);

#[derive(Clone, Debug)]
pub(super) struct Product<const D: usize> {
    bundle: Arc<CookedBundle<D>>,
    digest: [u8; 32],
    pub(super) profile: ProfileProduct,
}

impl From<CookError> for NavMeshError {
    fn from(error: CookError) -> Self {
        match error {
            CookError::NonManifoldEdge(edge) => Self::InvalidEdge(edge),
            CookError::Wire(_) | CookError::WrongProtocol => Self::InvalidCooked,
            _ => Self::Cook(error),
        }
    }
}

fn area(id: NavAreaId) -> Area {
    Area::new(id.0).expect("validated Nara area")
}

impl<const D: usize> Product<D> {
    fn checked(bundle: CookedBundle<D>) -> Result<Self, NavMeshError> {
        let digest = bundle.digest()?;
        let first = bundle
            .tiles
            .first_key_value()
            .ok_or(NavMeshError::InvalidCount)?
            .1;
        let profile = bundle.profiles[first.profile_index as usize];
        Ok(Self {
            bundle: Arc::new(bundle),
            digest,
            profile,
        })
    }

    pub(super) fn compile(
        vertices: Vec<[f64; D]>,
        triangles: &[[u32; 3]],
        profile: ProfileProduct,
    ) -> Result<Self, NavMeshError> {
        let mut bundle = RawMesh::new(vertices.clone(), triangles.to_vec(), profile.profile)
            .with_wall_clearance(profile.wall_clearance)
            .compile(SURFACE_GRID)?;
        // Slicing rotates fans and omits unused points. Retain source indices and
        // half-edge numbering for queries, including unreferenced grid corners.
        let tile = bundle
            .tiles
            .get_mut(&Default::default())
            .ok_or(NavMeshError::InvalidCooked)?;
        tile.vertex_sources = (0..vertices.len() as u64).map(|i| (i << 32) | i).collect();
        tile.vertices = vertices;
        if tile.triangles.len() != triangles.len() {
            return Err(NavMeshError::UnsupportedSurface);
        }
        tile.triangles.copy_from_slice(triangles);
        Self::checked(bundle)
    }

    pub(super) fn annotate(
        &mut self,
        areas: &[NavAreaId],
        costs: [f32; AREA_COUNT],
        links: impl Iterator<Item = AuthoredLink>,
    ) -> Result<(), NavMeshError> {
        let bundle = Arc::make_mut(&mut self.bundle);
        let mut areas = areas.iter().copied().map(area);
        for tile in bundle.tiles.values_mut() {
            tile.area_costs = costs.map(f64::from);
            for id in &mut tile.areas {
                *id = areas.next().expect("one area per face");
            }
        }
        bundle.links = links
            .enumerate()
            .map(|(i, link)| (OffMeshLinkId(i as u64), link))
            .collect();
        self.digest = bundle.digest()?;
        Ok(())
    }
}

#[cfg(feature = "3d")]
pub(super) fn default_profile() -> ProfileProduct {
    let p = AgentProfile::humanoid_default();
    // Programmatic XYZ surfaces historically admit every nonvertical slope.
    ProfileProduct {
        profile: AgentProfile::new(
            p.radius(),
            p.height(),
            p.max_climb(),
            std::f64::consts::FRAC_PI_2,
        )
        .unwrap(),
        wall_clearance: WallClearanceConvention::SolidBoundary,
    }
}

fn decode<const D: usize>(bytes: &[u8]) -> Result<CookedBundle<D>, NavMeshError> {
    CookedBundle::decode_with_limits(bytes, BinaryLimits::default()).map_err(|error| {
        match error {
            CookError::Wire(WireError::UnsupportedVersion) => {
                NavMeshError::UnsupportedVersion(u16::from_le_bytes([bytes[6], bytes[7]]).into())
            }
            // Hodox reports a dimension mismatch as NonCanonical. Section 1
            // starts after the 16-byte header, count and 9-byte directory entries.
            CookError::NonCanonical if bytes.get(17) == Some(&1) => {
                match bytes.get(17 + 9 * usize::from(bytes[16])).copied() {
                    Some(actual) if usize::from(actual) != D => NavMeshError::DimensionMismatch {
                        expected: D as u32,
                        actual: actual.into(),
                    },
                    _ => error.into(),
                }
            }
            _ => error.into(),
        }
    })
}

fn traversal(link: &AuthoredLink) -> NavTraversalKind {
    match link.traversal {
        Traversal::OffMesh(0) => NavTraversalKind::Linear,
        Traversal::OffMesh(1) => NavTraversalKind::Jump,
        Traversal::OffMesh(2) => NavTraversalKind::Ladder,
        Traversal::OffMesh(3) => NavTraversalKind::MovingPlatform,
        _ => NavTraversalKind::External,
    }
}

// The current query owns one indexed surface. Join exact seam endpoints only,
// never coincident walls. Differing products or stepped seams need a tiled world.
struct Surface<const D: usize> {
    vertices: Vec<[f64; D]>,
    triangles: Vec<[u32; 3]>,
    areas: Vec<NavAreaId>,
    costs: [f32; AREA_COUNT],
}

impl<const D: usize> Product<D> {
    fn surface(&self) -> Result<Surface<D>, NavMeshError> {
        let bundle = &self.bundle;
        if bundle.links.len() > MAX_ROWS {
            return Err(NavMeshError::TooManyLinks);
        }
        let (first_key, first) = bundle
            .tiles
            .first_key_value()
            .ok_or(NavMeshError::InvalidCount)?;
        let mut surface = Surface {
            vertices: Vec::new(),
            triangles: Vec::new(),
            areas: Vec::new(),
            costs: first.area_costs.map(|v| v as f32),
        };
        let mut offsets = BTreeMap::new();
        for (&key, tile) in &bundle.tiles {
            if key.variant.0 != 0
                || key.island != first_key.island
                || tile.profile_index != first.profile_index
                || tile.area_costs != first.area_costs
            {
                return Err(NavMeshError::UnsupportedSurface);
            }
            validate_counts(
                surface.vertices.len() + tile.vertices.len(),
                surface.triangles.len() + tile.triangles.len(),
            )?;
            let offset = surface.vertices.len() as u32;
            offsets.insert(key, offset);
            surface.vertices.extend_from_slice(&tile.vertices);
            surface
                .triangles
                .extend(tile.triangles.iter().map(|t| t.map(|v| v + offset)));
            surface
                .areas
                .extend(tile.areas.iter().map(|id| NavAreaId(id.index() as u8)));
        }
        if !bundle.seams.is_empty() {
            let mut parent: Vec<_> = (0..surface.vertices.len() as u32).collect();
            let edge = |key, (face, side): (u32, u8)| {
                let t = bundle.tiles[&key].triangles[face as usize];
                [side, (side + 1) % 3].map(|i| offsets[&key] + t[i as usize])
            };
            for seam in bundle.seams.values() {
                // A shared index opens the entire edge in the current query.
                // A partial crossing or interior step cannot be represented.
                let span = &seam.seam;
                if !matches!(span.interval, [0., 1.] | [1., 0.]) || span.outgoing != span.incoming {
                    return Err(NavMeshError::UnsupportedSurface);
                }
                let a = edge(seam.tile_a, seam.edge_a);
                let b = edge(seam.tile_b, seam.edge_b);
                for (i, j) in a.into_iter().zip(b.into_iter().rev()) {
                    if surface.vertices[i as usize] != surface.vertices[j as usize] {
                        return Err(NavMeshError::UnsupportedSurface);
                    }
                    let (i, j) = (root(&mut parent, i), root(&mut parent, j));
                    parent[j as usize] = i;
                }
            }
            for v in surface.triangles.iter_mut().flatten() {
                *v = root(&mut parent, *v);
            }
        }
        Ok(surface)
    }
}

fn root(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        let next = parent[i as usize];
        parent[i as usize] = parent[next as usize];
        i = next;
    }
    i
}

macro_rules! cooked_asset {
    ($asset:ty, $d:literal) => {
        impl $asset {
            /// Immutable source product, independent of runtime origin changes.
            pub fn bundle(&self) -> &CookedBundle<$d> {
                &self.product.bundle
            }
            /// BLAKE3 of the canonical frame without debug symbols.
            pub fn digest(&self) -> [u8; 32] {
                self.product.digest
            }
            pub fn profile_product(&self) -> ProfileProduct {
                self.product.profile
            }
            pub fn agent_profile(&self) -> AgentProfile {
                self.product.profile.profile
            }
            pub fn wall_clearance(&self) -> WallClearanceConvention {
                self.product.profile.wall_clearance
            }
            /// Use the same radius convention when building avoidance walls.
            pub fn avoidance_clearance(&self) -> hodox_avoid::WallClearanceConvention {
                use hodox_avoid::WallClearanceConvention as Avoid;
                match self.wall_clearance() {
                    WallClearanceConvention::SolidBoundary => Avoid::SolidBoundary,
                    WallClearanceConvention::ErodedAgentCenter => Avoid::ErodedAgentCenter,
                }
            }
            pub(crate) fn traversal_kinds(&self) -> impl Iterator<Item = NavTraversalKind> + '_ {
                self.bundle().links.values().map(traversal)
            }
            /// Encode one bare HODXBN v1 frame.
            #[must_use]
            pub fn encode_cooked(&self) -> Vec<u8> {
                self.bundle().encode().expect("validated immutable bundle")
            }
            #[must_use]
            pub fn to_cooked(&self) -> Vec<u8> {
                self.encode_cooked()
            }
            pub fn from_cooked(bytes: &[u8]) -> Result<Self, NavMeshError> {
                Self::from_bundle(decode(bytes)?)
            }
        }
    };
}

#[cfg(feature = "2d")]
cooked_asset!(NavMesh2dAsset, 2);
#[cfg(feature = "3d")]
cooked_asset!(NavMesh3dAsset, 3);

#[cfg(feature = "2d")]
impl NavMesh2dAsset {
    pub fn from_bundle(bundle: CookedBundle<2>) -> Result<Self, NavMeshError> {
        let product = Product::checked(bundle)?;
        let surface = product.surface()?;
        let xy = |[x, _, y]: [f64; 3]| nara_core::Vec2::new(x as f32, y as f32);
        let links = product
            .bundle
            .links
            .values()
            .map(|l| OffMeshLink2d {
                start: xy(l.start),
                end: xy(l.end),
                bidirectional: l.bidirectional,
                cost_multiplier: l.cost_multiplier as f32,
                max_snap_distance: l.max_snap_distance as f32,
                area: NavAreaId(l.area.index() as u8),
                tag: l.tag,
            })
            .collect();
        let vertices = surface
            .vertices
            .into_iter()
            .map(glam::DVec2::from_array)
            .collect();
        Self::from_points(vertices, surface.triangles, |_, _| Ok(product))?.resolve_navigation(
            surface.areas,
            surface.costs,
            links,
        )
    }
}

#[cfg(feature = "3d")]
impl NavMesh3dAsset {
    pub fn from_bundle(bundle: CookedBundle<3>) -> Result<Self, NavMeshError> {
        let product = Product::checked(bundle)?;
        let surface = product.surface()?;
        let links = product
            .bundle
            .links
            .values()
            .map(|l| LinkDeclaration {
                link: OffMeshLink3d {
                    start: glam::DVec3::from_array(l.start).as_vec3(),
                    end: glam::DVec3::from_array(l.end).as_vec3(),
                    bidirectional: l.bidirectional,
                    cost_multiplier: l.cost_multiplier as f32,
                    area: NavAreaId(l.area.index() as u8),
                    tag: l.tag,
                },
                max_snap_distance: l.max_snap_distance as f32,
            })
            .collect();
        let vertices = surface
            .vertices
            .into_iter()
            .map(glam::DVec3::from_array)
            .collect();
        Self::from_points(vertices, surface.triangles, |_, _| Ok(product))?.resolve_navigation(
            surface.areas,
            surface.costs,
            links,
        )
    }
}

fn coordinate(value: f32) -> f64 {
    if value == 0. { 0. } else { value.into() }
}

#[cfg(feature = "2d")]
pub(super) fn link2d(link: OffMeshLink2d) -> AuthoredLink {
    let point = |v: nara_core::Vec2| [coordinate(v.x), 0., coordinate(v.y)];
    AuthoredLink {
        start: point(link.start),
        end: point(link.end),
        bidirectional: link.bidirectional,
        cost_multiplier: link.cost_multiplier.into(),
        area: area(link.area),
        tag: link.tag,
        traversal: Traversal::OffMesh(0),
        max_snap_distance: coordinate(link.max_snap_distance),
    }
}

#[cfg(feature = "3d")]
pub(super) fn link3d(
    LinkDeclaration {
        link,
        max_snap_distance,
    }: LinkDeclaration,
) -> AuthoredLink {
    AuthoredLink {
        start: link.start.to_array().map(coordinate),
        end: link.end.to_array().map(coordinate),
        bidirectional: link.bidirectional,
        cost_multiplier: link.cost_multiplier.into(),
        area: area(link.area),
        tag: link.tag,
        traversal: Traversal::OffMesh(0),
        max_snap_distance: coordinate(max_snap_distance),
    }
}

#[cfg(all(test, feature = "3d"))]
mod tests {
    use super::*;
    use crate::filter::DEFAULT_AREA_COSTS;
    use nara_core::Vec3;

    #[test]
    fn signed_zero_has_one_encoding_and_subnormal_xz_area_is_rejected() {
        let make = |a, b| NavMesh3dAsset::new(vec![a, b, Vec3::Z], vec![[0, 1, 2]]);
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
        let mesh =
            NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let wire = mesh.to_cooked();
        assert_eq!(&wire[..8], b"HODXBN\x01\x00");
        let mesh = NavMesh3dAsset::from_cooked(&wire).unwrap();
        assert_eq!(mesh.digest(), mesh.bundle().digest().unwrap());
        assert_eq!(mesh.triangle_areas(), &[NavAreaId(0)]);
        assert_eq!(mesh.area_cost(NavAreaId(0)), Some(1.0));
        assert_eq!(mesh.off_mesh_links().len(), 0);
        assert_eq!(mesh.encode_cooked(), wire);
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&wire[..wire.len() - 1]),
            Err(NavMeshError::InvalidCooked)
        ));
        let mut trailing = wire;
        trailing.push(0);
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&trailing),
            Err(NavMeshError::InvalidCooked)
        ));
        assert!(matches!(
            NavMesh3dAsset::new(mesh.vertices().into(), vec![[0, 1, 3]]),
            Err(NavMeshError::InvalidTriangle(0))
        ));
        assert!(matches!(
            NavMesh3dAsset::new(mesh.vertices().into(), vec![[0, 1, 2], [0, 2, 1]]),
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
        let mesh = NavMesh3dAsset::new(vertices.into(), triangles.into()).unwrap();
        let cooked = |count, tag: fn(u32) -> u32| {
            let mut bundle = mesh.bundle().clone();
            for i in 0..count {
                bundle.links.insert(
                    OffMeshLinkId(i as u64),
                    AuthoredLink {
                        start: [0.; 3],
                        end: [3., 0., 0.],
                        bidirectional: false,
                        cost_multiplier: 1.,
                        max_snap_distance: 0.,
                        tag: tag(i),
                        area: Area::DEFAULT,
                        traversal: Traversal::OffMesh(0),
                    },
                );
            }
            bundle.encode().unwrap()
        };
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&cooked(2, |_| 0)),
            Err(NavMeshError::DuplicateLink(1))
        ));
        let mesh = NavMesh3dAsset::from_cooked(&cooked(64, |tag| tag)).unwrap();
        let mut nav = crate::NavMesh3dQuery::new(std::sync::Arc::new(mesh)).unwrap();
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
            NavMesh3dAsset::from_cooked(&cooked(65, |tag| tag)),
            Err(NavMeshError::LinkDegree(_))
        ));
    }

    #[test]
    fn v1_roundtrips_annotations_and_rejects_malformed_values() {
        let mut costs = DEFAULT_AREA_COSTS;
        costs[3] = 2.5;
        let mesh = NavMesh3dAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]])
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
        assert_eq!(&wire[..8], b"HODXBN\x01\x00");
        let mut unsupported = wire.clone();
        unsupported[6..8].copy_from_slice(&2_u16.to_le_bytes());
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&unsupported),
            Err(NavMeshError::UnsupportedVersion(2))
        ));
        assert_eq!(NavMesh3dAsset::from_cooked(&wire).unwrap(), mesh);
        assert_eq!(
            NavMesh3dAsset::from_cooked(&wire).unwrap().encode_cooked(),
            wire
        );
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&wire[..wire.len() - 1]),
            Err(NavMeshError::InvalidCooked)
        ));

        let mut jump = mesh.bundle().clone();
        jump.links.get_mut(&OffMeshLinkId(0)).unwrap().traversal = Traversal::OffMesh(1);
        let jump = jump.encode().unwrap();
        let decoded = NavMesh3dAsset::from_cooked(&jump).unwrap();
        assert_eq!(decoded.to_cooked(), jump);
        let query = crate::NavMesh3dQuery::new(Arc::new(decoded)).unwrap();
        assert_eq!(
            query.off_mesh_link_kind(query.off_mesh_link_ids()[0]),
            Some(NavTraversalKind::Jump)
        );
        let mut invalid = mesh.bundle().clone();
        invalid
            .links
            .get_mut(&OffMeshLinkId(0))
            .unwrap()
            .max_snap_distance = 0.;
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&invalid.encode().unwrap()),
            Err(NavMeshError::InvalidLink { index: 0, .. })
        ));
        let mut invalid = wire;
        let snap = invalid.len() - 8;
        invalid[snap..].copy_from_slice(&f64::NAN.to_le_bytes());
        assert!(NavMesh3dAsset::from_cooked(&invalid).is_err());
    }

    #[test]
    fn validates_seams_and_strips_debug_symbols_for_identity() {
        let mut bundle = RawMesh::new(
            vec![[0., 0., 0.], [2., 0., 0.], [0., 0., 1.]],
            vec![[0, 1, 2]],
            AgentProfile::humanoid_default(),
        )
        .compile(TileGridSpec::origin_zero(1.))
        .unwrap();
        let mut bytes = bundle.encode().unwrap();
        let mesh = NavMesh3dAsset::from_cooked(&bytes).unwrap();
        assert_eq!(mesh.encode_cooked(), bytes);
        let mut partial = bundle.clone();
        partial.seams.values_mut().next().unwrap().seam.interval = [0.25, 0.75];
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&partial.encode().unwrap()),
            Err(NavMeshError::UnsupportedSurface)
        ));
        bundle.debug_symbols = Some(BTreeMap::from([(1, "floor".into())]));
        assert_eq!(
            mesh.digest(),
            NavMesh3dAsset::from_bundle(bundle).unwrap().digest()
        );
        // Change the first seam key without changing its border witness.
        let mut seams = 17 + 9 * usize::from(bytes[16]);
        for entry in bytes[17..].as_chunks::<9>().0.iter().take(3) {
            seams += u64::from_le_bytes(entry[1..].try_into().unwrap()) as usize;
        }
        bytes[seams + 8] ^= 1;
        assert!(matches!(
            NavMesh3dAsset::from_cooked(&bytes),
            Err(NavMeshError::Cook(CookError::InvalidSeam))
        ));
    }
}
