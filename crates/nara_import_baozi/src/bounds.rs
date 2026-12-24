//! CPU diagnostics use the same per-primitive rest boxes as ModelBounds3d.
use crate::ModelImportAnimation;
use baozi::Scene;
use nara_animation::{KeyframeValue, PropertyAnimationClip};
use nara_asset::{AssetProductRef, ImportError, model::ModelNode};
use nara_core::{Aabb3d, Affine3A, Mat4, Quat, Vec3};
use nara_reflect::ComponentFieldPath;
use std::collections::{BTreeSet, HashMap, HashSet};

pub(super) struct ModelBounds {
    pub rest: Option<Aabb3d>,
    order: Vec<usize>,
    // For animated skinning use the union of joint-transformed rest boxes.
    placements: Vec<(usize, Affine3A, Aabb3d)>,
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

impl ModelBounds {
    pub fn new(
        scene: &Scene,
        nodes: &[ModelNode],
        meshes: &HashMap<AssetProductRef, Aabb3d>,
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
        let mut rest: Option<Aabb3d> = None;
        let mut placements = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            for p in &node.primitives {
                let bounds = meshes[&p.mesh];
                let b = transformed(bounds, world[index])?;
                rest = Some(rest.map_or(b, |old| old.union(b)));
                if node.skin.is_none() {
                    placements.push((index, Affine3A::IDENTITY, bounds));
                }
            }
        }
        let mut authored = HashMap::new();
        if scene.animations.is_empty() {
            return Ok(Self {
                rest,
                order,
                placements,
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
                    id.index(),
                    (
                        Vec3::from_array(scale.to_array()),
                        Quat::from_array(rotation.normalize_or_identity().to_array()),
                        Vec3::from_array(translation.to_array()),
                    ),
                );
            }
        }
        let joints: HashSet<_> = scene
            .skins
            .iter()
            .flat_map(|s| s.joints.iter().map(|id| id.index()))
            .collect();
        let mut has_joint_parent = vec![false; nodes.len()];
        for &i in &order {
            has_joint_parent[i] = nodes[i]
                .parent
                .is_some_and(|p| joints.contains(&(p as usize)) || has_joint_parent[p as usize]);
            if joints.contains(&i) && !has_joint_parent[i] {
                roots.insert(i);
            }
        }
        for instance in &scene.mesh_instances {
            let Some(skin) = instance.skin else { continue };
            let skin = &scene[skin];
            let mesh = &scene[instance.mesh];
            // Bound only vertices influenced by each joint. Their convex blends stay inside the union box.
            let mut boxes = vec![None::<Aabb3d>; skin.joints.len()];
            for p in &mesh.primitives {
                let Some(influences) = &p.influences else {
                    continue;
                };
                for v in 0..p.positions.len() {
                    let point = Vec3::from_array(p.positions.get_f64(v).map(|x| x as f32));
                    let Some((indices, weights)) = influences.row(v) else {
                        continue;
                    };
                    for (&slot, &weight) in indices.iter().zip(weights) {
                        if weight <= 0.0 {
                            continue;
                        }
                        let b = &mut boxes[slot as usize];
                        *b = Aabb3d::new(
                            b.map_or(point, |b| b.min().min(point)),
                            b.map_or(point, |b| b.max().max(point)),
                        );
                    }
                }
            }
            for ((id, bind), bounds) in skin
                .joints
                .iter()
                .zip(&skin.inverse_bind_matrices)
                .zip(boxes)
            {
                if let Some(bounds) = bounds {
                    placements.push((
                        id.index(),
                        Affine3A::from_mat4(Mat4::from_cols_array_2d(&bind.columns)),
                        bounds,
                    ));
                }
            }
        }
        Ok(Self {
            rest,
            order,
            placements,
            roots,
            authored,
        })
    }

    pub fn sample(
        &self,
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
            if track.path != translation && track.path != rotation && track.path != scale {
                continue;
            }
            let Some(&index) = track.target_child.as_ref().and_then(|id| lookup.get(id)) else {
                continue;
            };
            tracks.push((index, track));
            times.extend(track.keyframes().iter().map(|k| k.time));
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
        for &(index, _) in &tracks {
            local.entry(index).or_insert_with(|| {
                self.authored
                    .get(&index)
                    .copied()
                    .unwrap_or_else(|| nodes[index].local_transform.to_scale_rotation_translation())
            });
        }
        let mut world = vec![Affine3A::IDENTITY; nodes.len()];
        for t in times {
            // Every animated component gets replaced at every sample.
            for &(i, track) in &tracks {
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
            for (i, n) in nodes.iter().enumerate() {
                world[i] = local.get(&i).map_or(n.local_transform, |&(s, r, p)| {
                    Affine3A::from_scale_rotation_translation(s, r, p)
                });
            }
            world_transforms(nodes, &self.order, &mut world);
            for &(index, bind, bounds) in &self.placements {
                let b = transformed(bounds, world[index] * bind)?;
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
            duration_secs,
            sampled_bounds,
            bounds_drift_ratio,
            root_motion_displacement: motion,
        })
    }
}
