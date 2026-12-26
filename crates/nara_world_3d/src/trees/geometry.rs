use std::f32::consts::TAU;

use nara_asset::{
    image::{
        ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat,
    },
    model::{AuxVertexStream3d, MeshAsset, MeshAttributes, MeshAuxVertex},
};
use nara_core::{DeterministicRng, Vec2, Vec3, Vec4};

use nara_geometry_gen::{EllipsoidNormalProxy3d, MeshBuilder3d};

use super::{CANOPY_ALPHA_CUTOFF, TreeGenerationError, TreeParams, TreeSpecies3d, color_vec};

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

pub(super) fn build(
    params: &TreeParams,
    skeleton: &BranchSkeleton,
    detail: Detail,
) -> Result<(MeshAsset, MeshBuilder3d), TreeGenerationError> {
    let mut tree = TreeBuilder {
        detail,
        bark: MeshBuilder::default(),
        height: params.height,
    };
    // Growth emits primary limbs bottom to top, interleaved with their descendants.
    // Sample evenly between the first and last limb, including both endpoints.
    let budget = if params.species.is_needle() { 28 } else { 11 };
    let count = params.branch_count.min(budget);
    let intervals = (count - 1).max(1);
    let mut selected = (0..count)
        .map(|i| (i * (params.branch_count - 1) + intervals / 2) / intervals)
        .peekable();
    let mut primary = 0;
    for &branch in &skeleton.branches {
        if let Some(parent) = branch.parent {
            match detail.branches {
                BranchDetail::Full => {}
                BranchDetail::StrongForks => {
                    if parent != 0
                        && (skeleton.branches[parent].parent != Some(0)
                            || branch.radii.x < params.trunk_radius * 0.12)
                    {
                        continue;
                    }
                }
                BranchDetail::Primary => {
                    if parent != 0 {
                        continue;
                    }
                    let index = primary;
                    primary += 1;
                    if selected.next_if_eq(&index).is_none() {
                        continue;
                    }
                }
                BranchDetail::Trunk => continue,
            }
        }
        tree.tube(
            branch,
            branch.parent.is_none(),
            DeterministicRng::from_seed(branch.seed),
        );
    }
    let bark = MeshBuilder3d::from_mesh(&tree.bark.finish()?)?.build()?;
    let mut canopy = MeshBuilder3d::new();
    let aspect = Crown::for_species(params.species).frond_aspect;
    let crown = EllipsoidNormalProxy3d {
        center: Vec3::Y * params.height * 0.74,
        radii: Vec3::new(0.38, 0.43, 0.38) * params.height,
    };
    for cluster in canopy_groups(skeleton, detail.groups).iter() {
        let mut part = MeshBuilder::default();
        part.cluster(cluster, detail.fronds, aspect, params.height);
        let part = part.finish()?;
        let mut proxy = MeshBuilder3d::from_mesh(&part)?;
        proxy.transfer_normals_from_ellipsoids(
            &[
                crown,
                EllipsoidNormalProxy3d {
                    center: cluster.center,
                    radii: Vec3::splat(cluster.radius),
                },
            ],
            0.88,
        )?;
        let proxy = proxy.build()?;
        let mut attributes = part.attributes().clone();
        let mut aux = part
            .aux()
            .expect("generated canopy auxiliary data")
            .to_vec();
        for (vertex, normal) in aux
            .iter_mut()
            .zip(proxy.attributes().normals.as_ref().unwrap())
        {
            vertex.geo_normal = normal.to_array();
            vertex.accumulation_weight = normal.y.max(0.0);
        }
        // The shared fragment coverage hook reads UV1 in color, depth, and shadow passes.
        attributes.tex_coords_1 = Some(aux.iter().map(coverage_payload).collect());
        let mesh = MeshAsset::from_streams(
            part.positions().to_vec(),
            part.indices().clone(),
            attributes,
            part.topology(),
            part.submeshes().to_vec(),
        )?
        .with_aux(Some(aux))?;
        canopy.add_mesh(&mesh, nara_core::Affine3A::IDENTITY, cluster.part_flags)?;
    }
    Ok((bark, canopy))
}

const UV1_Y_BIAS: f32 = 0.0625;
const UV1_Y_ACCUM_SCALE: f32 = 0.75;

fn coverage_payload(aux: &MeshAuxVertex) -> Vec2 {
    // The cluster is constant on each triangle; the fractional thickness can interpolate.
    // Bias uv1.y strictly inside [part + 0.0625, part + 0.8125] so perspective-correct
    // interpolation on lower-crown cards (accumulation_weight == 0) never underflows
    // across an integer part_flags boundary or wraps fract(uv1.y) to ~1.0.
    let cluster = (aux.cluster_id >> 20) as f32;
    Vec2::new(
        cluster + 0.25 + aux.thickness * 0.5,
        aux.part_flags as f32 + UV1_Y_BIAS + aux.accumulation_weight * UV1_Y_ACCUM_SCALE,
    )
}

struct TreeBuilder {
    detail: Detail,
    bark: MeshBuilder,
    height: f32,
}

impl TreeBuilder {
    fn tube(&mut self, branch: TreeBranch, trunk: bool, mut rng: DeterministicRng) {
        let sides = self.detail.tube_sides;
        let steps = if trunk {
            self.detail.trunk_steps
        } else {
            self.detail.limb_steps
        };
        let first = self.bark.positions.len() as u32;
        let length = branch.span.length();
        let reference = perpendicular(branch.span.normalize());
        let seed_turn = rng.next_f32_unit();
        let radius_slope = branch.radii.y - branch.radii.x;
        for row in 0..=steps {
            let t = row as f32 / steps as f32;
            let axis = branch.velocity(t).normalize_or(branch.span.normalize());
            let tangent_x =
                (reference - axis * reference.dot(axis)).normalize_or(perpendicular(axis));
            let tangent_y = axis.cross(tangent_x);
            let flare = if trunk { (1.0 - t).powi(8) * 0.27 } else { 0.0 };
            let center = branch.point(t);
            for side in 0..=sides {
                let u = side as f32 / sides as f32;
                let (sin, cos) = sin_cos_turns(u);
                let outward = tangent_x * cos + tangent_y * sin;
                let relief = sin_cos_turns(u.rem_euclid(1.0) * 3.0 + seed_turn + t * 0.37).0;
                let radius = branch.radius(t) * (1.0 + flare + relief * 0.09);
                let normal = (outward - axis * (radius_slope / length)).normalize();
                let tangent = (tangent_y * cos - tangent_x * sin).normalize();
                let shade = 0.93 + 0.07 * relief;
                self.bark.vertex(
                    center + outward * radius,
                    normal,
                    tangent.extend(1.0),
                    Vec2::new(u, seed_turn + center.distance(branch.base)),
                    Vec3::splat(shade).extend(1.0),
                );
                self.bark.bark_aux(branch, normal, self.height, t);
            }
        }
        for row in 0..steps {
            for side in 0..sides {
                let a = first + row * (sides + 1) + side;
                let b = a + sides + 1;
                self.bark.indices.extend([[a, a + 1, b], [a + 1, b + 1, b]]);
            }
        }
        self.cap(branch, first + steps * (sides + 1), reference, 1.0);
        if trunk {
            self.cap(branch, first, reference, 0.0);
        }
    }

    fn cap(&mut self, branch: TreeBranch, rim: u32, reference: Vec3, t: f32) {
        let sides = self.detail.tube_sides;
        let axis = branch.velocity(t).normalize_or(branch.span.normalize());
        let tip = t > 0.0;
        let normal = if tip { axis } else { -axis };
        let center = self.bark.positions.len() as u32;
        let position = branch.point(t);
        let tangent = (reference - axis * reference.dot(axis)).normalize_or(perpendicular(axis));
        self.bark.vertex(
            position,
            normal,
            tangent.extend(1.0),
            Vec2::splat(0.5),
            Vec3::splat(0.85).extend(1.0),
        );
        self.bark.bark_aux(branch, normal, self.height, t);
        for side in 0..sides {
            let (sin, cos) = sin_cos_turns(side as f32 / sides as f32);
            let index = (rim + side) as usize;
            self.bark.vertex(
                self.bark.positions[index],
                normal,
                tangent.extend(1.0),
                Vec2::new(cos, if tip { sin } else { -sin }) * 0.5 + 0.5,
                self.bark.colors[index],
            );
            self.bark.bark_aux(branch, normal, self.height, t);
            let a = center + 1 + side;
            let b = center + 1 + (side + 1) % sides;
            self.bark
                .indices
                .push(if tip { [center, a, b] } else { [center, b, a] });
        }
    }
}

impl MeshBuilder {
    fn cluster(&mut self, cluster: &CanopyCluster, fronds: u32, aspect: f32, height: f32) {
        let &CanopyCluster {
            center,
            outward,
            radius,
            seed,
            ..
        } = cluster;
        let mut rng = DeterministicRng::from_seed(seed);
        let start = rng.next_f32_unit();
        for frond in 0..fronds {
            // Spread successive cards over the high 12 coverage bits. Card zero keeps the
            // parent ID and shared cards keep their thresholds across LODs and shadow proxies.
            let frond_cluster_id = cluster.cluster_id ^ frond.reverse_bits();
            let mut rng = rng.fork_u64(u64::from(frond));
            let along = radial(start + frond as f32 * 0.381_966);
            let spread =
                (along + outward * 0.67 + Vec3::Y * rng.range_f32(-0.6, 0.7)).normalize_or(along);
            let normal =
                (Vec3::Y * 0.79 + spread * 1.08 + along.cross(Vec3::Y) * rng.range_f32(-0.6, 0.6))
                    .normalize_or(Vec3::Y);
            let blend = (spread.y * 0.34 + rng.range_f32(0.28, 0.69)).clamp(0.0, 1.0);
            // Flat, crossed cards keep the outer crown filled at grazing angles.
            if fronds <= 3 {
                let horizontal = radial(start + frond as f32 * (0.5 / fronds as f32));
                self.frond(
                    Frond {
                        cluster_id: frond_cluster_id,
                        center: center + horizontal * (radius * 0.1),
                        outward: Vec3::Y,
                        normal: (horizontal + Vec3::Y * if frond == 0 { 1.1 } else { 0.18 })
                            .normalize(),
                        radius: radius * 1.13,
                        aspect: aspect.sqrt(),
                        color: Vec3::splat(0.63 + 0.37 * blend).extend(1.0),
                    },
                    cluster,
                    height,
                    true,
                );
                continue;
            }
            self.frond(
                Frond {
                    cluster_id: frond_cluster_id,
                    center: center + spread * (radius * rng.range_f32(0.12, 0.79)),
                    outward: spread,
                    normal,
                    radius: radius * rng.range_f32(0.66, 1.08),
                    aspect,
                    color: Vec3::splat(0.63 + 0.37 * blend).extend(1.0),
                },
                cluster,
                height,
                false,
            );
        }
    }
}

struct Frond {
    cluster_id: u32,
    center: Vec3,
    outward: Vec3,
    normal: Vec3,
    radius: f32,
    aspect: f32,
    color: Vec4,
}

#[derive(Default)]
struct MeshBuilder {
    positions: Vec<Vec3>,
    normals: Vec<Vec3>,
    tangents: Vec<Vec4>,
    uv: Vec<Vec2>,
    secondary_uv: Vec<Vec2>,
    aux: AuxVertexStream3d,
    colors: Vec<Vec4>,
    indices: Vec<[u32; 3]>,
}

impl MeshBuilder {
    fn vertex(&mut self, position: Vec3, normal: Vec3, tangent: Vec4, uv: Vec2, color: Vec4) {
        self.positions.push(position);
        self.normals.push(normal);
        self.tangents.push(tangent);
        self.uv.push(uv);
        self.colors.push(color.clamp(Vec4::ZERO, Vec4::ONE));
    }

    fn bark_aux(&mut self, branch: TreeBranch, normal: Vec3, height: f32, t: f32) {
        let position = self.positions.last().unwrap();
        let accumulation = normal.y.max(0.0);
        let aux = MeshAuxVertex {
            geo_normal: normal.to_array(),
            wind_bend_weight: (position.y / height).clamp(0.0, 1.0).powi(2),
            wind_tip_weight: if branch.parent.is_some() { t * t } else { 0.0 },
            wind_phase: (branch.cluster_id >> 8) as f32 * (1.0 / 16_777_216.0),
            accumulation_weight: accumulation,
            cluster_id: branch.cluster_id,
            part_flags: PART_BARK,
            ..Default::default()
        };
        self.secondary_uv.push(coverage_payload(&aux));
        self.aux.push(aux);
    }

    fn frond(&mut self, leaf: Frond, cluster: &CanopyCluster, height: f32, flat: bool) {
        let wind_phase = (cluster.cluster_id >> 8) as f32 * (1.0 / 16_777_216.0);
        let down = (leaf.outward * -1.0 + leaf.normal * leaf.outward.dot(leaf.normal))
            .normalize_or(perpendicular(leaf.normal));
        let across = down.cross(leaf.normal);
        let first = self.positions.len() as u32;
        let edges: &[f32] = if flat { &[-1., 1.] } else { &[-1., 0., 1.] };
        for &edge in edges {
            let normal = (leaf.normal + across * (edge * 0.24)).normalize();
            let tangent = down.cross(normal).normalize();
            for length in [-1.0_f32, 1.0] {
                let displacement = across * (edge * leaf.aspect)
                    + down * length
                    + leaf.normal * ((1.0 - edge.abs()) * 0.18);
                self.vertex(
                    leaf.center + displacement * leaf.radius,
                    normal,
                    tangent.extend(1.0),
                    Vec2::new(edge, length) * 0.5 + 0.5,
                    leaf.color,
                );
                let accumulation = normal.y.max(0.0);
                let thickness = 0.33 + 0.14 * (1.0 - edge.abs());
                self.aux.push(MeshAuxVertex {
                    geo_normal: normal.to_array(),
                    thickness,
                    wind_bend_weight: (leaf.center.y / height).clamp(0.0, 1.0).powi(2),
                    wind_tip_weight: if flat && length > 0.0 {
                        0.45
                    } else {
                        0.45 + 0.55 * edge.abs()
                    },
                    wind_phase,
                    accumulation_weight: accumulation,
                    cluster_id: leaf.cluster_id,
                    part_flags: cluster.part_flags,
                });
            }
        }
        for panel in 0..(edges.len() as u32 - 1) {
            let a = first + 2 * panel;
            self.indices
                .extend([[a, a + 2, a + 1], [a + 1, a + 2, a + 3]]);
        }
    }

    fn finish(mut self) -> Result<MeshAsset, TreeGenerationError> {
        // Thin twig radii can disappear when added to the final f32 vertex positions.
        self.indices.retain(|triangle| {
            let [a, b, c] = triangle.map(|index| self.positions[index as usize]);
            (b - a).cross(c - a).length_squared() > 0.0
        });
        Ok(MeshAsset::new(
            self.positions,
            self.indices.into_flattened(),
            MeshAttributes {
                normals: Some(self.normals),
                tangents: Some(self.tangents),
                tex_coords_0: Some(self.uv),
                tex_coords_1: (!self.secondary_uv.is_empty()).then_some(self.secondary_uv),
                colors: Some(self.colors),
                ..Default::default()
            },
        )?
        .with_aux(Some(self.aux))?)
    }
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

const TEXTURE_SIZE: usize = 256;
const TEXTURE_EXTENT: ImageExtent = ImageExtent::new(TEXTURE_SIZE as u32, TEXTURE_SIZE as u32);

pub(super) fn textures(params: &TreeParams) -> Result<[ImageAsset; 3], ImageAssetCreateError> {
    let rng = DeterministicRng::from_seed(params.seed);
    let (bark, normal) = bark_texels(params, rng.fork_label("bark texture").next_u32());
    let leaves = CanopyTexture::new(params).grow(rng.fork_label("canopy texture"));
    Ok([
        tree_image(bark, TextureKind::Albedo)?,
        tree_image(normal, TextureKind::Normal)?,
        tree_image(leaves, TextureKind::Cutout)?,
    ])
}

fn bark_texels(params: &TreeParams, seed: u32) -> (Vec<Vec4>, Vec<Vec4>) {
    use TreeSpecies3d::*;
    let size = TEXTURE_SIZE;
    let base = color_vec(params.bark_color).truncate();
    let mut height = Vec::with_capacity(size * size);
    let mut albedo = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let uv = (Vec2::new(x as f32, y as f32) + 0.5) / size as f32;
            let warp = periodic_noise(uv, [7, 5], seed) - 0.5;
            let fiber = periodic_noise(uv, [47, 9], seed ^ 0x8f04_7a11);
            let grain = periodic_noise(uv, [96, 107], seed ^ 0x43e2_a9b3);
            let (relief, shade) = match params.species {
                Oak | Willow | Momiji => {
                    let furrow = fold(14.0 * uv.x + 1.1 * warp + 0.20 * fiber);
                    let plate = smooth(0.035, 0.53, furrow) * (0.77 + 0.23 * fiber);
                    (0.78 * plate, 0.19 + 0.92 * plate)
                }
                Pine | Sugi => {
                    let row = uv.y * 18.0 + warp * 0.66;
                    let col = uv.x * 10.0 + row.floor().rem_euclid(2.0) * 0.5 + warp * 0.46;
                    let plate = sin_cos_turns(col.rem_euclid(1.0) * 0.5).0
                        * sin_cos_turns(row.rem_euclid(1.0) * 0.5).0;
                    let scale = smooth(0.015, 0.72, plate) * (0.72 + 0.28 * fiber);
                    (0.64 * scale, 0.29 + 1.03 * scale)
                }
                Ash => {
                    let ridge = fold(uv.x * 24.0 + 0.62 * warp + 0.13 * fiber);
                    let crossgrain = 0.79 + 0.21 * fold(uv.y * 15.0 + uv.x * 9.0 + warp);
                    let ribs = smooth(0.0, 0.63, ridge) * crossgrain;
                    (0.50 * ribs, 0.37 + 0.85 * ribs)
                }
                Aspen | Birch => {
                    let slit = lenticel(uv, [11, 26], seed);
                    let paper = fold(uv.y * 5.0 + warp * 0.25);
                    (
                        0.19 * paper - 0.24 * slit,
                        0.91 + 0.20 * paper - 0.85 * slit,
                    )
                }
                Yamazakura => {
                    let band = smooth(0.10, 0.83, fold(uv.y * 12.0 + warp * 0.55));
                    let slit = lenticel(uv, [9, 19], seed);
                    (0.43 * band - 0.16 * slit, 0.31 + 0.58 * band + 0.15 * slit)
                }
            };
            height.push(relief + 0.08 * fiber + 0.045 * grain);
            albedo.push((base * (shade * (0.85 + 0.28 * grain))).extend(1.0));
        }
    }
    let mut normals = Vec::with_capacity(height.len());
    for y in 0..size {
        for x in 0..size {
            let west = (x + size - 1) % size;
            let north = (y + size - 1) % size;
            let dx = height[y * size + (x + 1) % size] - height[y * size + west];
            let dy = height[(y + 1) % size * size + x] - height[north * size + x];
            normals.push(Vec3::new(-3.0 * dx, -3.0 * dy, 1.0).extend(1.0));
        }
    }
    (albedo, normals)
}

fn fold(x: f32) -> f32 {
    1.0 - (2.0 * x.rem_euclid(1.0) - 1.0).abs()
}

fn smooth(lo: f32, hi: f32, x: f32) -> f32 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lattice(x: i32, y: i32, seed: u32) -> f32 {
    let mut hash =
        seed ^ (x as u32).wrapping_mul(0x85eb_ca6b) ^ (y as u32).wrapping_mul(0x9e37_79b9);
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x7feb_352d);
    hash = (hash ^ (hash >> 15)).wrapping_mul(0x846c_a68b);
    ((hash ^ (hash >> 16)) >> 8) as f32 * (1.0 / 16_777_216.0)
}

fn periodic_noise(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let p = uv * Vec2::new(nx as f32, ny as f32);
    let floor = p.floor().as_ivec2();
    let fraction = p - p.floor();
    let blend = fraction * fraction * (Vec2::splat(3.0) - 2.0 * fraction);
    let sample = |x: i32, y: i32| {
        lattice(
            (floor.x + x).rem_euclid(nx),
            (floor.y + y).rem_euclid(ny),
            seed,
        )
    };
    let top = sample(0, 0) + blend.x * (sample(1, 0) - sample(0, 0));
    let bottom = sample(0, 1) + blend.x * (sample(1, 1) - sample(0, 1));
    top + (bottom - top) * blend.y
}

fn lenticel(uv: Vec2, [nx, ny]: [i32; 2], seed: u32) -> f32 {
    let p = uv * Vec2::new(nx as f32, ny as f32);
    let cell = p.floor();
    let mark = |offset| lattice(cell.x as i32, cell.y as i32, seed ^ offset);
    let center = Vec2::new(0.35 + 0.30 * mark(0x421), 0.20 + 0.60 * mark(0x148));
    let radii = Vec2::new(0.10 + 0.22 * mark(0x183), 0.055 + 0.11 * mark(0x509));
    let delta = (p - cell - center) / radii;
    (1.0 - smooth(0.32, 1.0, delta.length_squared())) * smooth(0.18, 0.73, mark(0xdb4))
}

struct CanopyTexture {
    pixels: Vec<Vec4>,
    species: TreeSpecies3d,
    leaf: Vec3,
    tip: Vec3,
}

impl CanopyTexture {
    fn new(params: &TreeParams) -> Self {
        let leaf = color_vec(params.leaf_color).truncate();
        let tip = color_vec(params.leaf_tip_color).truncate();
        Self {
            pixels: vec![leaf.lerp(tip, 0.38).extend(0.0); TEXTURE_SIZE * TEXTURE_SIZE],
            species: params.species,
            leaf,
            tip,
        }
    }

    fn grow(mut self, mut rng: DeterministicRng) -> Vec<Vec4> {
        let root = Vec2::new(128.0, 226.0);
        let pine = self.species.is_needle();
        for (x, y) in [(68.0, 66.0), (132.0, 25.0), (188.0, 74.0)] {
            let tip = Vec2::new(x + rng.range_f32(-9.0, 9.0), y + rng.range_f32(-7.0, 7.0));
            let start = root.lerp(tip, rng.range_f32(0.01, 0.25));
            let along = (tip - start).normalize();
            let across = Vec2::new(-along.y, along.x);
            let stem = self.leaf.lerp(self.tip, 0.15) * 0.67;
            self.stem(start, tip, if pine { 1.8 } else { 1.25 }, stem);
            let pairs = if pine { 12 } else { 5 };
            for pair in 0..pairs {
                let t = (pair as f32 + 0.75) / pairs as f32;
                for side in [-1.0, 1.0] {
                    let base = start.lerp(tip, t + rng.range_f32(-0.035, 0.035));
                    let direction = (along * rng.range_f32(0.36, 0.81) + across * side).normalize();
                    let length = rng.range_f32(34.0, 52.0) * (1.13 - 0.42 * t);
                    let shade = rng.range_f32(0.18, 0.69);
                    self.leaflet(base, direction, length, shade);
                }
            }
        }
        self.pixels
    }

    fn stem(&mut self, start: Vec2, end: Vec2, radius: f32, color: Vec3) {
        let line = end - start;
        self.paint((start + end) * 0.5, 0.5 * line.length() + radius, |p| {
            let along = ((p - start).dot(line) / line.length_squared()).clamp(0.0, 1.0);
            let distance = p.distance(start + line * along);
            color.extend((radius + 0.5 - distance).clamp(0.0, 1.0))
        });
    }

    fn leaflet(&mut self, base: Vec2, direction: Vec2, length: f32, shade: f32) {
        let leaf = self.leaf;
        let tip = self.tip;
        let species = self.species;
        self.paint(base + direction * (length * 0.5), length * 0.60, |p| {
            let d = p - base;
            let along = d.dot(direction);
            let side = direction.perp_dot(d);
            let t = (along / length).clamp(0.0, 1.0);
            let profile = 4.0 * t * (1.0 - t);
            let half_width = match species {
                TreeSpecies3d::Oak => {
                    length * 0.32 * profile.sqrt() * (0.79 + 0.21 * sin_cos_turns(t * 3.4).1)
                }
                TreeSpecies3d::Pine | TreeSpecies3d::Sugi => {
                    (0.9 + 0.028 * length) * (1.0 - t).sqrt()
                }
                TreeSpecies3d::Willow => length * 0.13 * profile.sqrt(),
                TreeSpecies3d::Momiji => {
                    length * 0.46 * profile.sqrt() * (0.70 + 0.30 * sin_cos_turns(t * 3.5).1)
                }
                TreeSpecies3d::Ash => length * 0.18 * profile * (0.93 + 0.07 * fold(t * 9.0)),
                _ => length * 0.38 * profile.sqrt() * (1.05 - 0.54 * t),
            };
            let edge = (half_width - side.abs()).min(along).min(length - along);
            let alpha = (edge + 0.5).clamp(0.0, 1.0);
            let midrib = (1.0 - smooth(0.05, 1.4, side.abs())) * (1.0 - t);
            let midtone = shade + t * 0.23 + 0.17 * midrib;
            let side_shade = if side > 0.0 { 1.0 } else { 0.83 };
            (leaf.lerp(tip, midtone) * side_shade).extend(alpha)
        });
    }

    fn paint(&mut self, center: Vec2, radius: f32, shape: impl Fn(Vec2) -> Vec4) {
        let start = (center - radius - 1.0).max(Vec2::ZERO).as_uvec2();
        let end = (center + radius + 1.0)
            .min(Vec2::splat(TEXTURE_SIZE as f32))
            .as_uvec2();
        for y in start.y..end.y {
            for x in start.x..end.x {
                let sample = shape(Vec2::new(x as f32 + 0.5, y as f32 + 0.5));
                let pixel = &mut self.pixels[y as usize * TEXTURE_SIZE + x as usize];
                if sample.w > 0.0 {
                    let behind = pixel.w * (1.0 - sample.w);
                    *pixel = ((sample.truncate() * sample.w + pixel.truncate() * behind)
                        / (sample.w + behind))
                        .extend(sample.w + behind);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextureKind {
    Albedo,
    Normal,
    Cutout,
}

fn tree_image(
    mut texels: Vec<Vec4>,
    kind: TextureKind,
) -> Result<ImageAsset, ImageAssetCreateError> {
    let color_space = if kind == TextureKind::Normal {
        ImageColorSpace::Linear
    } else {
        ImageColorSpace::Srgb
    };
    let mut bytes = Vec::with_capacity(TEXTURE_SIZE * TEXTURE_SIZE * 16 / 3);
    let covered = |pixel: &&Vec4| pixel.w >= CANOPY_ALPHA_CUTOFF;
    let coverage = texels.iter().filter(covered).count() as f32 / texels.len() as f32;
    let mut size = TEXTURE_SIZE;
    loop {
        let alpha_scale = if kind == TextureKind::Cutout && size < TEXTURE_SIZE {
            cutout_alpha_scale(&texels, coverage)
        } else {
            1.0
        };
        for texel in &texels {
            let rgb = if kind == TextureKind::Normal {
                texel.truncate().normalize_or(Vec3::Z) * 0.5 + 0.5
            } else {
                Vec3::from_array(texel.truncate().to_array().map(linear_to_srgb))
            };
            bytes.extend(rgb.extend(texel.w * alpha_scale).to_array().map(unorm8));
        }
        if size == 1 {
            break;
        }
        let next = size / 2;
        for y in 0..next {
            for x in 0..next {
                let a = 2 * (y * size + x);
                let samples = [
                    texels[a],
                    texels[a + 1],
                    texels[a + size],
                    texels[a + size + 1],
                ];
                let average = samples.into_iter().sum::<Vec4>() * 0.25;
                texels[y * next + x] = if kind == TextureKind::Cutout && average.w > 0.0 {
                    let premultiplied = samples
                        .into_iter()
                        .map(|p| p.truncate() * p.w)
                        .sum::<Vec3>();
                    (premultiplied / (4.0 * average.w)).extend(average.w)
                } else {
                    average
                };
            }
        }
        texels.truncate(next * next);
        size = next;
    }
    let image = ImageAsset::with_mips(
        TEXTURE_EXTENT,
        ImageFormat::Rgba8,
        color_space,
        TEXTURE_EXTENT.mip_level_count(),
        bytes,
    )?;
    Ok(if kind == TextureKind::Normal {
        image.with_flags(ImageFlags::NORMAL_MAP)
    } else {
        image
    })
}

fn cutout_alpha_scale(texels: &[Vec4], coverage: f32) -> f32 {
    let target = ((coverage * texels.len() as f32).round() as usize).max(1);
    let (mut lo, mut hi) = (0.0, 4.0);
    for _ in 0..12 {
        let scale = (lo + hi) * 0.5;
        let count = texels
            .iter()
            .filter(|p| p.w * scale >= CANOPY_ALPHA_CUTOFF)
            .count();
        if count < target {
            lo = scale;
        } else {
            hi = scale;
        }
    }
    hi.clamp(0.72, 4.0)
}

fn linear_to_srgb(value: f32) -> f32 {
    let value = value.clamp(0.0, 1.0);
    if value <= 0.003_130_8 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn unorm8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}
