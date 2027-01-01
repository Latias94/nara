mod mesh;
mod textures;

use super::{TreeGenerationError, TreeParams, TreeSpecies3d};
pub(super) use mesh::build;
use nara_core::{DeterministicRng, Vec2, Vec3};
use std::f32::consts::TAU;
pub(super) use textures::textures;

pub const PART_BARK: u32 = 1;
pub const PART_LEAF: u32 = 2;
pub const PART_BLOSSOM: u32 = 4;

/// Seeded branch curves and canopy groups shared by all three mesh resolutions.
#[derive(Clone, Debug, PartialEq)]
pub struct BranchSkeleton {
    pub branches: Vec<TreeBranch>,
    pub clusters: Vec<CanopyCluster>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CanopyCluster {
    pub cluster_id: u32,
    pub part_flags: u32,
    pub branch: usize,
    pub center: Vec3,
    pub outward: Vec3,
    pub radius: f32,
    seed: u64,
}

#[derive(Clone, Copy)]
enum BranchDetail {
    Full,
    StrongForks,
    Primary,
    Trunk,
}

#[derive(Clone, Copy)]
pub(super) struct Detail {
    branches: BranchDetail,
    tube_sides: u32,
    trunk_steps: u32,
    limb_steps: u32,
    fronds: u32,
    groups: usize,
}

impl Detail {
    pub(super) const LEVELS: [Self; 3] = [
        Self {
            branches: BranchDetail::Full,
            tube_sides: 10,
            trunk_steps: 12,
            limb_steps: 6,
            fronds: 7,
            groups: usize::MAX,
        },
        Self {
            branches: BranchDetail::StrongForks,
            tube_sides: 7,
            trunk_steps: 8,
            limb_steps: 4,
            fronds: 4,
            groups: 120,
        },
        Self {
            branches: BranchDetail::Primary,
            tube_sides: 3,
            trunk_steps: 5,
            limb_steps: 1,
            fronds: 3,
            groups: 60,
        },
    ];
    pub(super) const SHADOW: Self = Self {
        branches: BranchDetail::Trunk,
        tube_sides: 3,
        trunk_steps: 3,
        limb_steps: 1,
        fronds: 2,
        groups: 48,
    };
}

struct Crown {
    start: f32,
    end: f32,
    bend: f32,
    frond_aspect: f32,
}

impl Crown {
    fn for_species(species: TreeSpecies3d) -> Self {
        use TreeSpecies3d::*;
        let (start, end, bend, frond_aspect) = match species {
            Oak => (0.31, 0.88, 0.13, 0.82),
            Pine => (0.24, 0.94, 0.06, 0.48),
            Ash => (0.43, 0.89, 0.20, 0.69),
            Aspen | Birch => (0.40, 0.93, 0.12, 0.80),
            Yamazakura => (0.29, 0.83, -0.20, 0.90),
            Momiji => (0.27, 0.79, -0.17, 0.94),
            Sugi => (0.18, 0.95, 0.09, 0.57),
            Willow => (0.43, 0.92, -0.82, 0.52),
        };
        Self {
            start,
            end,
            bend,
            frond_aspect,
        }
    }
}

/// Quadratic branch centerline and the radii at its endpoints, in meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TreeBranch {
    pub parent: Option<usize>,
    pub cluster_id: u32,
    pub base: Vec3,
    pub span: Vec3,
    pub bend: Vec3,
    pub radii: Vec2,
    seed: u64,
}

impl TreeBranch {
    pub fn point(self, t: f32) -> Vec3 {
        self.base + (self.span + self.bend * t) * t
    }

    fn velocity(self, t: f32) -> Vec3 {
        self.span + self.bend * (2.0 * t)
    }

    fn radius(self, t: f32) -> f32 {
        self.radii.x + (self.radii.y - self.radii.x) * t
    }
}

pub(super) fn grow(params: &TreeParams) -> BranchSkeleton {
    let mut growth = Growth {
        params,
        crown: Crown::for_species(params.species),
        skeleton: BranchSkeleton {
            branches: Vec::new(),
            clusters: Vec::new(),
        },
    };
    growth.grow(DeterministicRng::from_seed(params.seed));
    growth.skeleton
}

struct Growth<'a> {
    params: &'a TreeParams,
    crown: Crown,
    skeleton: BranchSkeleton,
}

impl Growth<'_> {
    fn grow(&mut self, rng: DeterministicRng) {
        use TreeSpecies3d::*;
        let p = self.params;
        let mut leader = rng.fork_label("leader");
        let azimuth = leader.next_f32_unit();
        let bend = radial(azimuth) * (p.height * p.gnarliness * leader.range_f32(0.07, 0.22));
        let trunk = TreeBranch {
            parent: None,
            cluster_id: cluster_id(p.seed, 0, PART_BARK),
            seed: p.seed,
            base: Vec3::ZERO,
            span: Vec3::Y * p.height,
            bend,
            radii: Vec2::new(p.trunk_radius, p.trunk_radius * (1.0 - p.trunk_taper)),
        };
        self.skeleton.branches.push(trunk);
        self.cluster(
            0,
            trunk.point(0.99),
            Vec3::Y,
            p.leaf_cluster_size * 0.77,
            leader,
        );

        let total = p.branch_count;
        for index in 0..total {
            let mut branch_rng = rng.fork_u64(u64::from(index));
            let (fraction, mut turn) = if p.species.is_needle() {
                let whorl = index / 4;
                let whorls = total.div_ceil(4);
                (
                    (whorl as f32 + 0.5) / whorls as f32,
                    (index % 4) as f32 * 0.25 + whorl as f32 * 0.19,
                )
            } else {
                (
                    (index as f32 + 0.45) / total as f32,
                    index as f32 * 0.381_966,
                )
            };
            turn += azimuth + branch_rng.range_f32(-0.06, 0.06);
            let t = self.crown.start + (self.crown.end - self.crown.start) * fraction;
            let reach = match p.species {
                Oak => 0.30 + fraction * (0.21 - 0.40 * fraction),
                Pine => 0.32 - 0.28 * fraction,
                Ash => 0.23 + fraction * (0.21 - 0.30 * fraction),
                Aspen | Birch => 0.19 - 0.11 * fraction,
                Yamazakura | Momiji => 0.43 - 0.20 * fraction,
                Sugi => 0.25 - 0.225 * fraction,
                Willow => 0.32 + fraction * (0.25 - 0.45 * fraction),
            };
            let length = p.height * reach * branch_rng.range_f32(0.83, 1.13);
            let angle = p.branch_angle_deg + branch_rng.range_f32(-9.0, 9.0) * p.gnarliness;
            let (spread, rise) = sin_cos_turns(angle.clamp(3.0, 90.0) / 360.0);
            let outward = radial(turn);
            let radius = (trunk.radius(t) * branch_rng.range_f32(0.44, 0.65)).min(length * 0.19);
            let limb = TreeBranch {
                parent: Some(0),
                cluster_id: 0,
                seed: 0,
                base: trunk.point(t),
                span: (outward * spread + Vec3::Y * rise) * length,
                bend: (Vec3::Y * self.crown.bend
                    + outward.cross(Vec3::Y) * branch_rng.range_f32(-0.23, 0.23) * p.gnarliness)
                    * length,
                radii: Vec2::new(radius, radius * 0.16),
            };
            self.grow_limb(limb, 1, branch_rng);
        }
    }

    fn grow_limb(&mut self, mut branch: TreeBranch, depth: u32, rng: DeterministicRng) {
        let branch_index = self.skeleton.branches.len();
        branch.cluster_id = cluster_id(self.params.seed, branch_index as u32, PART_BARK);
        branch.seed = rng.fork_label("bark").next_u64();
        self.skeleton.branches.push(branch);
        let mut leaf_rng = rng.fork_label("foliage");
        let density = self.params.canopy_density;
        let clusters = 1 + (density * 3.0) as u32;
        let size = self.params.leaf_cluster_size * [1.0, 0.98, 0.79, 0.58][depth as usize];
        for index in 0..clusters {
            let u = (index as f32 + 1.0) / clusters as f32;
            let t = 0.42 + 0.60 * u + leaf_rng.range_f32(-0.06, 0.06);
            let outward = (branch.velocity(t).normalize() + Vec3::Y * 0.55).normalize_or(Vec3::Y);
            self.cluster(
                branch_index,
                branch.point(t),
                outward,
                size * leaf_rng.range_f32(0.75, 1.20),
                leaf_rng.fork_u64(u64::from(index)),
            );
        }

        if depth >= self.params.branch_levels {
            return;
        }
        let total: u32 = if depth == 1 { 4 } else { 3 };
        for index in 0..total {
            let mut fork = rng.fork_u64(u64::from(index));
            let t = 0.36 + (index as f32 + fork.range_f32(0.25, 0.65)) * (0.59 / total as f32);
            let direction = branch.velocity(t).normalize();
            let turn = fork.next_f32_unit();
            let lateral = radial(turn);
            let heading =
                (direction * 0.64 + lateral * 0.73 + Vec3::Y * 0.47).normalize_or(lateral);
            let length = branch.span.length() * fork.range_f32(0.32, 0.53);
            let radius = (branch.radius(t) * fork.range_f32(0.44, 0.62)).min(length * 0.18);
            let twig = TreeBranch {
                parent: Some(branch_index),
                cluster_id: 0,
                seed: 0,
                base: branch.point(t),
                span: heading * length,
                bend: (Vec3::Y * self.crown.bend + lateral * (self.params.gnarliness * 0.14))
                    * length,
                radii: Vec2::new(radius, radius * 0.18),
            };
            self.grow_limb(twig, depth + 1, fork);
        }
    }

    fn cluster(
        &mut self,
        branch: usize,
        center: Vec3,
        outward: Vec3,
        radius: f32,
        mut rng: DeterministicRng,
    ) {
        let cluster = CanopyCluster {
            cluster_id: cluster_id(
                self.params.seed,
                self.skeleton.clusters.len() as u32,
                PART_LEAF,
            ),
            part_flags: PART_LEAF,
            branch,
            center,
            outward,
            radius,
            seed: rng.next_u64(),
        };
        self.skeleton.clusters.push(cluster.clone());
        if self.params.species == TreeSpecies3d::Yamazakura {
            self.skeleton.clusters.push(CanopyCluster {
                cluster_id: cluster_id(
                    self.params.seed,
                    self.skeleton.clusters.len() as u32,
                    PART_BLOSSOM,
                ),
                part_flags: PART_BLOSSOM,
                center: center + outward * (radius * 0.14),
                radius: radius * 1.08,
                seed: rng.next_u64(),
                ..cluster
            });
        }
    }
}

fn cluster_id(seed: u64, ordinal: u32, part: u32) -> u32 {
    // The finalizer is bijective on u32. The packed part/ordinal pairs are unique within a tree.
    let value = seed as u32 ^ (seed >> 32) as u32 ^ (ordinal << 3 | part);
    let value = (value ^ (value >> 16)).wrapping_mul(0x7feb_352d);
    let value = (value ^ (value >> 15)).wrapping_mul(0x846c_a68b);
    value ^ (value >> 16)
}

// Partition each seasonal part independently. The nearest real cluster supplies a stable
// coverage threshold, wind phase and tint, even after its supporting twig is pruned.
fn merge_clusters(group: &mut [&CanopyCluster], count: usize, output: &mut Vec<CanopyCluster>) {
    if group.is_empty() {
        return;
    }
    let mut lo = Vec3::splat(f32::INFINITY);
    let mut hi = -lo;
    for cluster in group.iter() {
        lo = lo.min(cluster.center);
        hi = hi.max(cluster.center);
    }
    if count > 1 {
        let span = hi - lo;
        let axis = if span.x >= span.y && span.x >= span.z {
            0
        } else if span.y >= span.z {
            1
        } else {
            2
        };
        let left = count / 2;
        let pivot = group.len() * left / count;
        group.select_nth_unstable_by(pivot, |a, b| {
            a.center[axis]
                .total_cmp(&b.center[axis])
                .then(a.cluster_id.cmp(&b.cluster_id))
        });
        let (a, b) = group.split_at_mut(pivot);
        merge_clusters(a, left, output);
        merge_clusters(b, count - left, output);
        return;
    }
    let center = (lo + hi) * 0.5;
    let mut representative = group
        .iter()
        .copied()
        .min_by(|a, b| {
            a.center
                .distance_squared(center)
                .total_cmp(&b.center.distance_squared(center))
                .then(a.cluster_id.cmp(&b.cluster_id))
        })
        .expect("nonempty cluster group")
        .clone();
    let radius = group.iter().map(|c| c.radius).fold(0.0, f32::max);
    representative.center = center;
    // Account for lost overlapping cards and the spatial extent of the merged crown.
    representative.radius =
        radius * (1.0 + 0.12 * (group.len() as f32).log2().min(2.5)) + 0.26 * lo.distance(hi);
    output.push(representative);
}

fn canopy_groups(skeleton: &BranchSkeleton, limit: usize) -> std::borrow::Cow<'_, [CanopyCluster]> {
    if skeleton.clusters.len() <= limit {
        return std::borrow::Cow::Borrowed(&skeleton.clusters);
    }
    let mut groups = Vec::with_capacity(limit);
    for part in [PART_LEAF, PART_BLOSSOM] {
        let mut candidates = skeleton
            .clusters
            .iter()
            .filter(|c| c.part_flags == part)
            .collect::<Vec<_>>();
        let count = limit * candidates.len() / skeleton.clusters.len();
        merge_clusters(&mut candidates, count, &mut groups);
    }
    std::borrow::Cow::Owned(groups)
}

fn perpendicular(axis: Vec3) -> Vec3 {
    let reference = if axis.x.abs() < 0.8 { Vec3::X } else { Vec3::Z };
    (reference - axis * reference.dot(axis)).normalize()
}

fn radial(turn: f32) -> Vec3 {
    let (sin, cos) = sin_cos_turns(turn);
    Vec3::new(cos, 0.0, sin)
}

// Reduce to [-π/4, π/4] and use fixed scalar operations for platform-independent angles.
fn sin_cos_turns(turn: f32) -> (f32, f32) {
    let quadrant = (turn * 4.0).round();
    let angle = (turn - quadrant * 0.25) * TAU;
    let x2 = angle * angle;
    let sin = angle * (1.0 + x2 * (-1.0 / 6.0 + x2 * (1.0 / 120.0 - x2 / 5040.0)));
    let cos = 1.0 + x2 * (-0.5 + x2 * (1.0 / 24.0 + x2 * (-1.0 / 720.0 + x2 / 40320.0)));
    match (quadrant as i32).rem_euclid(4) {
        0 => (sin, cos),
        1 => (cos, -sin),
        2 => (-sin, -cos),
        _ => (-cos, sin),
    }
}

#[test]
fn equidistant_canopy_clusters_keep_the_same_wind_seed_in_either_order() {
    let skeleton = grow(&TreeParams::from_species(TreeSpecies3d::Oak, 42));
    let mut a = skeleton.clusters[0].clone();
    let mut b = skeleton.clusters[1].clone();
    a.center = Vec3::X;
    b.center = -Vec3::X;
    let mut output = Vec::new();
    merge_clusters(&mut [&a, &b], 1, &mut output);
    merge_clusters(&mut [&b, &a], 1, &mut output);
    assert_eq!(output[0], output[1]);
    assert_eq!(output[0].cluster_id, a.cluster_id.min(b.cluster_id));
}
