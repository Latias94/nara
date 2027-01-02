//! Bind a GLB skin once, in its original palette order. No VRM metadata is required.
use super::{Entity, SpringBone3d, SpringCollider3d, Vec3};
use nara_asset::model::{
    SkeletonAsset, SkeletonAssetError, SkeletonJoint, SpringBoneRig, SpringChain, SpringCollider,
    SpringColliderGroup, SpringColliderShape, SpringJoint,
};
use std::f32::consts::PI;

/// Rates use SpringBone3d units. Gravity is a multiple of standard downward gravity.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoSpringRule {
    /// Local joint name prefix. Namespace separators ':' and '|' are not allowed.
    pub prefix: String,
    pub stiffness: f32,
    pub drag: f32,
    pub gravity_factor: f32,
    pub wind_sensitivity: f32,
    pub hit_radius: f32,
    pub max_angle: f32,
}

/// Match a joint and a direct child, or use a sphere when end is absent.
#[derive(Clone, Debug, PartialEq)]
pub struct AutoColliderRule {
    pub start: String,
    pub end: Option<String>,
    pub radius: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutoSpringRuleSet {
    /// Longest ASCII case-insensitive prefix wins. Later entries override equal prefixes.
    pub springs: Vec<AutoSpringRule>,
    /// First applicable pair per bone wins. Clear to disable collider generation.
    pub colliders: Vec<AutoColliderRule>,
}

impl AutoSpringRuleSet {
    #[must_use]
    pub fn standard_tactical_defaults() -> Self {
        let springs = [
            ("cloth_", 42., 8., 0.7, 1.1, 0.018, 1.1),
            ("cape_", 32., 6., 0.8, 1.6, 0.035, 1.3),
            ("banner_", 55., 5., 0.35, 2.2, 0.025, 1.4),
            ("flag_", 35., 4., 0.25, 2.6, 0.015, 1.6),
            ("tassel_", 18., 4.5, 1., 1.2, 0.012, 1.7),
            ("ribbon_", 22., 4., 0.45, 1.9, 0.01, 1.8),
            ("hair_", 60., 9., 0.65, 0.6, 0.02, 0.85),
        ]
        .into_iter()
        .map(
            |(prefix, stiffness, drag, gravity_factor, wind_sensitivity, hit_radius, max_angle)| {
                AutoSpringRule {
                    prefix: prefix.into(),
                    stiffness,
                    drag,
                    gravity_factor,
                    wind_sensitivity,
                    hit_radius,
                    max_angle,
                }
            },
        )
        .collect();
        let colliders = [
            ("hips", Some("spine"), 0.16),
            ("hips", Some("chest"), 0.16),
            ("spine", Some("chest"), 0.18),
            ("thigh_l", Some("calf_l"), 0.09),
            ("thigh_r", Some("calf_r"), 0.09),
            ("thigh", Some("calf"), 0.09),
            ("head", Some("head_end"), 0.1),
            ("head", None, 0.115),
        ]
        .into_iter()
        .map(|(start, end, radius)| AutoColliderRule {
            start: start.into(),
            end: end.map(String::from),
            radius,
        })
        .collect();
        Self { springs, colliders }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AutoSpringBindError {
    #[error(transparent)]
    Skeleton(#[from] SkeletonAssetError),
    #[error("joint count exceeds the spring solver limit")]
    TooManyJoints,
    #[error("invalid spring rule {0}")]
    SpringRule(usize),
    #[error("invalid collider rule {0}")]
    ColliderRule(usize),
}

/// Invalid input produces an empty rig and a typed diagnostic. Isolated matches, forks
/// without an incoming segment, and zero-length links do not generate single-joint solvers.
#[derive(Debug, Default)]
pub struct AutoSpringBindReport {
    pub error: Option<AutoSpringBindError>,
    pub unbound_joints: Vec<u16>,
    rig: SpringBoneRig,
    // Only values that cannot be recovered exactly from SpringJoint.
    settings: Vec<RuntimeSettings>,
    collider_rules: Vec<usize>,
    joint_count: usize,
}

#[derive(Debug)]
struct RuntimeSettings {
    stiffness: f32,
    drag: f32,
    wind_sensitivity: f32,
    max_angle: f32,
}

impl AutoSpringBindReport {
    /// All bone indices refer to the input palette, even for child-before-parent layouts.
    #[must_use]
    pub fn rig(&self) -> &SpringBoneRig {
        &self.rig
    }

    /// Bind to MeshSkin3d::joints(). Attach each returned component to its own owner.
    /// The asset format omits wind and cone limits, so retain this report through binding.
    #[must_use]
    pub fn spring(&self, index: usize, palette: &[Entity]) -> Option<SpringBone3d> {
        if palette.len() != self.joint_count {
            return None;
        }
        let chain = self.rig.springs.get(index)?;
        let joint = chain.joints.first()?;
        let rule = self.settings.get(index)?;
        Some(SpringBone3d {
            stiffness: rule.stiffness,
            drag: rule.drag,
            gravity: Vec3::from(joint.gravity_dir) * joint.gravity_power,
            radius: joint.hit_radius,
            max_angle: rule.max_angle,
            wind_sensitivity: rule.wind_sensitivity,
            colliders: self
                .rig
                .colliders
                .iter()
                .map(|c| palette[usize::from(c.bone)].into())
                .collect(),
            ..SpringBone3d::new(chain.joints.iter().map(|j| palette[usize::from(j.bone)]))
        })
    }

    /// Returns the [`AutoColliderRule`] index that produced `self.rig().colliders[index]`.
    #[must_use]
    pub fn collider_rule_index(&self, index: usize) -> Option<usize> {
        self.collider_rules.get(index).copied()
    }

    /// The entity already has the joint transform. Collider offsets are local to it.
    #[must_use]
    pub fn collider(&self, index: usize, palette: &[Entity]) -> Option<(Entity, SpringCollider3d)> {
        if palette.len() != self.joint_count {
            return None;
        }
        let c = self.rig.colliders.get(index)?;
        let shape = match c.shape {
            SpringColliderShape::Sphere { offset, radius } => SpringCollider3d::Sphere {
                offset: offset.into(),
                radius,
            },
            SpringColliderShape::Capsule {
                offset,
                tail,
                radius,
            } => SpringCollider3d::Capsule {
                start: offset.into(),
                end: tail.into(),
                radius,
            },
            _ => return None,
        };
        Some((palette[usize::from(c.bone)], shape))
    }
}

fn validate(
    joints: &[SkeletonJoint],
    rules: &AutoSpringRuleSet,
) -> Result<(), AutoSpringBindError> {
    if joints.len() > super::super::chain::MAX_NODES {
        return Err(AutoSpringBindError::TooManyJoints);
    }
    for (i, r) in rules.springs.iter().enumerate() {
        if r.prefix.trim().is_empty()
            || r.prefix.contains([':', '|'])
            || !(0.0..=PI).contains(&r.max_angle)
            || ![
                r.stiffness,
                r.drag,
                r.gravity_factor * 9.81,
                r.wind_sensitivity,
                r.hit_radius,
            ]
            .into_iter()
            .all(|v| v >= 0.0 && (v * v).is_finite())
        {
            return Err(AutoSpringBindError::SpringRule(i));
        }
    }
    for (i, r) in rules.colliders.iter().enumerate() {
        if humanoid_name(&r.start).is_empty()
            || r.end.as_ref().is_some_and(|s| humanoid_name(s).is_empty())
            || r.radius <= 0.0
            || !(r.radius * r.radius).is_finite()
        {
            return Err(AutoSpringBindError::ColliderRule(i));
        }
    }
    // Reuse the asset's nonrecursive hierarchy and inverse-bind checks. Names are irrelevant.
    SkeletonAsset::new(
        joints
            .iter()
            .map(|j| SkeletonJoint {
                name: String::new(),
                ..*j
            })
            .collect(),
    )?;
    Ok(())
}

fn base_name(name: &str) -> &str {
    name.rsplit([':', '|']).next().unwrap_or(name)
}

fn humanoid_name(name: &str) -> String {
    let name: String = base_name(name)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match name.as_str() {
        "pelvis" => "hips",
        "headtopend" => "headend",
        "spine01" | "jbipcspine" => "spine",
        "spine1" | "spine001" | "spine02" | "jbipcchest" => "chest",
        "jbipchips" => "hips",
        "jbipchead" => "head",
        "leftupleg" | "leftupperleg" | "leftthigh" | "thighl" | "lthigh" | "jbiplupperleg" => {
            "thigh_l"
        }
        "rightupleg" | "rightupperleg" | "rightthigh" | "thighr" | "rthigh" | "jbiprupperleg" => {
            "thigh_r"
        }
        "leftleg" | "leftlowerleg" | "leftcalf" | "calfl" | "lcalf" | "shinl" | "lshin"
        | "jbipllowerleg" => "calf_l",
        "rightleg" | "rightlowerleg" | "rightcalf" | "calfr" | "rcalf" | "shinr" | "rshin"
        | "jbiprlowerleg" => "calf_r",
        _ => return name,
    }
    .into()
}

fn link_offset(j: &SkeletonJoint) -> Option<Vec3> {
    let v = Vec3::from(j.local_transform.translation);
    let len = v.length_squared();
    (len.is_finite() && len > 1e-12).then_some(v)
}

fn colliders(
    joints: &[SkeletonJoint],
    children: &[Vec<usize>],
    rules: &[AutoColliderRule],
) -> (Vec<SpringCollider>, Vec<usize>) {
    if rules.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let names: Vec<_> = joints.iter().map(|j| humanoid_name(&j.name)).collect();
    let rules: Vec<_> = rules
        .iter()
        .map(|r| {
            (
                humanoid_name(&r.start),
                r.end.as_deref().map(humanoid_name),
                r.radius,
            )
        })
        .collect();
    let mut out_colliders = Vec::new();
    let mut out_rule_indices = Vec::new();
    for (i, name) in names.iter().enumerate() {
        if let Some((rule_index, collider)) =
            rules
                .iter()
                .enumerate()
                .find_map(|(rule_index, (start, end, radius))| {
                    if start != name || name.is_empty() {
                        return None;
                    }
                    let offset = [0.; 3];
                    let radius = *radius;
                    let shape = if let Some(end) = end {
                        let child = children[i].iter().find(|&&c| &names[c] == end)?;
                        let tail = link_offset(&joints[*child])?.to_array();
                        SpringColliderShape::Capsule {
                            offset,
                            tail,
                            radius,
                        }
                    } else {
                        SpringColliderShape::Sphere { offset, radius }
                    };
                    Some((
                        rule_index,
                        SpringCollider {
                            bone: i as u16,
                            shape,
                            extended_fallback: None,
                        },
                    ))
                })
        {
            out_colliders.push(collider);
            out_rule_indices.push(rule_index);
        }
    }
    (out_colliders, out_rule_indices)
}

/// Split maximal runs at a fork or a rule change. A fork may be the passive tip of the
/// incoming chain, but never a shared rotating pivot. Emit in root palette index order.
#[must_use]
pub fn build_spring_rig_from_joints(
    joints: &[SkeletonJoint],
    rules: &AutoSpringRuleSet,
) -> AutoSpringBindReport {
    if let Err(error) = validate(joints, rules) {
        return AutoSpringBindReport {
            error: Some(error),
            ..Default::default()
        };
    }
    let mut children = vec![Vec::new(); joints.len()];
    let mut matches = Vec::with_capacity(joints.len());
    for (i, joint) in joints.iter().enumerate() {
        if let Some(p) = joint.parent {
            children[p as usize].push(i);
        }
        let name = base_name(&joint.name);
        matches.push(
            rules
                .springs
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    name.get(..r.prefix.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(&r.prefix))
                })
                .max_by_key(|(_, r)| r.prefix.len())
                .map(|(i, _)| i),
        );
    }
    let mut report = AutoSpringBindReport {
        joint_count: joints.len(),
        ..Default::default()
    };
    let rig = &mut report.rig;
    rig.spec_version = "1.0".into();
    let (built_colliders, built_collider_rules) = colliders(joints, &children, &rules.colliders);
    rig.colliders = built_colliders;
    report.collider_rules = built_collider_rules;
    if !rig.colliders.is_empty() {
        rig.collider_groups.push(SpringColliderGroup {
            name: None,
            colliders: (0..rig.colliders.len() as u32).collect(),
        });
    }
    let mut next = vec![None; joints.len()];
    let mut incoming = vec![false; joints.len()];
    for (i, branch) in children.iter().enumerate() {
        if matches[i].is_none() {
            continue;
        }
        let mut same_rule = branch
            .iter()
            .copied()
            .filter(|&child| matches[child] == matches[i]);
        if let Some(child) = same_rule.next()
            && same_rule.next().is_none()
            && link_offset(&joints[child]).is_some()
        {
            next[i] = Some(child);
            incoming[child] = true;
        }
    }
    for (i, matched) in matches.iter().enumerate() {
        let Some(index) = *matched else {
            continue;
        };
        if incoming[i] {
            continue;
        }
        if next[i].is_none() {
            report.unbound_joints.push(i as u16);
            continue;
        }
        let rule = &rules.springs[index];
        let drag_force = 1.0 - (-rule.drag * super::rig::FIXED_DT).exp();
        let chain = std::iter::successors(Some(i), |&j| next[j])
            .map(|j| SpringJoint {
                bone: j as u16,
                hit_radius: rule.hit_radius,
                stiffness: rule.stiffness / 60.0,
                gravity_power: 9.81 * rule.gravity_factor,
                gravity_dir: Vec3::NEG_Y.to_array(),
                drag_force,
            })
            .collect();
        rig.springs.push(SpringChain {
            name: (joints[i].name.len() <= 4096).then(|| joints[i].name.clone()),
            center_bone: None,
            collider_groups: if rig.colliders.is_empty() {
                vec![]
            } else {
                vec![0]
            },
            joints: chain,
        });
        report.settings.push(RuntimeSettings {
            stiffness: rule.stiffness,
            drag: rule.drag,
            wind_sensitivity: rule.wind_sensitivity,
            max_angle: rule.max_angle,
        });
    }
    report
}
