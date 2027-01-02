use std::collections::HashMap;

use nara_core::{UVec3, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform;
use thiserror::Error;

/// Single point-probe buoyancy sample with an authored displacement volume and draft height.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct BuoyancyProbe3d {
    /// Probe offset in body-local space (m).
    pub offset: Vec3,
    /// Full displaced volume at maximum draft (m³).
    pub volume: f32,
    /// Vertical draft distance over which volume ramps from zero to full (m).
    pub draft: f32,
}

impl Default for BuoyancyProbe3d {
    fn default() -> Self {
        Self {
            offset: Vec3::ZERO,
            volume: 0.01,
            draft: 0.25,
        }
    }
}

/// Spherical pontoon buoyancy element using exact spherical-cap displaced volume and centroid.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct BuoyancyPontoon3d {
    /// Sphere center offset in body-local space (m).
    pub offset: Vec3,
    /// Sphere radius in meters.
    pub radius: f32,
}

impl Default for BuoyancyPontoon3d {
    fn default() -> Self {
        Self {
            offset: Vec3::ZERO,
            radius: 0.12,
        }
    }
}

/// Typed validation errors for [`HydrostaticHull3d`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HydrostaticHullError {
    #[error("hydrostatic hull requires at least 4 vertices and 4 triangles")]
    TooFewPrimitives,
    #[error("hydrostatic hull vertex {index} is non-finite")]
    NonFiniteVertex { index: usize },
    #[error("hydrostatic hull vertex {duplicate} duplicates position of vertex {first}")]
    DuplicateVertex { first: usize, duplicate: usize },
    #[error("hydrostatic hull vertex {index} is unreferenced by any triangle")]
    UnreferencedVertex { index: usize },
    #[error("hydrostatic hull triangle {triangle} references out-of-bounds vertex {vertex}")]
    IndexOutOfBounds { triangle: usize, vertex: u32 },
    #[error("hydrostatic hull triangle {triangle} is degenerate")]
    DegenerateTriangle { triangle: usize },
    #[error("hydrostatic hull edge ({a}, {b}) is non-manifold")]
    NonManifoldEdge { a: u32, b: u32 },
    #[error("hydrostatic hull edge ({a}, {b}) is an open boundary")]
    OpenBoundary { a: u32, b: u32 },
    #[error("hydrostatic hull vertex {vertex} is non-manifold (pinched/bowtie fan)")]
    NonManifoldVertex { vertex: u32 },
    #[error("hydrostatic hull shell encloses zero volume")]
    ZeroVolume,
    #[error("hydrostatic hull shell has inward winding (negative signed volume)")]
    InwardWinding,
}

/// Closed, outward-wound 2-manifold triangle mesh in body-local coordinates for exact hydrostatic
/// pressure integration.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct HydrostaticHull3d {
    pub vertices: Vec<Vec3>,
    pub triangles: Vec<UVec3>,
}

impl HydrostaticHull3d {
    /// Validates and constructs an outward-wound closed 2-manifold hull mesh.
    pub fn new(vertices: Vec<Vec3>, triangles: Vec<UVec3>) -> Result<Self, HydrostaticHullError> {
        let hull = Self {
            vertices,
            triangles,
        };
        hull.validate()?;
        Ok(hull)
    }

    /// Builds a validated outward-wound box hull centered at the local origin.
    pub fn from_box(half_extents: Vec3) -> Result<Self, HydrostaticHullError> {
        if !half_extents.is_finite() {
            return Err(HydrostaticHullError::NonFiniteVertex { index: 0 });
        }
        let h = half_extents;
        if h.x <= 0.0 || h.y <= 0.0 || h.z <= 0.0 {
            return Err(HydrostaticHullError::ZeroVolume);
        }
        let vertices = vec![
            Vec3::new(-h.x, -h.y, -h.z),
            Vec3::new(h.x, -h.y, -h.z),
            Vec3::new(h.x, h.y, -h.z),
            Vec3::new(-h.x, h.y, -h.z),
            Vec3::new(-h.x, -h.y, h.z),
            Vec3::new(h.x, -h.y, h.z),
            Vec3::new(h.x, h.y, h.z),
            Vec3::new(-h.x, h.y, h.z),
        ];
        // Outward CCW faces in right-handed coordinates.
        let triangles = vec![
            UVec3::new(0, 3, 2),
            UVec3::new(0, 2, 1),
            UVec3::new(4, 5, 6),
            UVec3::new(4, 6, 7),
            UVec3::new(0, 4, 7),
            UVec3::new(0, 7, 3),
            UVec3::new(1, 2, 6),
            UVec3::new(1, 6, 5),
            UVec3::new(0, 1, 5),
            UVec3::new(0, 5, 4),
            UVec3::new(3, 7, 6),
            UVec3::new(3, 6, 2),
        ];
        Self::new(vertices, triangles)
    }

    /// Validates that every connected shell in this mesh is a welded, closed, outward-wound,
    /// non-degenerate 2-manifold with no duplicate or unreferenced vertices, no non-manifold
    /// edges or pinched vertices, and strictly positive enclosed volume per shell.
    pub fn validate(&self) -> Result<(), HydrostaticHullError> {
        const WELD_EPS: f64 = 1.0e-6;
        const WELD_EPS_SQ: f64 = WELD_EPS * WELD_EPS;
        const MAX_GRID_COORD: f64 = 1.0e9;

        if self.vertices.len() < 4 || self.triangles.len() < 4 {
            return Err(HydrostaticHullError::TooFewPrimitives);
        }

        // 1. Finite and spatially welded (no duplicate vertex positions).
        let mut spatial_grid: HashMap<(i64, i64, i64), Vec<usize>> =
            HashMap::with_capacity(self.vertices.len());
        let mut large_exact: HashMap<[u32; 3], usize> = HashMap::new();
        for (index, &vertex) in self.vertices.iter().enumerate() {
            if !vertex.is_finite() {
                return Err(HydrostaticHullError::NonFiniteVertex { index });
            }
            let p = vertex.as_dvec3();
            if p.x.abs() <= MAX_GRID_COORD
                && p.y.abs() <= MAX_GRID_COORD
                && p.z.abs() <= MAX_GRID_COORD
            {
                let cx = (p.x / WELD_EPS).floor() as i64;
                let cy = (p.y / WELD_EPS).floor() as i64;
                let cz = (p.z / WELD_EPS).floor() as i64;
                for dz in -1..=1 {
                    for dy in -1..=1 {
                        for dx in -1..=1 {
                            if let Some(bucket) = spatial_grid.get(&(cx + dx, cy + dy, cz + dz)) {
                                for &first in bucket {
                                    let other = self.vertices[first].as_dvec3();
                                    if (p - other).length_squared() <= WELD_EPS_SQ {
                                        return Err(HydrostaticHullError::DuplicateVertex {
                                            first,
                                            duplicate: index,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                spatial_grid.entry((cx, cy, cz)).or_default().push(index);
            } else {
                let bits = [
                    if vertex.x == 0.0 {
                        0
                    } else {
                        vertex.x.to_bits()
                    },
                    if vertex.y == 0.0 {
                        0
                    } else {
                        vertex.y.to_bits()
                    },
                    if vertex.z == 0.0 {
                        0
                    } else {
                        vertex.z.to_bits()
                    },
                ];
                if let Some(&first) = large_exact.get(&bits) {
                    return Err(HydrostaticHullError::DuplicateVertex {
                        first,
                        duplicate: index,
                    });
                }
                large_exact.insert(bits, index);
            }
        }

        // 2. Validate triangles, directed 2-manifold edges, and vertex incidence.
        let vertex_count = self.vertices.len();
        let tri_count = self.triangles.len();
        let mut vertex_tri_count = vec![0usize; vertex_count];
        let mut vertex_first_tri = vec![None::<usize>; vertex_count];
        let mut edges: HashMap<(u32, u32), (Option<usize>, Option<usize>)> =
            HashMap::with_capacity(tri_count * 3 / 2);

        for (triangle, tri) in self.triangles.iter().enumerate() {
            let indices = [tri.x, tri.y, tri.z];
            for vertex in indices {
                if vertex as usize >= vertex_count {
                    return Err(HydrostaticHullError::IndexOutOfBounds { triangle, vertex });
                }
            }
            if indices[0] == indices[1] || indices[1] == indices[2] || indices[2] == indices[0] {
                return Err(HydrostaticHullError::DegenerateTriangle { triangle });
            }
            let p0 = self.vertices[indices[0] as usize].as_dvec3();
            let p1 = self.vertices[indices[1] as usize].as_dvec3();
            let p2 = self.vertices[indices[2] as usize].as_dvec3();
            let cross = (p1 - p0).cross(p2 - p0);
            if !cross.is_finite() || cross.length_squared() <= 1.0e-18 {
                return Err(HydrostaticHullError::DegenerateTriangle { triangle });
            }

            for vertex in indices {
                let v = vertex as usize;
                vertex_tri_count[v] += 1;
                if vertex_first_tri[v].is_none() {
                    vertex_first_tri[v] = Some(triangle);
                }
            }

            for (u, v) in [
                (indices[0], indices[1]),
                (indices[1], indices[2]),
                (indices[2], indices[0]),
            ] {
                let (key, forward) = if u < v {
                    ((u, v), true)
                } else {
                    ((v, u), false)
                };
                let slot = edges.entry(key).or_insert((None, None));
                let target = if forward { &mut slot.0 } else { &mut slot.1 };
                if target.is_some() {
                    return Err(HydrostaticHullError::NonManifoldEdge { a: key.0, b: key.1 });
                }
                *target = Some(triangle);
            }
        }

        // Every edge must have exactly one forward and one reverse incident triangle.
        let mut tri_neighbors = vec![[usize::MAX; 3]; tri_count];
        for (&(a, b), &(fwd, rev)) in &edges {
            let (Some(t_fwd), Some(t_rev)) = (fwd, rev) else {
                return Err(HydrostaticHullError::OpenBoundary { a, b });
            };
            for (t, other) in [(t_fwd, t_rev), (t_rev, t_fwd)] {
                let tri = self.triangles[t];
                let slot = if (tri.x == a && tri.y == b) || (tri.x == b && tri.y == a) {
                    0
                } else if (tri.y == a && tri.z == b) || (tri.y == b && tri.z == a) {
                    1
                } else {
                    2
                };
                tri_neighbors[t][slot] = other;
            }
        }

        // 3. Reject unreferenced vertices and pinched/bowtie non-manifold vertices.
        for (v_idx, &count) in vertex_tri_count.iter().enumerate() {
            let Some(start_tri) = vertex_first_tri[v_idx] else {
                return Err(HydrostaticHullError::UnreferencedVertex { index: v_idx });
            };
            let v = v_idx as u32;
            let mut current = start_tri;
            let mut visited = 0usize;
            loop {
                visited += 1;
                if visited > count {
                    return Err(HydrostaticHullError::NonManifoldVertex { vertex: v });
                }
                let tri = self.triangles[current];
                // Outgoing edge from `v` in `current` is `(v, next_v)`.
                let next_v = if tri.x == v {
                    tri.y
                } else if tri.y == v {
                    tri.z
                } else {
                    tri.x
                };
                // Adjacent triangle shares the opposite directed edge `(next_v, v)`.
                let key = if v < next_v { (v, next_v) } else { (next_v, v) };
                let &(fwd, rev) = edges
                    .get(&key)
                    .ok_or(HydrostaticHullError::NonManifoldVertex { vertex: v })?;
                let next_tri = if v < next_v { rev } else { fwd }
                    .ok_or(HydrostaticHullError::NonManifoldVertex { vertex: v })?;
                current = next_tri;
                if current == start_tri {
                    break;
                }
            }
            if visited != count {
                return Err(HydrostaticHullError::NonManifoldVertex { vertex: v });
            }
        }

        // 4. Verify each connected shell independently has strictly positive outward volume.
        let mut seen = vec![false; tri_count];
        let mut stack = Vec::new();
        for seed in 0..tri_count {
            if seen[seed] {
                continue;
            }
            seen[seed] = true;
            stack.push(seed);
            let origin = self.vertices[self.triangles[seed].x as usize].as_dvec3();
            let mut signed_volume_6 = 0.0_f64;
            while let Some(t) = stack.pop() {
                let tri = self.triangles[t];
                let p0 = self.vertices[tri.x as usize].as_dvec3() - origin;
                let p1 = self.vertices[tri.y as usize].as_dvec3() - origin;
                let p2 = self.vertices[tri.z as usize].as_dvec3() - origin;
                signed_volume_6 += p0.dot(p1.cross(p2));
                for neighbor in tri_neighbors[t] {
                    if neighbor < tri_count && !seen[neighbor] {
                        seen[neighbor] = true;
                        stack.push(neighbor);
                    }
                }
            }
            let volume = signed_volume_6 / 6.0;
            if !volume.is_finite() || volume.abs() <= 1.0e-12 {
                return Err(HydrostaticHullError::ZeroVolume);
            }
            if volume < 0.0 {
                return Err(HydrostaticHullError::InwardWinding);
            }
        }

        Ok(())
    }

    /// Computes the signed enclosed volume of this hull in cubic meters.
    #[must_use]
    pub fn volume(&self) -> f64 {
        let Some(first) = self.vertices.first() else {
            return 0.0;
        };
        let origin = first.as_dvec3();
        let mut signed_volume_6 = 0.0_f64;
        for tri in &self.triangles {
            let (Some(v0), Some(v1), Some(v2)) = (
                self.vertices.get(tri.x as usize),
                self.vertices.get(tri.y as usize),
                self.vertices.get(tri.z as usize),
            ) else {
                return 0.0;
            };
            let p0 = v0.as_dvec3() - origin;
            let p1 = v1.as_dvec3() - origin;
            let p2 = v2.as_dvec3() - origin;
            signed_volume_6 += p0.dot(p1.cross(p2));
        }
        signed_volume_6 / 6.0
    }
}

/// Physical buoyancy geometry model evaluated by [`WaterFloater3d`].
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub enum BuoyancyModel3d {
    #[schema(discriminant = 0)]
    PointProbes(Vec<BuoyancyProbe3d>),
    #[schema(discriminant = 1)]
    SpherePontoons(Vec<BuoyancyPontoon3d>),
    #[schema(discriminant = 2)]
    HydrostaticHull(HydrostaticHull3d),
}

/// Samples water under a dynamic body and applies physical hydrostatic buoyancy and drag through
/// the physics step force accumulator.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WaterFloater3d",
    version = 1,
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform)]
pub struct WaterFloater3d {
    pub model: BuoyancyModel3d,
    /// Fluid density in kg/m³ (`1000.0` for fresh water, `1025.0` for seawater).
    pub fluid_density: f32,
    /// Linear hydrodynamic drag coefficient.
    pub linear_drag: f32,
    /// Quadratic hydrodynamic form-drag coefficient.
    pub quadratic_drag: f32,
    /// Angular hydrodynamic damping rate coefficient (1/s).
    pub angular_drag: f32,
    pub enabled: bool,
}

impl Default for WaterFloater3d {
    fn default() -> Self {
        Self::from_pontoons(vec![BuoyancyPontoon3d::default()])
    }
}

impl WaterFloater3d {
    pub const FRESH_WATER_DENSITY: f32 = 1000.0;
    pub const SEAWATER_DENSITY: f32 = 1025.0;

    /// Builds a floater backed by spherical pontoons in fresh water.
    #[must_use]
    pub fn from_pontoons(pontoons: Vec<BuoyancyPontoon3d>) -> Self {
        Self {
            model: BuoyancyModel3d::SpherePontoons(pontoons),
            fluid_density: Self::FRESH_WATER_DENSITY,
            linear_drag: 0.5,
            quadratic_drag: 0.5,
            angular_drag: 1.5,
            enabled: true,
        }
    }

    /// Builds a floater backed by explicit point probes in fresh water.
    #[must_use]
    pub fn from_probes(probes: Vec<BuoyancyProbe3d>) -> Self {
        Self {
            model: BuoyancyModel3d::PointProbes(probes),
            fluid_density: Self::FRESH_WATER_DENSITY,
            linear_drag: 0.5,
            quadratic_drag: 0.5,
            angular_drag: 1.5,
            enabled: true,
        }
    }

    /// Builds a floater backed by a validated [`HydrostaticHull3d`] in fresh water.
    #[must_use]
    pub fn from_hull(hull: HydrostaticHull3d) -> Self {
        Self {
            model: BuoyancyModel3d::HydrostaticHull(hull),
            fluid_density: Self::FRESH_WATER_DENSITY,
            linear_drag: 0.5,
            quadratic_drag: 0.5,
            angular_drag: 1.5,
            enabled: true,
        }
    }

    /// Validates an outward-wound closed triangle mesh and constructs a hull floater.
    pub fn from_hull_mesh(
        vertices: Vec<Vec3>,
        triangles: Vec<UVec3>,
    ) -> Result<Self, HydrostaticHullError> {
        HydrostaticHull3d::new(vertices, triangles).map(Self::from_hull)
    }

    /// Four spherical pontoons placed at the corners of `half_extents` on local `Y = draft_offset_y`.
    #[must_use]
    pub fn box_pontoons(half_extents: Vec3, draft_offset_y: f32, radius: f32) -> Self {
        let pontoons = [-1.0, 1.0]
            .into_iter()
            .flat_map(|x| {
                [-1.0, 1.0].into_iter().map(move |z| BuoyancyPontoon3d {
                    offset: Vec3::new(x * half_extents.x, draft_offset_y, z * half_extents.z),
                    radius,
                })
            })
            .collect();
        Self::from_pontoons(pontoons)
    }

    /// Returns the local-space sample offsets associated with this floater's geometry model.
    #[must_use]
    pub fn probe_offsets(&self) -> Vec<Vec3> {
        match &self.model {
            BuoyancyModel3d::PointProbes(probes) => probes.iter().map(|p| p.offset).collect(),
            BuoyancyModel3d::SpherePontoons(pontoons) => {
                pontoons.iter().map(|p| p.offset).collect()
            }
            BuoyancyModel3d::HydrostaticHull(hull) => hull.vertices.clone(),
        }
    }

    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        crate::validation::positive("fluid_density", self.fluid_density)?;
        crate::validation::nonnegative_field("linear_drag", self.linear_drag)?;
        crate::validation::nonnegative_field("quadratic_drag", self.quadratic_drag)?;
        crate::validation::nonnegative_field("angular_drag", self.angular_drag)?;
        match &self.model {
            BuoyancyModel3d::PointProbes(probes) => {
                for probe in probes {
                    crate::validation::require(
                        "model",
                        probe.offset.is_finite()
                            && probe.volume.is_finite()
                            && probe.volume > 0.0
                            && probe.draft.is_finite()
                            && probe.draft > 0.0,
                        "finite point probe offsets with positive volume and draft",
                    )?;
                }
            }
            BuoyancyModel3d::SpherePontoons(pontoons) => {
                for pontoon in pontoons {
                    crate::validation::require(
                        "model",
                        pontoon.offset.is_finite()
                            && pontoon.radius.is_finite()
                            && pontoon.radius > 0.0,
                        "finite sphere pontoon offsets with positive radius",
                    )?;
                }
            }
            BuoyancyModel3d::HydrostaticHull(hull) => {
                hull.validate()
                    .map_err(|err| ComponentCodecError::invalid_field("model", err.to_string()))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_box_hull() -> HydrostaticHull3d {
        HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap()
    }

    #[test]
    fn from_box_builds_valid_outward_closed_manifold_with_exact_volume() {
        let hull = unit_box_hull();
        assert_eq!(hull.vertices.len(), 8);
        assert_eq!(hull.triangles.len(), 12);
        assert!((hull.volume() - 1.0).abs() < 1.0e-12);
        assert!(hull.validate().is_ok());

        let floater = WaterFloater3d::from_hull(hull.clone());
        assert_eq!(floater.probe_offsets(), hull.vertices);
        assert!(floater.encode_component().is_ok());
    }

    #[test]
    fn manifold_validator_rejects_full_error_matrix() {
        // 1. TooFewPrimitives
        assert_eq!(
            HydrostaticHull3d::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![UVec3::new(0, 1, 2)]
            ),
            Err(HydrostaticHullError::TooFewPrimitives)
        );

        // 2. NonFiniteVertex
        let mut non_finite = unit_box_hull();
        non_finite.vertices[3] = Vec3::new(0.0, f32::NAN, 0.0);
        assert_eq!(
            non_finite.validate(),
            Err(HydrostaticHullError::NonFiniteVertex { index: 3 })
        );

        // 3. IndexOutOfBounds
        let mut oob = unit_box_hull();
        oob.triangles[2] = UVec3::new(0, 1, 99);
        assert_eq!(
            oob.validate(),
            Err(HydrostaticHullError::IndexOutOfBounds {
                triangle: 2,
                vertex: 99,
            })
        );

        // 4. DegenerateTriangle (repeated index and collinear vertices)
        let mut repeated = unit_box_hull();
        repeated.triangles[0] = UVec3::new(0, 0, 2);
        assert_eq!(
            repeated.validate(),
            Err(HydrostaticHullError::DegenerateTriangle { triangle: 0 })
        );

        let mut collinear = unit_box_hull();
        collinear.vertices.push(Vec3::new(0.0, -0.5, -0.5));
        collinear.triangles[1] = UVec3::new(0, 8, 1);
        assert_eq!(
            collinear.validate(),
            Err(HydrostaticHullError::DegenerateTriangle { triangle: 1 })
        );

        // 5. OpenBoundary (missing face)
        let mut open = unit_box_hull();
        open.triangles.pop();
        assert!(matches!(
            open.validate(),
            Err(HydrostaticHullError::OpenBoundary { .. })
        ));

        // 6. NonManifoldEdge (extra triangle sharing an edge)
        let mut non_manifold = unit_box_hull();
        non_manifold.triangles.push(UVec3::new(0, 1, 2));
        assert!(matches!(
            non_manifold.validate(),
            Err(HydrostaticHullError::NonManifoldEdge { .. })
        ));

        // 7. InwardWinding (all triangles reversed)
        let mut inward = unit_box_hull();
        for tri in &mut inward.triangles {
            *tri = UVec3::new(tri.x, tri.z, tri.y);
        }
        assert_eq!(inward.validate(), Err(HydrostaticHullError::InwardWinding));

        // 8. ZeroVolume (coplanar tetrahedron: closed 2-manifold with non-degenerate faces and 0 volume)
        let flat_verts = vec![
            Vec3::new(-1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, -1.0),
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(-1.0, 0.0, 1.0),
        ];
        let flat_tris = vec![
            UVec3::new(0, 3, 2),
            UVec3::new(0, 2, 1),
            UVec3::new(0, 1, 3),
            UVec3::new(1, 2, 3),
        ];
        assert_eq!(
            HydrostaticHull3d::new(flat_verts, flat_tris),
            Err(HydrostaticHullError::ZeroVolume)
        );

        // 9. Unwelded duplicate vertices (24 separate vertices for 6 box faces)
        let welded = unit_box_hull();
        let mut unwelded_verts = Vec::new();
        let mut unwelded_tris = Vec::new();
        for tri in &welded.triangles {
            let base = unwelded_verts.len() as u32;
            unwelded_verts.push(welded.vertices[tri.x as usize]);
            unwelded_verts.push(welded.vertices[tri.y as usize]);
            unwelded_verts.push(welded.vertices[tri.z as usize]);
            unwelded_tris.push(UVec3::new(base, base + 1, base + 2));
        }
        assert!(matches!(
            HydrostaticHull3d::new(unwelded_verts, unwelded_tris),
            Err(HydrostaticHullError::DuplicateVertex { .. })
        ));

        // 10. Duplicate closed box shell with independent indices (must not double buoyancy)
        let box_a = unit_box_hull();
        let mut dup_verts = box_a.vertices.clone();
        dup_verts.extend(box_a.vertices.iter().copied());
        let mut dup_tris = box_a.triangles.clone();
        dup_tris.extend(box_a.triangles.iter().map(|t| *t + UVec3::splat(8)));
        assert!(matches!(
            HydrostaticHull3d::new(dup_verts, dup_tris),
            Err(HydrostaticHullError::DuplicateVertex { .. })
        ));

        // 11. Unreferenced extra vertex
        let mut unref = unit_box_hull();
        unref.vertices.push(Vec3::new(5.0, 5.0, 5.0));
        assert_eq!(
            unref.validate(),
            Err(HydrostaticHullError::UnreferencedVertex { index: 8 })
        );

        // 12. Bowtie / pinched non-manifold vertex joining two closed boxes at vertex 6
        let box_a = unit_box_hull();
        let mut bowtie_verts = box_a.vertices.clone();
        // Second box shifted by (+1, +1, +1) so its vertex 0 coincides with box_a's vertex 6 (+0.5, +0.5, +0.5).
        let shift = Vec3::ONE;
        let mut map = [0u32; 8];
        map[0] = 6;
        for (i, &v) in box_a.vertices.iter().enumerate().skip(1) {
            map[i] = bowtie_verts.len() as u32;
            bowtie_verts.push(v + shift);
        }
        let mut bowtie_tris = box_a.triangles.clone();
        bowtie_tris.extend(
            box_a
                .triangles
                .iter()
                .map(|t| UVec3::new(map[t.x as usize], map[t.y as usize], map[t.z as usize])),
        );
        assert_eq!(
            HydrostaticHull3d::new(bowtie_verts, bowtie_tris),
            Err(HydrostaticHullError::NonManifoldVertex { vertex: 6 })
        );

        // 13. Disconnected shell with net positive total volume (+1.0 - 0.125 = +0.875)
        //     where the smaller shell is inward-wound -> must reject per component.
        let large = HydrostaticHull3d::from_box(Vec3::splat(0.5)).unwrap();
        let small = HydrostaticHull3d::from_box(Vec3::splat(0.25)).unwrap();
        let mut mixed_verts = large.vertices.clone();
        let base = mixed_verts.len() as u32;
        mixed_verts.extend(small.vertices.iter().map(|&v| v + Vec3::X * 3.0));
        let mut mixed_tris = large.triangles.clone();
        mixed_tris.extend(
            small
                .triangles
                .iter()
                .map(|t| UVec3::new(base + t.x, base + t.z, base + t.y)),
        );
        assert_eq!(
            HydrostaticHull3d::new(mixed_verts, mixed_tris),
            Err(HydrostaticHullError::InwardWinding)
        );

        // 14. Two disjoint valid outward-wound shells (e.g. twin-hull catamaran) are accepted.
        let mut twin_verts = large.vertices.clone();
        let base = twin_verts.len() as u32;
        twin_verts.extend(small.vertices.iter().map(|&v| v + Vec3::X * 3.0));
        let mut twin_tris = large.triangles.clone();
        twin_tris.extend(small.triangles.iter().map(|t| *t + UVec3::splat(base)));
        let twin = HydrostaticHull3d::new(twin_verts, twin_tris).unwrap();
        assert!((twin.volume() - 1.125).abs() < 1.0e-12);
    }

    #[test]
    fn water_floater_schema_rejects_invalid_fields_and_invalid_hulls() {
        let bad_density = WaterFloater3d {
            fluid_density: 0.0,
            ..Default::default()
        };
        assert!(bad_density.encode_component().is_err());

        let bad_drag = WaterFloater3d {
            quadratic_drag: -0.1,
            ..Default::default()
        };
        assert!(bad_drag.encode_component().is_err());

        let mut bad_pontoon = WaterFloater3d::from_pontoons(vec![BuoyancyPontoon3d {
            offset: Vec3::ZERO,
            radius: 0.0,
        }]);
        assert!(bad_pontoon.encode_component().is_err());
        bad_pontoon.model = BuoyancyModel3d::PointProbes(vec![BuoyancyProbe3d {
            offset: Vec3::ZERO,
            volume: -1.0,
            draft: 0.5,
        }]);
        assert!(bad_pontoon.encode_component().is_err());

        let mut open = unit_box_hull();
        open.triangles.pop();
        let bad_hull = WaterFloater3d::from_hull(open);
        assert!(bad_hull.encode_component().is_err());
    }
}
