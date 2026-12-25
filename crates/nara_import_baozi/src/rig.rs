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
    /// Slots identified on at least one skin.
    pub matched_humanoid_bones: Vec<String>,
    /// Slots missing from at least one independent humanoid candidate.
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
    let name = name.rsplit(':').next()?.to_ascii_lowercase();
    let name = ["mixamorig", "def_", "def-", "j_bip_c_", "unity_"]
        .into_iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .unwrap_or(&name);
    let key = name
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
        if aliases.contains(&key.as_str()) {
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
                key.strip_suffix(alias)
                    .is_some_and(|prefix| prefix == side || prefix == short || prefix == vrm)
                    || key.strip_suffix(short).is_some_and(|part| part == *alias)
            }) {
                return Some(index + offset);
            }
        }
    }
    None
}

fn summarize_skins<'a>(
    skins: impl Iterator<Item = impl Iterator<Item = &'a str>>,
) -> ([bool; 16], [bool; 16]) {
    let mut matched = [false; 16];
    let mut missing = [false; 16];
    for names in skins {
        let mut found = [false; 16];
        for index in names.filter_map(slot) {
            found[index] = true;
        }
        if found.contains(&true) {
            for i in 0..16 {
                matched[i] |= found[i];
                missing[i] |= !found[i];
            }
        }
    }
    if !matched.contains(&true) {
        missing.fill(true);
    }
    (matched, missing)
}

const VRM_CORE_SLOTS: [&str; 16] = [
    "hips",
    "spine",
    "chest",
    "head",
    "leftUpperArm",
    "leftLowerArm",
    "leftHand",
    "rightUpperArm",
    "rightLowerArm",
    "rightHand",
    "leftUpperLeg",
    "leftLowerLeg",
    "leftFoot",
    "rightUpperLeg",
    "rightLowerLeg",
    "rightFoot",
];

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
    let has_vrm_humanoid = scene
        .vrm
        .as_ref()
        .and_then(|vrm| vrm.avatar.as_ref())
        .and_then(|avatar| avatar.humanoid.as_ref())
        .is_some();
    if scene.skins.is_empty() && unbound_skin_nodes == 0 && !has_vrm_humanoid {
        return None;
    }
    let joints: HashSet<_> = scene
        .skins
        .iter()
        .flat_map(|skin| skin.joints.iter().copied())
        .collect();
    let (matched, missing, detected_convention) = if has_vrm_humanoid && let Some(vrm) = &scene.vrm
    {
        let mut matched = [false; 16];
        let mut missing = [false; 16];
        for (i, vrm_name) in VRM_CORE_SLOTS.into_iter().enumerate() {
            if vrm.human_bone(vrm_name).is_some() {
                matched[i] = true;
            } else {
                missing[i] = true;
            }
        }
        (matched, missing, VrmHumanoid)
    } else {
        let (matched, missing) = summarize_skins(scene.skins.iter().map(|skin| {
            skin.joints
                .iter()
                .filter_map(|joint| scene[*joint].name.as_deref())
        }));
        let mut convention = 0;
        for joint in &joints {
            let Some(raw) = &scene[*joint].name else {
                continue;
            };
            let name = raw.to_ascii_lowercase();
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
        (
            matched,
            missing,
            [Unknown, TripoOrGeneric, UnityHumanoid, VrmHumanoid, Mixamo][convention],
        )
    };
    let mut matched_humanoid_bones = Vec::new();
    let mut missing_core_humanoid_bones = Vec::new();
    for (i, slot) in SLOTS.into_iter().enumerate() {
        if matched[i] {
            matched_humanoid_bones.push(slot.to_owned());
        }
        if missing[i] {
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
        detected_convention,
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

#[test]
fn unrelated_suffixes_do_not_match_head() {
    for name in ["Forehead", "Arrowhead", "mixamorig:Forehead"] {
        assert_eq!(slot(name), None);
    }
    for name in ["J_Bip_C_Head", "DEF_head", "mixamorig:Head"] {
        assert_eq!(slot(name), Some(3));
    }
}

#[test]
fn complementary_skins_remain_incomplete() {
    let (matched, missing) = summarize_skins(SLOTS.chunks(8).map(|names| names.iter().copied()));
    assert_eq!(matched, [true; 16]);
    assert_eq!(missing, [true; 16]);
    assert_eq!(
        summarize_skins(std::iter::once(SLOTS.into_iter())).1,
        [false; 16]
    );
}
