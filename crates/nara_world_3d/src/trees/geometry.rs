use std::f32::consts::TAU;

use nara_asset::model::{MeshAsset, MeshAssetError, MeshAttributes};
use nara_core::{DeterministicRng, Vec2, Vec3, Vec4};

use super::{TreeParams, TreePreset};

#[derive(Clone, Copy)]
pub(super) struct Detail {
    reduction: u32,
    tube_sides: u32,
    trunk_steps: u32,
    limb_steps: u32,
    fronds: u32,
    frond_sides: u32,
}

impl Detail {
    pub(super) const LEVELS: [Self; 3] = [
        Self {
            reduction: 1,
            tube_sides: 10,
            trunk_steps: 12,
            limb_steps: 6,
            fronds: 7,
            frond_sides: 7,
        },
        Self {
            reduction: 2,
            tube_sides: 7,
            trunk_steps: 8,
            limb_steps: 4,
            fronds: 5,
            frond_sides: 5,
        },
        Self {
            reduction: 3,
            tube_sides: 5,
            trunk_steps: 5,
            limb_steps: 2,
            fronds: 3,
            frond_sides: 4,
        },
    ];
}

struct Crown {
    start: f32,
    end: f32,
    bend: f32,
    frond_aspect: f32,
}

impl Crown {
    fn for_preset(preset: TreePreset) -> Self {
        let (start, end, bend, frond_aspect) = match preset {
            TreePreset::Oak => (0.31, 0.88, 0.13, 0.82),
            TreePreset::Pine => (0.24, 0.94, 0.06, 0.48),
            TreePreset::Ash => (0.43, 0.89, 0.20, 0.69),
            TreePreset::Aspen => (0.40, 0.93, 0.12, 0.80),
            TreePreset::Sakura => (0.30, 0.80, -0.34, 0.90),
        };
        Self {
            start,
            end,
            bend,
            frond_aspect,
        }
    }
}

#[derive(Clone, Copy)]
struct Branch {
    base: Vec3,
    span: Vec3,
    bend: Vec3,
    radii: Vec2,
}

impl Branch {
    fn point(self, t: f32) -> Vec3 {
        self.base + (self.span + self.bend * t) * t
    }

    fn velocity(self, t: f32) -> Vec3 {
        self.span + self.bend * (2.0 * t)
    }

    fn radius(self, t: f32) -> f32 {
        self.radii.x + (self.radii.y - self.radii.x) * t
    }
}

pub(super) fn build(
    params: &TreeParams,
    detail: Detail,
    leaf: Vec4,
    tip: Vec4,
) -> Result<(MeshAsset, MeshAsset), MeshAssetError> {
    let mut builder = TreeBuilder {
        params,
        crown: Crown::for_preset(params.preset),
        detail,
        leaf,
        tip,
        bark: MeshBuilder::default(),
        canopy: MeshBuilder::default(),
    };
    let rng = DeterministicRng::from_seed(params.seed);
    builder.grow(rng);
    Ok((builder.bark.finish()?, builder.canopy.finish()?))
}

struct TreeBuilder<'a> {
    params: &'a TreeParams,
    crown: Crown,
    detail: Detail,
    leaf: Vec4,
    tip: Vec4,
    bark: MeshBuilder,
    canopy: MeshBuilder,
}

impl TreeBuilder<'_> {
    fn grow(&mut self, rng: DeterministicRng) {
        let p = self.params;
        let mut leader = rng.fork_label("leader");
        let azimuth = leader.next_f32_unit();
        let bend = radial(azimuth) * (p.height * p.gnarliness * leader.range_f32(0.07, 0.22));
        let trunk = Branch {
            base: Vec3::ZERO,
            span: Vec3::Y * p.height,
            bend,
            radii: Vec2::new(p.trunk_radius, p.trunk_radius * (1.0 - p.trunk_taper)),
        };
        self.tube(trunk, true, leader);
        self.cluster(
            trunk.point(0.99),
            Vec3::Y,
            p.leaf_cluster_size * 0.77,
            leader,
        );

        let total = p.branch_count;
        let keep = total.div_ceil(self.detail.reduction);
        for ordinal in 0..keep {
            // Thin the same skeleton at each LOD, with limbs distributed up the trunk.
            let index = ordinal * total / keep;
            let mut branch_rng = rng.fork_u64(u64::from(index));
            let (fraction, mut turn) = if p.preset == TreePreset::Pine {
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
            let reach = match p.preset {
                TreePreset::Oak => 0.30 + fraction * (0.21 - 0.40 * fraction),
                TreePreset::Pine => 0.32 - 0.28 * fraction,
                TreePreset::Ash => 0.23 + fraction * (0.21 - 0.30 * fraction),
                TreePreset::Aspen => 0.19 - 0.11 * fraction,
                TreePreset::Sakura => 0.44 - 0.23 * fraction,
            };
            let length = p.height * reach * branch_rng.range_f32(0.83, 1.13);
            let angle = p.branch_angle_deg + branch_rng.range_f32(-9.0, 9.0) * p.gnarliness;
            let (spread, rise) = sin_cos_turns(angle.clamp(3.0, 90.0) / 360.0);
            let outward = radial(turn);
            let radius = (trunk.radius(t) * branch_rng.range_f32(0.44, 0.65)).min(length * 0.19);
            let limb = Branch {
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

    fn grow_limb(&mut self, branch: Branch, depth: u32, rng: DeterministicRng) {
        self.tube(branch, false, rng.fork_label("bark"));
        let mut leaf_rng = rng.fork_label("foliage");
        let density = self.params.canopy_density;
        let clusters = (1 + (density * 3.0) as u32).div_ceil(self.detail.reduction);
        let size = self.params.leaf_cluster_size * [1.0, 0.98, 0.79, 0.58][depth as usize];
        for index in 0..clusters {
            let u = (index as f32 + 1.0) / clusters as f32;
            let t = 0.42 + 0.60 * u + leaf_rng.range_f32(-0.06, 0.06);
            let outward = (branch.velocity(t).normalize() + Vec3::Y * 0.55).normalize_or(Vec3::Y);
            self.cluster(
                branch.point(t),
                outward,
                size * leaf_rng.range_f32(0.75, 1.20),
                leaf_rng.fork_u64(u64::from(index)),
            );
        }

        let max_depth = self
            .params
            .branch_levels
            .saturating_sub(self.detail.reduction - 1)
            .max(1);
        if depth >= max_depth {
            return;
        }
        let total: u32 = if depth == 1 { 4 } else { 3 };
        let keep = total.div_ceil(self.detail.reduction);
        for ordinal in 0..keep {
            let index = ordinal * total / keep;
            let mut fork = rng.fork_u64(u64::from(index));
            let t = 0.36 + (index as f32 + fork.range_f32(0.25, 0.65)) * (0.59 / total as f32);
            let direction = branch.velocity(t).normalize();
            let turn = fork.next_f32_unit();
            let lateral = radial(turn);
            let rise = if self.params.preset == TreePreset::Sakura {
                0.15
            } else {
                0.47
            };
            let heading =
                (direction * 0.64 + lateral * 0.73 + Vec3::Y * rise).normalize_or(lateral);
            let length = branch.span.length() * fork.range_f32(0.32, 0.53);
            let radius = (branch.radius(t) * fork.range_f32(0.44, 0.62)).min(length * 0.18);
            let twig = Branch {
                base: branch.point(t),
                span: heading * length,
                bend: (Vec3::Y * self.crown.bend + lateral * (self.params.gnarliness * 0.14))
                    * length,
                radii: Vec2::new(radius, radius * 0.18),
            };
            self.grow_limb(twig, depth + 1, fork);
        }
    }

    fn tube(&mut self, branch: Branch, trunk: bool, mut rng: DeterministicRng) {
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
                let shade = if self.params.preset == TreePreset::Aspen {
                    // Dark lenticels break up the pale trunk in narrow, interrupted bands.
                    let mark = sin_cos_turns(t * 4.0 + seed_turn).0 * relief;
                    0.91 - 0.33 * mark.max(0.0)
                } else {
                    0.84 + 0.13 * relief
                };
                self.bark.vertex(
                    center + outward * radius,
                    normal,
                    tangent.extend(1.0),
                    Vec2::new(u, t * length),
                    Vec3::splat(shade).extend(1.0),
                );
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

    fn cap(&mut self, branch: Branch, rim: u32, reference: Vec3, t: f32) {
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
            Vec4::splat(0.85),
        );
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
            let a = center + 1 + side;
            let b = center + 1 + (side + 1) % sides;
            self.bark
                .indices
                .push(if tip { [center, a, b] } else { [center, b, a] });
        }
    }

    fn cluster(&mut self, center: Vec3, outward: Vec3, radius: f32, mut rng: DeterministicRng) {
        let start = rng.next_f32_unit();
        for frond in 0..self.detail.fronds {
            let mut rng = rng.fork_u64(u64::from(frond));
            let along = radial(start + frond as f32 * 0.381_966);
            let spread =
                (along + outward * 0.67 + Vec3::Y * rng.range_f32(-0.6, 0.7)).normalize_or(along);
            let normal =
                (Vec3::Y * 0.79 + spread * 1.08 + along.cross(Vec3::Y) * rng.range_f32(-0.6, 0.6))
                    .normalize_or(Vec3::Y);
            let blend = (spread.y * 0.34 + rng.range_f32(0.28, 0.69)).clamp(0.0, 1.0);
            let color = self.leaf * (1.0 - blend) + self.tip * blend;
            self.canopy.frond(
                Frond {
                    center: center + spread * (radius * rng.range_f32(0.12, 0.79)),
                    outward: spread,
                    normal,
                    radius: radius * rng.range_f32(0.58, 1.02),
                    aspect: self.crown.frond_aspect,
                    color,
                },
                self.detail.frond_sides,
                rng,
            );
        }
    }
}

struct Frond {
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

    fn frond(&mut self, leaf: Frond, sides: u32, mut rng: DeterministicRng) {
        // A shallow, closed volume gives each frond an edge and a differently lit underside.
        let x = perpendicular(leaf.normal);
        let y = leaf.normal.cross(x);
        let top = self.positions.len() as u32;
        let tint = leaf.color * Vec4::new(0.80, 0.82, 0.78, 1.0);
        self.vertex(
            leaf.center + leaf.normal * leaf.radius * 0.28,
            leaf.normal,
            x.extend(1.0),
            Vec2::splat(0.5),
            leaf.color,
        );
        self.vertex(
            leaf.center - leaf.normal * leaf.radius * 0.16,
            -leaf.normal,
            x.extend(-1.0),
            Vec2::splat(0.5),
            tint,
        );
        for side in 0..sides {
            let (sin, cos) = sin_cos_turns(side as f32 / sides as f32);
            let scale = rng.range_f32(0.78, 1.12);
            let outline = (x * cos + y * (sin * leaf.aspect)) * scale;
            let position = leaf.center + outline * leaf.radius;
            let uv = Vec2::new(cos, sin) * (0.44 * scale) + 0.5;
            // Both faces use the same UV axes. The flipped underside normal reverses the
            // tangent frame's handedness, so each face needs its own rim vertices.
            for sign in [1.0, -1.0] {
                let face = leaf.normal * sign;
                let normal = (outline + face * 0.46 + leaf.outward * 0.37).normalize_or(face);
                let tangent = (x - normal * x.dot(normal)).normalize_or(perpendicular(normal));
                self.vertex(position, normal, tangent.extend(sign), uv, tint);
            }
            let a = top + 2 + 2 * side;
            let b = top + 2 + 2 * ((side + 1) % sides);
            self.indices.extend([[top, a, b], [top + 1, b + 1, a + 1]]);
        }
    }

    fn finish(mut self) -> Result<MeshAsset, MeshAssetError> {
        // Thin twig radii can disappear when added to the final f32 vertex positions.
        self.indices.retain(|triangle| {
            let [a, b, c] = triangle.map(|index| self.positions[index as usize]);
            (b - a).cross(c - a).length_squared() > 0.0
        });
        MeshAsset::new(
            self.positions,
            self.indices.into_flattened(),
            MeshAttributes {
                normals: Some(self.normals),
                tangents: Some(self.tangents),
                tex_coords_0: Some(self.uv),
                colors: Some(self.colors),
                ..Default::default()
            },
        )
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
