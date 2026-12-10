//! Voxelized hierarchical approximate convex decomposition for cooked collision meshes.

use nara_asset::{
    import_settings_serde as serde,
    model::{MeshAsset, MeshTopology},
};
use nara_core::Vec3;

use super::{
    ConvexHull3d, GeometryOptimizationError,
    convex::{BOX_INDICES, Hull, box_corners},
};

mod voxels;
use voxels::{Cell, Grid, hull_points};

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", default, deny_unknown_fields)]
pub struct VhacdSettings {
    /// Number of cells along the longest mesh axis.
    pub resolution: u32,
    /// Fraction of the initial hull volume allowed between a part's voxels and its hull.
    pub concavity: f32,
    pub max_convex_hulls: usize,
    pub max_vertices_per_hull: usize,
}

impl Default for VhacdSettings {
    fn default() -> Self {
        Self {
            resolution: 32,
            concavity: 0.01,
            max_convex_hulls: 8,
            max_vertices_per_hull: 32,
        }
    }
}

impl VhacdSettings {
    pub fn validate(self) -> Result<Self, GeometryOptimizationError> {
        if !(16..=64).contains(&self.resolution)
            || !(0.0..=1.0).contains(&self.concavity)
            || !(1..=32).contains(&self.max_convex_hulls)
            || !(8..=64).contains(&self.max_vertices_per_hull)
        {
            return Err(GeometryOptimizationError::InvalidSettings(
                "VHACD resolution, concavity, hull count, or hull vertex limit is invalid",
            ));
        }
        Ok(self)
    }
}

/// Decomposes a mesh into bounding convex collision pieces at the specified voxel resolution.
/// Closed components fill their enclosed voxels using crossing parity. Open components use the
/// rasterized shell, which gives planar surfaces a one-voxel collision thickness. Degenerate
/// faces and undrawn index ranges contribute no occupancy.
/// Cut candidates are ranked by bounding-box volume and compared using their actual hull volumes.
/// Both the hierarchy and the hull vertex budget are deterministic.
pub fn vhacd_decompose_mesh(
    mesh: &MeshAsset,
    settings: VhacdSettings,
) -> Result<Vec<ConvexHull3d>, GeometryOptimizationError> {
    if mesh.topology() != MeshTopology::TriangleList {
        return Err(GeometryOptimizationError::UnsupportedTopology);
    }
    vhacd_decompose_triangles(mesh_triangles(mesh).collect(), settings)
}

pub(crate) fn mesh_triangles(mesh: &MeshAsset) -> impl Iterator<Item = [Vec3; 3]> + '_ {
    mesh.draw_triangles()
        .map(|face| face.map(|index| mesh.positions()[index as usize]))
}

/// The triangles of every material primitive in a logical mesh share one decomposition.
pub(crate) fn vhacd_decompose_triangles(
    mut triangles: Vec<[Vec3; 3]>,
    settings: VhacdSettings,
) -> Result<Vec<ConvexHull3d>, GeometryOptimizationError> {
    let settings = settings.validate()?;
    triangles.retain(|face| {
        let [a, b, c] = face.map(Vec3::as_dvec3);
        (b - a).cross(c - a).length_squared() > 0.0
    });
    let Some(grid) = Grid::rasterize(&triangles, settings.resolution) else {
        return Ok(Vec::new());
    };
    let mut parts = vec![
        Part::new(grid.cells(), settings.max_vertices_per_hull)
            .ok_or(GeometryOptimizationError::InvalidHull)?,
    ];
    let threshold = parts[0].unreduced_volume * settings.concavity;
    while parts.len() < settings.max_convex_hulls {
        let Some((index, part)) = parts
            .iter()
            .enumerate()
            .filter(|(_, part)| part.splittable && part.concavity() > threshold)
            .max_by(|a, b| {
                a.1.concavity()
                    .total_cmp(&b.1.concavity())
                    .then_with(|| b.0.cmp(&a.0))
            })
        else {
            break;
        };
        if let Some((left, right)) = part.split(threshold, settings.max_vertices_per_hull) {
            parts[index] = left;
            parts.push(right);
        } else {
            parts[index].splittable = false;
        }
    }
    parts
        .into_iter()
        .map(|part| {
            let hull = part.hull;
            let vertices: Vec<_> = hull
                .vertices
                .iter()
                .map(|&point| grid.world(point))
                .collect();
            if let Ok(encoded) = ConvexHull3d::new(vertices, hull.indices) {
                return Ok(encoded);
            }
            // At large local coordinates, a voxel can be narrower than one f32 ULP.
            // Rounding can collapse vertices or faces. An outward-rounded box preserves
            // the part's coverage and gives the cooker a representable closed hull.
            let bounds = grid.world_bounds(&hull.vertices);
            ConvexHull3d::new(box_corners(&bounds).to_vec(), BOX_INDICES.to_vec())
                .map_err(GeometryOptimizationError::from)
        })
        .collect()
}

struct Part {
    cells: Vec<Cell>,
    hull: Hull,
    unreduced_volume: f32,
    splittable: bool,
}

impl Part {
    fn new(cells: Vec<Cell>, vertex_limit: usize) -> Option<Self> {
        let hull = Hull::build(&hull_points(&cells), usize::MAX)?;
        let unreduced_volume = hull.volume;
        Some(Self {
            cells,
            hull: hull.limit_vertices(vertex_limit),
            unreduced_volume,
            splittable: true,
        })
    }

    fn concavity(&self) -> f32 {
        (self.hull.volume - self.cells.len() as f32).max(0.0)
    }

    fn split(&self, threshold: f32, vertex_limit: usize) -> Option<(Self, Self)> {
        let mut best = None;
        // Planes through empty space and reentrant corners reduce the boxes' total volume.
        // Always evaluate a midpoint as well so curved or diagonal parts can still split.
        for axis in 0..3 {
            for at in cut_planes(&self.cells, axis) {
                let (left, right): (Vec<_>, Vec<_>) = self
                    .cells
                    .iter()
                    .copied()
                    .partition(|cell| cell[axis] <= at);
                let (Some(left), Some(right)) = (
                    Self::new(left, vertex_limit),
                    Self::new(right, vertex_limit),
                ) else {
                    continue;
                };
                let volume = left.hull.volume + right.hull.volume;
                let worst = left.concavity().max(right.concavity());
                // A cut may divide a long concavity before either child removes the entire void.
                if volume <= self.hull.volume + 1e-3
                    && self.concavity() - worst > (threshold * 0.01).max(1e-3)
                    && best
                        .as_ref()
                        .is_none_or(|(score, _, _)| (volume, worst) < *score)
                {
                    best = Some(((volume, worst), left, right));
                }
            }
        }
        best.map(|(_, left, right)| (left, right))
    }
}

#[derive(Clone, Copy)]
struct Slice {
    min: Cell,
    max: Cell,
    count: usize,
}

impl Default for Slice {
    fn default() -> Self {
        Self {
            min: [u8::MAX; 3],
            max: [0; 3],
            count: 0,
        }
    }
}

impl Slice {
    fn merge(self, other: Self) -> Self {
        Self {
            min: std::array::from_fn(|axis| self.min[axis].min(other.min[axis])),
            max: std::array::from_fn(|axis| self.max[axis].max(other.max[axis])),
            count: self.count + other.count,
        }
    }

    fn volume(self) -> usize {
        (0..3)
            .map(|axis| usize::from(self.max[axis] - self.min[axis]) + 1)
            .product()
    }
}

fn cut_planes(cells: &[Cell], axis: usize) -> Vec<u8> {
    let mut rows = [Slice::default(); 66];
    for &cell in cells {
        let row = &mut rows[usize::from(cell[axis])];
        *row = row.merge(Slice {
            min: cell,
            max: cell,
            count: 1,
        });
    }
    let first = rows.iter().position(|row| row.count != 0).unwrap_or(0);
    let last = rows.iter().rposition(|row| row.count != 0).unwrap_or(0);
    if first == last {
        return Vec::new();
    }
    let mut suffix = rows;
    for i in (first..last).rev() {
        suffix[i] = rows[i].merge(suffix[i + 1]);
    }
    let mut prefix = Slice::default();
    let mut planes = Vec::with_capacity(last - first);
    for i in first..last {
        prefix = prefix.merge(rows[i]);
        let right = suffix[i + 1];
        planes.push((
            prefix.volume() + right.volume(),
            prefix.count.abs_diff(right.count),
            i as u8,
        ));
    }
    planes.sort_unstable();
    let mut candidates: Vec<_> = planes.into_iter().take(3).map(|(_, _, at)| at).collect();
    let midpoint = first.midpoint(last) as u8;
    if !candidates.contains(&midpoint) {
        candidates.push(midpoint);
    }
    candidates
}
