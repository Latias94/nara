//! Pose diagnostics in the converted model basis.
use crate::ModelImportAnimation;
use baozi::{
    Scene,
    scene::{LogicalMesh, MorphDelta},
};
use nara_animation::{KeyframeValue, PropertyAnimationClip};
use nara_asset::{
    AssetProductRef, ImportError,
    model::{ModelNode, VertexSkin},
};
use nara_core::{Aabb3d, Affine3A, Mat4, Quat, Vec3};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment as Segment};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    rc::Rc,
};

// A mesh can be placed many times with different skins. Compact the vertex rows
// once, then resolve only the referenced palette slots against each skin.
#[derive(Default)]
struct Influences {
    rows: Vec<Vec<VertexSkin>>,
    slots: Vec<usize>,
}

impl Influences {
    fn new(mesh: &LogicalMesh) -> Result<Self, ImportError> {
        let mut result = Self::default();
        let mut remap = HashMap::new();
        for primitive in &mesh.primitives {
            let rows = primitive
                .influences
                .as_ref()
                .ok_or_else(|| ImportError::adapter("missing vertex influences"))?;
            let mut vertices = Vec::with_capacity(primitive.positions.len());
            for i in 0..primitive.positions.len() {
                let (slots, values) = rows
                    .row(i)
                    .ok_or_else(|| ImportError::adapter("missing vertex influences"))?;
                let mut vertex = crate::geometry::weights(slots, values)?;
                for (slot, weight) in vertex.joints.iter_mut().zip(vertex.weights) {
                    if weight > 0. {
                        let source = usize::from(*slot);
                        *slot = *remap.entry(source).or_insert_with(|| {
                            // Source slots are u16, so their unique indices also fit.
                            let active = result.slots.len() as u16;
                            result.slots.push(source);
                            active
                        });
                    }
                }
                vertices.push(vertex);
            }
            result.rows.push(vertices);
        }
        Ok(result)
    }
}

struct DeformedMesh<'a> {
    index: usize,
    mesh: &'a LogicalMesh,
    joints: Vec<(usize, Affine3A)>,
    influences: Rc<Influences>,
}

pub(super) struct ModelBounds<'a> {
    pub rest: Option<Aabb3d>,
    rest_world: Vec<Affine3A>,
    remaining: usize,
    order: Vec<usize>,
    rigid: Vec<(usize, Aabb3d)>,
    deformed: Vec<DeformedMesh<'a>>,
    roots: HashSet<usize>,
    authored: HashMap<usize, (Vec3, Quat, Vec3)>,
}

fn world_transforms(nodes: &[ModelNode], order: &[usize], world: &mut [Affine3A]) {
    for &i in order {
        if let Some(parent) = nodes[i].parent {
            world[i] = world[parent as usize] * world[i];
        }
    }
}

fn transformed(bounds: Aabb3d, world: Affine3A) -> Result<Aabb3d, ImportError> {
    let points = (0..8).map(|corner| {
        let p = Vec3::from_array(std::array::from_fn(|axis| {
            if corner & (1 << axis) == 0 {
                bounds.min()[axis]
            } else {
                bounds.max()[axis]
            }
        }));
        world.transform_point3(p)
    });
    Aabb3d::from_points(points).ok_or_else(|| ImportError::adapter("non-finite model bounds"))
}

impl DeformedMesh<'_> {
    fn work(&self) -> usize {
        self.mesh.primitives.iter().fold(self.joints.len(), |n, p| {
            n.saturating_add(p.positions.len().saturating_mul(1 + p.morph_deltas.len()))
        })
    }
    fn bounds(&self, world: &[Affine3A], weights: &[f32]) -> Result<Aabb3d, ImportError> {
        let palette: Vec<_> = self
            .joints
            .iter()
            .map(|&(joint, bind)| world[joint] * bind)
            .collect();
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        for (primitive_index, primitive) in self.mesh.primitives.iter().enumerate() {
            if weights.len() != primitive.morph_deltas.len() {
                return Err(ImportError::adapter("morph weight count mismatch"));
            }
            for i in 0..primitive.positions.len() {
                let mut p = Vec3::from_array(primitive.positions.get_f64(i).map(|x| x as f32));
                for (target, &weight) in primitive.morph_deltas.iter().zip(weights) {
                    let delta = match &target.positions {
                        None => continue,
                        Some(MorphDelta::Dense(values)) => values[i],
                        Some(MorphDelta::Sparse { indices, values }) => {
                            let Ok(j) = indices.binary_search(&(i as u32)) else {
                                continue;
                            };
                            values[j]
                        }
                        _ => return Err(ImportError::adapter("unsupported morph delta encoding")),
                    };
                    p += Vec3::from_array(delta) * weight;
                }
                // Joint matrices already include the mesh-to-model transform.
                let point = if palette.is_empty() {
                    world[self.index].transform_point3(p)
                } else {
                    let skin = &self.influences.rows[primitive_index][i];
                    let mut sum = Vec3::ZERO;
                    for (slot, w) in skin.joints.into_iter().zip(skin.weights) {
                        if w > 0.0 {
                            sum += palette[usize::from(slot)].transform_point3(p) * w;
                        }
                    }
                    sum
                };
                if !point.is_finite() {
                    return Err(ImportError::adapter("non-finite posed vertex"));
                }
                min = min.min(point);
                max = max.max(point);
            }
        }
        Aabb3d::new(min, max).ok_or_else(|| ImportError::adapter("invalid posed bounds"))
    }
}

impl<'a> ModelBounds<'a> {
    pub fn new(
        scene: &'a Scene,
        nodes: &[ModelNode],
        node_to_model: &[u32],
        instance_nodes: &[usize],
        meshes: &HashMap<AssetProductRef, Aabb3d>,
        authored_joints: &HashSet<baozi::scene::NodeId>,
    ) -> Result<Self, ImportError> {
        // Parents can follow children in glTF. Traverse the validated forest iteratively.
        let mut children = vec![Vec::new(); nodes.len()];
        let mut order = Vec::new();
        for (i, n) in nodes.iter().enumerate() {
            if let Some(parent) = n.parent {
                children[parent as usize].push(i);
            } else {
                order.push(i);
            }
        }
        let mut roots: HashSet<_> = order.iter().copied().collect();
        let mut i = 0;
        while i < order.len() {
            let node = order[i];
            order.extend_from_slice(&children[node]);
            i += 1;
        }
        let mut world: Vec<_> = nodes.iter().map(|n| n.local_transform).collect();
        world_transforms(nodes, &order, &mut world);
        if world.iter().any(|transform| !transform.is_finite()) {
            return Err(ImportError::adapter("non-finite world transform"));
        }
        let mut remaining = 128 * 1024 * 1024usize;
        let mut rest: Option<Aabb3d> = None;
        let mut rigid = Vec::new();
        let mut deformed = Vec::new();
        let mut cached = HashMap::new();
        for (&index, instance) in instance_nodes.iter().zip(&scene.mesh_instances) {
            let mesh = &scene[instance.mesh];
            let node = &nodes[index];
            if instance.skin.is_none() && mesh.morph_targets.is_empty() {
                for p in &node.primitives {
                    let bounds = meshes
                        .get(&p.mesh)
                        .copied()
                        .ok_or_else(|| ImportError::adapter("missing primitive bounds"))?;
                    let b = transformed(bounds, world[index])?;
                    rest = Some(rest.map_or(b, |old| old.union(b)));
                    rigid.push((index, bounds));
                }
                continue;
            }
            let mut joints = Vec::new();
            let influences = if let Some(id) = instance.skin {
                let skin = &scene[id];
                let shared = match cached.entry(instance.mesh) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Rc::new(Influences::new(mesh)?))
                    }
                };
                for &source in &shared.slots {
                    let (joint, bind) = skin
                        .joints
                        .get(source)
                        .zip(skin.inverse_bind_matrices.get(source))
                        .ok_or_else(|| ImportError::adapter("invalid skin joint"))?;
                    joints.push((
                        node_to_model[joint.index()] as usize,
                        Affine3A::from_mat4(Mat4::from_cols_array_2d(&bind.columns)),
                    ));
                }
                Rc::clone(shared)
            } else {
                Rc::default()
            };
            let placement = DeformedMesh {
                index,
                mesh,
                joints,
                influences,
            };
            let weights = node
                .morph_weights
                .as_deref()
                .unwrap_or(&mesh.default_morph_weights);
            remaining = remaining
                .checked_sub(placement.work())
                .ok_or_else(|| ImportError::adapter("rest pose work budget exceeded"))?;
            let b = placement.bounds(&world, weights)?;
            rest = Some(rest.map_or(b, |old| old.union(b)));
            deformed.push(placement);
        }
        let mut authored = HashMap::new();
        if scene.animations.is_empty() {
            return Ok(Self {
                rest,
                rest_world: world,
                remaining,
                order,
                rigid,
                deformed,
                roots,
                authored,
            });
        }
        // Matrix decomposition loses signed scales and is undefined for zero scale.
        for (id, node) in scene.nodes_iter() {
            if let baozi::scene::AuthoredTransform::Trs {
                translation,
                rotation,
                scale,
            } = node.transform
            {
                authored.insert(
                    node_to_model[id.index()] as usize,
                    (
                        Vec3::from_array(scale.to_array()),
                        Quat::from_array(rotation.normalize_or_identity().to_array()),
                        Vec3::from_array(translation.to_array()),
                    ),
                );
            }
        }
        // Track top-level authored joints (before ReorderSkinPalette promotes static container
        // ancestors such as `skin.skeleton`) as well as any VRM hips bone for root motion.
        let joints: HashSet<_> = if authored_joints.is_empty() {
            scene
                .skins
                .iter()
                .flat_map(|s| s.joints.iter().map(|id| node_to_model[id.index()] as usize))
                .collect()
        } else {
            authored_joints
                .iter()
                .map(|id| node_to_model[id.index()] as usize)
                .collect()
        };
        let mut has_joint_parent = vec![false; nodes.len()];
        for &i in &order {
            has_joint_parent[i] = nodes[i]
                .parent
                .is_some_and(|p| joints.contains(&(p as usize)) || has_joint_parent[p as usize]);
            if joints.contains(&i) && !has_joint_parent[i] {
                roots.insert(i);
            }
        }
        if let Some(hips) = scene.vrm.as_ref().and_then(|vrm| vrm.human_bone("hips")) {
            roots.insert(node_to_model[hips.index()] as usize);
        }
        Ok(Self {
            rest,
            rest_world: world,
            remaining,
            order,
            rigid,
            deformed,
            roots,
            authored,
        })
    }

    pub fn sample(
        &mut self,
        nodes: &[ModelNode],
        animation: &PropertyAnimationClip,
        name: Option<String>,
        clip: AssetProductRef,
        duration_secs: f32,
    ) -> Result<ModelImportAnimation, ImportError> {
        let lookup: HashMap<_, _> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        let translation = ComponentFieldPath::from_fields(["translation"]);
        let scale = ComponentFieldPath::from_fields(["scale"]);
        let rotation = ComponentFieldPath::from_fields(["rotation"]);
        let mut times = BTreeSet::new();
        let mut tracks = Vec::new();
        let mut motion = None;
        for track in animation.tracks() {
            let weight_slot = match track.path.segments() {
                [Segment::Field(field), Segment::Index(slot)] if field == "weights" => {
                    Some(*slot as usize)
                }
                _ => None,
            };
            if weight_slot.is_none()
                && track.path != translation
                && track.path != rotation
                && track.path != scale
            {
                continue;
            }
            let Some(&index) = track.target_child.as_ref().and_then(|id| lookup.get(id)) else {
                continue;
            };
            tracks.push((index, track, weight_slot));
            self.remaining = self
                .remaining
                .checked_sub(track.keyframes().len())
                .ok_or_else(|| ImportError::adapter("animation key budget exceeded"))?;
            for key in track.keyframes() {
                times.insert(key.time);
                if times.len() > 1_048_576 {
                    return Err(ImportError::adapter(
                        "animation sample time budget exceeded",
                    ));
                }
            }
            if self.roots.contains(&index)
                && track.path == translation
                && motion.is_none()
                && let (Some(first), Some(last)) =
                    (track.keyframes().first(), track.keyframes().last())
                && let (KeyframeValue::Vec3(a), KeyframeValue::Vec3(b)) =
                    (&first.value, &last.value)
            {
                motion = Some((*b - *a).to_array());
            }
        }
        let mut sampled_bounds = self.rest;
        let mut local = HashMap::new();
        for &(index, _, slot) in &tracks {
            if slot.is_some() {
                continue;
            }
            local.entry(index).or_insert_with(|| {
                self.authored
                    .get(&index)
                    .copied()
                    .unwrap_or_else(|| nodes[index].local_transform.to_scale_rotation_translation())
            });
        }
        let morph: HashSet<_> = tracks
            .iter()
            .filter_map(|&(i, _, slot)| slot.map(|_| i))
            .collect();
        let mut moved = vec![false; nodes.len()];
        let mut order = Vec::new();
        for &i in &self.order {
            moved[i] = local.contains_key(&i) || nodes[i].parent.is_some_and(|p| moved[p as usize]);
            if moved[i] {
                order.push(i);
            }
        }
        let rigid: Vec<_> = self
            .rigid
            .iter()
            .copied()
            .filter(|&(i, _)| moved[i])
            .collect();
        let deformed: Vec<_> = self
            .deformed
            .iter()
            .filter(|mesh| {
                morph.contains(&mesh.index)
                    || (mesh.joints.is_empty() && moved[mesh.index])
                    || mesh.joints.iter().any(|&(j, _)| moved[j])
            })
            .collect();
        let per_sample = deformed
            .iter()
            .fold(order.len() + tracks.len() + 8 * rigid.len(), |n, mesh| {
                n.saturating_add(mesh.work())
            });
        self.remaining = self
            .remaining
            .checked_sub(
                times
                    .len()
                    .saturating_mul(per_sample)
                    .saturating_add(nodes.len()),
            )
            .ok_or_else(|| ImportError::adapter("animation bounds work budget exceeded"))?;
        let mut weights: HashMap<_, _> = deformed
            .iter()
            .map(|p| {
                (
                    p.index,
                    nodes[p.index]
                        .morph_weights
                        .as_deref()
                        .unwrap_or(&p.mesh.default_morph_weights)
                        .to_vec(),
                )
            })
            .collect();
        let mut world = self.rest_world.clone();
        for t in times {
            // Every animated component gets replaced at every sample.
            for &(i, track, slot) in &tracks {
                if let Some(slot) = slot {
                    let weight = weights
                        .get_mut(&i)
                        .and_then(|v| v.get_mut(slot))
                        .ok_or_else(|| ImportError::adapter("invalid morph animation target"))?;
                    if let KeyframeValue::F32(v) = track.sample(t).as_ref() {
                        *weight = *v;
                    }
                    continue;
                }
                let Some((s, r, p)) = local.get_mut(&i) else {
                    continue;
                };
                match track.sample(t).as_ref() {
                    KeyframeValue::Vec3(v) if track.path == translation => *p = *v,
                    KeyframeValue::Vec3(v) => *s = *v,
                    KeyframeValue::Quat(q) => *r = *q,
                    _ => continue,
                }
            }
            for &i in &order {
                let n = &nodes[i];
                world[i] = local.get(&i).map_or(n.local_transform, |&(s, r, p)| {
                    Affine3A::from_scale_rotation_translation(s, r, p)
                });
            }
            world_transforms(nodes, &order, &mut world);
            for &(index, bounds) in &rigid {
                let b = transformed(bounds, world[index])?;
                sampled_bounds = Some(sampled_bounds.map_or(b, |old| old.union(b)));
            }
            for placement in &deformed {
                let b = placement.bounds(&world, &weights[&placement.index])?;
                sampled_bounds = Some(sampled_bounds.map_or(b, |old| old.union(b)));
            }
        }
        let diagonal = |b: Aabb3d| b.max().as_dvec3().distance(b.min().as_dvec3());
        let bounds_drift_ratio = sampled_bounds
            .zip(self.rest)
            .map(|(animated, rest)| (diagonal(animated) / diagonal(rest)) as f32)
            .filter(|v| v.is_finite());
        Ok(ModelImportAnimation {
            name,
            clip,
            skeletal_clip: None,
            duration_secs,
            sampled_bounds,
            bounds_drift_ratio,
            root_motion_displacement: motion,
        })
    }
}
