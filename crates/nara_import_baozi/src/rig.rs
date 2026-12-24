use crate::ModelImportWarning;
use baozi::Scene;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RigNamingConvention {
    Mixamo,
    VrmHumanoid,
    UnityHumanoid,
    TripoOrGeneric,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRigDiagnostics {
    pub skeleton_count: usize,
    /// Distinct joint nodes across all palettes.
    pub joint_count: usize,
    pub detected_convention: RigNamingConvention,
    pub matched_humanoid_bones: Vec<String>,
    pub missing_core_humanoid_bones: Vec<String>,
    /// Mesh placements with influence streams but no bound skeleton.
    pub unbound_skin_nodes: usize,
}

const SLOTS: [&str; 16] = [
    "hips",
    "spine",
    "chest",
    "head",
    "left_upper_arm",
    "left_lower_arm",
    "left_hand",
    "right_upper_arm",
    "right_lower_arm",
    "right_hand",
    "left_upper_leg",
    "left_lower_leg",
    "left_foot",
    "right_upper_leg",
    "right_lower_leg",
    "right_foot",
];

fn slot(name: &str) -> Option<usize> {
    let key = name
        .rsplit(':')
        .next()?
        .trim_start_matches("mixamorig")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>();
    for (index, aliases) in [
        &["hips", "pelvis"][..],
        &["spine", "spine0", "spine00"],
        &["chest", "spine1", "spine01", "spine001"],
        &["head"],
    ]
    .iter()
    .enumerate()
    {
        if aliases.iter().any(|s| key.ends_with(s)) {
            return Some(index);
        }
    }
    for (side, short, vrm, offset) in [("left", "l", "jbipl", 0), ("right", "r", "jbipr", 3)] {
        for (index, aliases) in [
            (4, &["upperarm", "uparm", "arm"][..]),
            (5, &["lowerarm", "forearm"]),
            (6, &["hand", "wrist"]),
            (10, &["upperleg", "upleg", "thigh"]),
            (11, &["lowerleg", "leg", "calf", "shin"]),
            (12, &["foot", "ankle"]),
        ] {
            if aliases.iter().any(|alias| {
                key.strip_suffix(alias).is_some_and(|prefix| {
                    prefix.ends_with(side) || prefix == short || prefix.ends_with(vrm)
                }) || key
                    .strip_suffix(short)
                    .is_some_and(|part| part.strip_prefix("def").unwrap_or(part) == *alias)
            }) {
                return Some(index + offset);
            }
        }
    }
    None
}

pub(super) fn inspect(
    scene: &Scene,
    warnings: &mut Vec<ModelImportWarning>,
) -> Option<ModelRigDiagnostics> {
    use RigNamingConvention::*;
    let unbound_skin_nodes = scene
        .mesh_instances
        .iter()
        .filter(|i| {
            i.skin.is_none()
                && scene[i.mesh]
                    .primitives
                    .iter()
                    .any(|p| p.influences.is_some())
        })
        .map(|i| i.node)
        .collect::<HashSet<_>>()
        .len();
    if scene.skins.is_empty() && unbound_skin_nodes == 0 {
        return None;
    }
    let joints: HashSet<_> = scene
        .skins
        .iter()
        .flat_map(|skin| skin.joints.iter().copied())
        .collect();
    let mut matched = [false; 16];
    let mut convention = 0;
    for joint in &joints {
        let Some(raw) = &scene[*joint].name else {
            continue;
        };
        let name = raw.to_ascii_lowercase();
        if let Some(index) = slot(&name) {
            matched[index] = true;
        }
        convention = convention.max(if name.contains("mixamorig") {
            4
        } else if name.contains("j_bip_")
            || name.contains("vrm")
            || raw.starts_with("leftUpper")
            || raw.starts_with("rightUpper")
        {
            3
        } else if name.contains("unity")
            || name.starts_with("leftupper")
            || name.starts_with("rightupper")
        {
            2
        } else if !name.is_empty() {
            1
        } else {
            0
        });
    }
    let mut matched_humanoid_bones = Vec::new();
    let mut missing_core_humanoid_bones = Vec::new();
    for (slot, found) in SLOTS.into_iter().zip(matched) {
        if found {
            matched_humanoid_bones.push(slot.to_owned());
        } else {
            missing_core_humanoid_bones.push(slot.to_owned());
        }
    }
    if !matched_humanoid_bones.is_empty() && !missing_core_humanoid_bones.is_empty() {
        warnings.push(ModelImportWarning::RigIncompleteHumanoid {
            missing_bones: missing_core_humanoid_bones.clone(),
        });
    }
    Some(ModelRigDiagnostics {
        skeleton_count: scene.skins.len(),
        joint_count: joints.len(),
        detected_convention: [Unknown, TripoOrGeneric, UnityHumanoid, VrmHumanoid, Mixamo]
            [convention],
        matched_humanoid_bones,
        missing_core_humanoid_bones,
        unbound_skin_nodes,
    })
}

#[test]
fn common_bone_aliases_are_side_specific() {
    for (name, expected) in [
        ("mixamorig:leftarm", 4),
        ("j_bip_r_lowerarm", 8),
        ("rightupperleg", 13),
        ("def-forearm.l", 5),
        ("thigh.r", 13),
        ("leftleg", 11),
        ("hand.l", 6),
    ] {
        assert_eq!(slot(name), Some(expected), "{name}");
    }
    assert_eq!(slot("mixamorig:lefthandindex1"), None);
}
