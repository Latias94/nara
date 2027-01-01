use super::*;
use nara_asset::model::{AuxVertexStream3d, MeshAsset, MeshAttributes, MeshAuxVertex};
use nara_core::Vec4;
use nara_geometry_gen::{EllipsoidNormalProxy3d, MeshBuilder3d};

pub(in crate::trees) fn build(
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
