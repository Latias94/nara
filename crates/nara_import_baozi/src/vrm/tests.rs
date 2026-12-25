use baozi::scene::vrm::{
    VrmAimAxis, VrmExpressionOverride, VrmLookAtKind, VrmMaterialColorKind, VrmRollAxis,
    VrmSpecVersion,
};
use nara_asset::{AssetMeta, AssetSourcePath, ImportContext};

use crate::{
    MToonOutlineWidthMode, ModelImportWarning, PreflightDisposition, RigNamingConvention,
    VrmColliderShapeMetadata, VrmConstraintKindMetadata, import_with_report,
    preflight_model_source,
};

const TINY_PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";

fn glb(json: &[u8], buffer: Vec<u8>) -> Vec<u8> {
    let mut json = json.to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut glb = b"glTF".to_vec();
    glb.extend(2_u32.to_le_bytes());
    glb.extend(((28 + json.len() + buffer.len()) as u32).to_le_bytes());
    for (kind, chunk) in [(b"JSON", json), (b"BIN\0", buffer)] {
        glb.extend((chunk.len() as u32).to_le_bytes());
        glb.extend(kind);
        glb.extend(chunk);
    }
    glb
}

fn meta_with_settings(settings: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        r#"(id: "036d94a6-5967-11ed-aebe-0242ac120002", importer: "nara.baozi", settings: {settings})"#
    ))
    .unwrap()
}

fn triangle_morph_buffer() -> Vec<u8> {
    let mut bin = Vec::new();
    // POSITION: 3 vertices (36 B) facing +Z
    for v in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        bin.extend(v.into_iter().flat_map(f32::to_le_bytes));
    }
    // NORMAL: 3 vertices (36 B)
    for n in [[0.0_f32, 0.0, 1.0]; 3] {
        bin.extend(n.into_iter().flat_map(f32::to_le_bytes));
    }
    // TEXCOORD_0: 3 vertices (24 B)
    for uv in [[0.0_f32, 0.0], [1.0, 0.0], [0.0, 1.0]] {
        bin.extend(uv.into_iter().flat_map(f32::to_le_bytes));
    }
    // Morph target 0 POSITION delta: 3 vertices (36 B)
    for d in [[0.0_f32, 0.1, 0.0]; 3] {
        bin.extend(d.into_iter().flat_map(f32::to_le_bytes));
    }
    assert_eq!(bin.len(), 132);
    bin
}

fn vrm_10_glb() -> Vec<u8> {
    let json = format!(
        r#"{{
          "asset": {{"version": "2.0"}},
          "extensionsUsed": [
            "KHR_texture_transform",
            "VRMC_vrm",
            "VRMC_springBone",
            "VRMC_springBone_extended_collider",
            "VRMC_node_constraint",
            "VRMC_materials_mtoon"
          ],
          "scene": 0,
          "scenes": [{{"nodes": [0, 1]}}],
          "nodes": [
            {{"name": "AvatarMesh", "mesh": 0}},
            {{"name": "Hips", "children": [2, 8, 11], "translation": [0, 1, 0]}},
            {{"name": "Spine", "children": [3, 4, 6], "translation": [0, 0.2, 0]}},
            {{"name": "Head", "children": [14, 16, 17], "translation": [0, 0.3, 0]}},
            {{"name": "LeftUpperArm", "children": [5], "translation": [0.2, 0.2, 0]}},
            {{"name": "LeftLowerArm", "children": [18], "translation": [0.25, 0, 0]}},
            {{"name": "RightUpperArm", "children": [7], "translation": [-0.2, 0.2, 0]}},
            {{"name": "RightLowerArm", "children": [19], "translation": [-0.25, 0, 0]}},
            {{"name": "LeftUpperLeg", "children": [9], "translation": [0.1, -0.1, 0]}},
            {{"name": "LeftLowerLeg", "children": [10], "translation": [0, -0.4, 0]}},
            {{"name": "LeftFoot", "translation": [0, -0.4, 0]}},
            {{"name": "RightUpperLeg", "children": [12], "translation": [-0.1, -0.1, 0]}},
            {{"name": "RightLowerLeg", "children": [13], "translation": [0, -0.4, 0]}},
            {{"name": "RightFoot", "translation": [0, -0.4, 0]}},
            {{"name": "HairRoot", "children": [15], "translation": [0, 0.1, -0.1]}},
            {{"name": "HairTip", "translation": [0, -0.15, -0.05]}},
            {{
              "name": "RollTarget",
              "translation": [0.05, 0.05, 0],
              "extensions": {{
                "VRMC_node_constraint": {{
                  "specVersion": "1.0",
                  "constraint": {{"roll": {{"source": 3, "rollAxis": "Y", "weight": 0.5}}}}
                }}
              }}
            }},
            {{
              "name": "AimTarget",
              "translation": [-0.05, 0.05, 0],
              "extensions": {{
                "VRMC_node_constraint": {{
                  "specVersion": "1.0",
                  "constraint": {{"aim": {{"source": 14, "aimAxis": "PositiveZ", "weight": 0.75}}}}
                }}
              }}
            }},
            {{"name": "LeftHand", "translation": [0.25, 0, 0]}},
            {{
              "name": "RightHand",
              "translation": [-0.25, 0, 0],
              "extensions": {{
                "VRMC_node_constraint": {{
                  "specVersion": "1.0",
                  "constraint": {{"rotation": {{"source": 18, "weight": 0.25}}}}
                }}
              }}
            }}
          ],
          "buffers": [{{"byteLength": 132}}],
          "bufferViews": [
            {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": 36, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": 72, "byteLength": 24}},
            {{"buffer": 0, "byteOffset": 96, "byteLength": 36}}
          ],
          "accessors": [
            {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0,0], "max": [1,1,0]}},
            {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3"}},
            {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}},
            {{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0.1,0], "max": [0,0.1,0]}}
          ],
          "images": [{{"uri": "{TINY_PNG_DATA_URI}"}}],
          "textures": [{{"source": 0}}],
          "materials": [
            {{
              "name": "ToonBody",
              "alphaMode": "BLEND",
              "pbrMetallicRoughness": {{
                "baseColorFactor": [1, 1, 1, 1],
                "baseColorTexture": {{"index": 0}}
              }},
              "extensions": {{
                "VRMC_materials_mtoon": {{
                  "specVersion": "1.0",
                  "transparentWithZWrite": false,
                  "renderQueueOffsetNumber": -2,
                  "shadeColorFactor": [0.6, 0.4, 0.5],
                  "shadeMultiplyTexture": {{"index": 0, "texCoord": 0}},
                  "shadingShiftFactor": -0.15,
                  "shadingShiftTexture": {{
                    "index": 0,
                    "texCoord": 0,
                    "scale": 0.35,
                    "extensions": {{
                      "KHR_texture_transform": {{"offset": [0.1, 0.2], "scale": [2.0, 0.5]}}
                    }}
                  }},
                  "shadingToonyFactor": 0.85,
                  "giEqualizationFactor": 0.5,
                  "matcapFactor": [0.9, 0.8, 0.7],
                  "matcapTexture": {{"index": 0}},
                  "parametricRimColorFactor": [0.2, 0.4, 0.8],
                  "parametricRimFresnelPowerFactor": 4.0,
                  "parametricRimLiftFactor": 0.1,
                  "rimMultiplyTexture": {{"index": 0}},
                  "rimLightingMixFactor": 0.6,
                  "outlineWidthMode": "worldCoordinates",
                  "outlineWidthFactor": 0.005,
                  "outlineWidthMultiplyTexture": {{"index": 0}},
                  "outlineColorFactor": [0.1, 0.1, 0.2],
                  "outlineLightingMixFactor": 0.4,
                  "uvAnimationMaskTexture": {{"index": 0}},
                  "uvAnimationScrollXSpeedFactor": 0.25,
                  "uvAnimationScrollYSpeedFactor": -0.5,
                  "uvAnimationRotationSpeedFactor": 1.25
                }}
              }}
            }}
          ],
          "meshes": [
            {{
              "name": "Face",
              "weights": [0.0],
              "primitives": [
                {{
                  "attributes": {{"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}},
                  "targets": [{{"POSITION": 3}}],
                  "material": 0
                }}
              ]
            }}
          ],
          "extensions": {{
            "VRMC_vrm": {{
              "specVersion": "1.0",
              "meta": {{
                "name": "TestVrm1",
                "authors": ["Nara"],
                "licenseUrl": "https://vrm.dev/licenses/1.0/"
              }},
              "humanoid": {{
                "humanBones": {{
                  "hips": {{"node": 1}},
                  "spine": {{"node": 2}},
                  "head": {{"node": 3}},
                  "leftUpperArm": {{"node": 4}},
                  "leftLowerArm": {{"node": 5}},
                  "leftHand": {{"node": 18}},
                  "rightUpperArm": {{"node": 6}},
                  "rightLowerArm": {{"node": 7}},
                  "rightHand": {{"node": 19}},
                  "leftUpperLeg": {{"node": 8}},
                  "leftLowerLeg": {{"node": 9}},
                  "leftFoot": {{"node": 10}},
                  "rightUpperLeg": {{"node": 11}},
                  "rightLowerLeg": {{"node": 12}},
                  "rightFoot": {{"node": 13}}
                }}
              }},
              "lookAt": {{
                "offsetFromHeadBone": [0.0, 0.06, 0.05],
                "type": "bone",
                "rangeMapHorizontalInner": {{"inputMaxValue": 90.0, "outputScale": 10.0}},
                "rangeMapHorizontalOuter": {{"inputMaxValue": 90.0, "outputScale": 12.0}},
                "rangeMapVerticalDown": {{"inputMaxValue": 90.0, "outputScale": 8.0}},
                "rangeMapVerticalUp": {{"inputMaxValue": 90.0, "outputScale": 11.0}}
              }},
              "expressions": {{
                "preset": {{
                  "happy": {{
                    "isBinary": true,
                    "overrideBlink": "block",
                    "overrideLookAt": "blend",
                    "overrideMouth": "none",
                    "morphTargetBinds": [{{"node": 0, "index": 0, "weight": 0.9}}],
                    "materialColorBinds": [{{"material": 0, "type": "shadeColor", "targetValue": [0.5, 0.25, 0.25, 1.0]}}],
                    "textureTransformBinds": [{{"material": 0, "scale": [1.0, 0.5], "offset": [0.25, 0.1]}}]
                  }}
                }},
                "custom": {{
                  "wink": {{
                    "morphTargetBinds": [{{"node": 0, "index": 0, "weight": 0.5}}]
                  }}
                }}
              }}
            }},
            "VRMC_springBone": {{
              "specVersion": "1.0",
              "colliders": [
                {{
                  "node": 3,
                  "shape": {{"sphere": {{"offset": [0, 0, 0], "radius": 0.12}}}},
                  "extensions": {{
                    "VRMC_springBone_extended_collider": {{
                      "specVersion": "1.0",
                      "shape": {{"sphere": {{"offset": [0, 0.02, 0], "radius": 0.15, "inside": true}}}}
                    }}
                  }}
                }},
                {{
                  "node": 2,
                  "shape": {{"capsule": {{"offset": [0, 0, 0], "tail": [0, 0.2, 0], "radius": 0.1}}}},
                  "extensions": {{
                    "VRMC_springBone_extended_collider": {{
                      "specVersion": "1.0",
                      "shape": {{"capsule": {{"offset": [0, 0, 0], "tail": [0, 0.25, 0], "radius": 0.11, "inside": true}}}}
                    }}
                  }}
                }},
                {{
                  "node": 1,
                  "shape": {{"sphere": {{"offset": [0, 0, 0], "radius": 0.05}}}},
                  "extensions": {{
                    "VRMC_springBone_extended_collider": {{
                      "specVersion": "1.0",
                      "shape": {{"plane": {{"offset": [0, -0.5, 0], "normal": [0, 1, 0]}}}}
                    }}
                  }}
                }}
              ],
              "colliderGroups": [{{"name": "BodyBounds", "colliders": [0, 1, 2]}}],
              "springs": [
                {{
                  "name": "Hair",
                  "center": 1,
                  "colliderGroups": [0],
                  "joints": [
                    {{"node": 14, "hitRadius": 0.02, "stiffness": 1.2, "gravityPower": 0.3, "gravityDir": [0, -1, 0], "dragForce": 0.4}},
                    {{"node": 15}}
                  ]
                }}
              ]
            }}
          }}
        }}"#
    );
    glb(json.as_bytes(), triangle_morph_buffer())
}

fn vrm_0x_with_stiffness_typo_glb() -> Vec<u8> {
    // Uses "stiffness" instead of the VRM 0.x spec typo "stiffiness", which ImportMode::Strict
    // rejects and our `.vrm` Lenient fallback recovers while preserving ImportReport::diagnostics.
    let json = format!(
        r#"{{
          "asset": {{"version": "2.0"}},
          "extensionsUsed": ["VRM"],
          "scene": 0,
          "scenes": [{{"nodes": [0, 1]}}],
          "nodes": [
            {{"name": "BodyMesh", "mesh": 0}},
            {{"name": "J_Bip_C_Hips", "children": [2], "translation": [0, 1, 0]}},
            {{"name": "J_Bip_C_Spine", "children": [3], "translation": [0, 0.2, 0]}},
            {{"name": "J_Bip_C_Head", "children": [4], "translation": [0, 0.3, 0]}},
            {{"name": "HairStrand", "translation": [0, 0.1, 0.1]}}
          ],
          "buffers": [{{"byteLength": 132}}],
          "bufferViews": [
            {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": 36, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": 72, "byteLength": 24}}
          ],
          "accessors": [
            {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0,0], "max": [1,1,0]}},
            {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3"}},
            {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}}
          ],
          "images": [{{"uri": "{TINY_PNG_DATA_URI}"}}],
          "textures": [{{"source": 0}}],
          "materials": [
            {{
              "name": "LegacyMToon",
              "pbrMetallicRoughness": {{
                "baseColorFactor": [1, 1, 1, 1],
                "baseColorTexture": {{"index": 0}}
              }}
            }}
          ],
          "meshes": [
            {{
              "name": "Body",
              "primitives": [
                {{"attributes": {{"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}}, "material": 0}}
              ]
            }}
          ],
          "extensions": {{
            "VRM": {{
              "exporterVersion": "NaraTest",
              "specVersion": "0.0",
              "meta": {{"title": "LegacyAvatar", "author": "Nara"}},
              "humanoid": {{
                "humanBones": [
                  {{"bone": "hips", "node": 1, "useDefaultValues": true}},
                  {{"bone": "spine", "node": 2, "useDefaultValues": true}},
                  {{"bone": "head", "node": 3, "useDefaultValues": true}}
                ]
              }},
              "secondaryAnimation": {{
                "boneGroups": [
                  {{
                    "comment": "LegacyHair",
                    "stiffness": 1.25,
                    "gravityPower": 0.4,
                    "gravityDir": {{"x": 0.0, "y": -1.0, "z": 0.0}},
                    "dragForce": 1.5,
                    "hitRadius": 0.03,
                    "bones": [4],
                    "colliderGroups": []
                  }}
                ],
                "colliderGroups": []
              }},
              "materialProperties": [
                {{
                  "name": "LegacyMToon",
                  "shader": "VRM/MToon",
                  "renderQueue": 2000,
                  "floatProperties": {{
                    "_ShadeShift": -0.2,
                    "_ShadeToony": 0.9,
                    "_RimFresnelPower": 3.0,
                    "_RimLift": 0.05,
                    "_OutlineWidthMode": 1.0,
                    "_OutlineWidth": 0.5
                  }},
                  "vectorProperties": {{
                    "_ShadeColor": [0.5, 0.3, 0.4, 1.0],
                    "_RimColor": [0.2, 0.5, 0.9, 1.0],
                    "_OutlineColor": [0.1, 0.1, 0.1, 1.0]
                  }},
                  "textureProperties": {{
                    "_MainTex": 0,
                    "_ShadeTexture": 0,
                    "_SphereAdd": 0,
                    "_RimTexture": 0,
                    "_OutlineWidthTexture": 0,
                    "_UvAnimMaskTexture": 0
                  }},
                  "keywordMap": {{}},
                  "tagMap": {{"RenderType": "Opaque"}}
                }}
              ]
            }}
          }}
        }}"#
    );
    glb(json.as_bytes(), triangle_morph_buffer())
}

#[test]
fn vrm_10_extracts_unified_skeleton_extended_colliders_constraints_and_mtoon() {
    let bytes = vrm_10_glb();
    let path = AssetSourcePath::new("avatars/vrm10.vrm").unwrap();

    // Strict compatibility policy surfaces VRMC_materials_mtoon as DegradeExplicitly (not Blocked).
    let strict_meta = meta_with_settings("()");
    let strict_ctx = ImportContext::new(&strict_meta, "pc").with_source_path(&path);
    let preflight = preflight_model_source(&bytes, &strict_ctx).unwrap();
    assert!(
        preflight.findings.iter().any(|f| {
            f.subject == "VRMC_materials_mtoon"
                && f.disposition == PreflightDisposition::DegradeExplicitly
        }),
        "expected VRMC_materials_mtoon DegradeExplicitly finding: {preflight:?}"
    );
    assert!(import_with_report(&bytes, &strict_ctx).is_err());

    // Allowing explicit MToon degradation cooks valid PBR products while preserving typed MToon
    // factors/bindings and unified VRM 1.0 character metadata in SceneSpace::WGPU.
    let mtoon_meta = meta_with_settings(
        r#"(compatibility: AllowExplicitDegradation(extensions: ["VRMC_materials_mtoon"]))"#,
    );
    let mtoon_ctx = ImportContext::new(&mtoon_meta, "pc").with_source_path(&path);
    let report = import_with_report(&bytes, &mtoon_ctx).unwrap();

    assert!(
        !report
            .warnings
            .iter()
            .any(|w| matches!(w, ModelImportWarning::VrmLenientFallback { .. })),
        "valid VRM 1.0 must stay in Strict mode: {:?}",
        report.warnings
    );
    assert_eq!(report.preflight.applied_degradations.len(), 1);
    assert_eq!(
        report.preflight.applied_degradations[0].subject,
        "VRMC_materials_mtoon"
    );

    // Typed MToon material factors & all 6 MToon texture bindings preserved in WGPU UV space.
    assert_eq!(report.mtoon_materials.len(), 1);
    let mtoon = &report.mtoon_materials[0];
    assert_eq!(mtoon.name, "ToonBody");
    assert_eq!(mtoon.material_slot, "material:name:ToonBody");
    assert_eq!(mtoon.shade_color, [0.6, 0.4, 0.5]);
    assert!((mtoon.shading_shift - (-0.15)).abs() < 1e-6);
    assert!((mtoon.shading_toony - 0.85).abs() < 1e-6);
    assert_eq!(mtoon.matcap_color, [0.9, 0.8, 0.7]);
    assert_eq!(mtoon.rim_color, [0.2, 0.4, 0.8]);
    assert_eq!(
        mtoon.outline_width_mode,
        MToonOutlineWidthMode::WorldCoordinates
    );
    assert!((mtoon.outline_width - 0.005).abs() < 1e-6);
    assert!(!mtoon.transparent_with_z_write);
    assert_eq!(mtoon.render_queue_offset, -2);
    assert!((mtoon.uv_animation_scroll_x - 0.25).abs() < 1e-6);
    assert!((mtoon.uv_animation_scroll_y - (-0.5)).abs() < 1e-6);
    assert!((mtoon.uv_animation_rotation - 1.25).abs() < 1e-6);
    assert!(mtoon.shade_color_texture.is_some());
    let shift = mtoon.shading_shift_texture.as_ref().unwrap();
    assert!((shift.scale - 0.35).abs() < 1e-6);
    assert_eq!(shift.uv_set, 0);
    assert!((shift.uv_transform.scale.x - 2.0).abs() < 1e-6);
    assert!((shift.uv_transform.scale.y - 0.5).abs() < 1e-6);
    assert!(mtoon.matcap_texture.is_some());
    assert!(mtoon.rim_texture.is_some());
    assert!(mtoon.outline_width_texture.is_some());
    assert!(mtoon.uv_animation_mask_texture.is_some());

    // Unified parent < child character skeleton & all VRM 1.0 subsystems.
    let vrm = report
        .vrm
        .as_ref()
        .expect("expected VRM character metadata");
    assert_eq!(vrm.spec_version, VrmSpecVersion::V1);
    assert_eq!(vrm.skeleton.len(), 20);
    for (idx, bone) in vrm.skeleton.iter().enumerate() {
        assert_eq!(bone.bone_index as usize, idx);
        assert!(bone.parent_bone.is_none_or(|p| p < bone.bone_index));
    }
    assert_eq!(vrm.humanoid_bones.len(), 15);
    assert!(vrm.humanoid_bones.contains_key("hips"));
    assert!(vrm.humanoid_bones.contains_key("head"));
    assert_eq!(
        report.rig.as_ref().unwrap().detected_convention,
        RigNamingConvention::VrmHumanoid
    );

    let spring = vrm
        .spring_bone
        .as_ref()
        .expect("expected SpringBone metadata");
    assert_eq!(spring.colliders.len(), 3);
    assert!(matches!(
        spring.colliders[0].shape,
        VrmColliderShapeMetadata::Sphere { inside: true, .. }
    ));
    assert!(matches!(
        spring.colliders[0].extended_fallback,
        Some(VrmColliderShapeMetadata::Sphere { inside: false, .. })
    ));
    assert!(matches!(
        spring.colliders[1].shape,
        VrmColliderShapeMetadata::Capsule { inside: true, .. }
    ));
    assert!(matches!(
        spring.colliders[2].shape,
        VrmColliderShapeMetadata::Plane { .. }
    ));
    assert_eq!(spring.springs.len(), 1);
    assert_eq!(spring.springs[0].joints.len(), 2);
    assert!(spring.springs[0].center_bone.is_some());

    assert_eq!(vrm.node_constraints.len(), 3);
    assert!(
        vrm.node_constraints
            .iter()
            .any(|c| matches!(c.kind, VrmConstraintKindMetadata::Roll(VrmRollAxis::Y)))
    );
    assert!(vrm.node_constraints.iter().any(|c| matches!(
        c.kind,
        VrmConstraintKindMetadata::Aim(VrmAimAxis::PositiveZ | VrmAimAxis::NegativeZ)
    )));
    assert!(
        vrm.node_constraints
            .iter()
            .any(|c| matches!(c.kind, VrmConstraintKindMetadata::Rotation))
    );

    let look_at = vrm.look_at.as_ref().expect("expected LookAt metadata");
    assert_eq!(look_at.kind, Some(VrmLookAtKind::Bone));
    assert!(look_at.offset_from_head_bone.is_some());
    assert_eq!(
        look_at.range_map_horizontal_inner.unwrap().output_scale,
        Some(10.0)
    );

    let expressions = vrm
        .expressions
        .as_ref()
        .expect("expected Expressions metadata");
    let happy = &expressions.preset["happy"];
    assert!(happy.is_binary);
    assert_eq!(happy.override_blink, VrmExpressionOverride::Block);
    assert_eq!(happy.override_look_at, VrmExpressionOverride::Blend);
    assert_eq!(happy.morph_target_binds.len(), 1);
    assert_eq!(happy.material_color_binds.len(), 1);
    assert_eq!(
        happy.material_color_binds[0].kind,
        VrmMaterialColorKind::ShadeColor
    );
    assert_eq!(happy.texture_transform_binds.len(), 1);
    assert!(expressions.custom.contains_key("wink"));
}

#[test]
fn vrm_0x_stiffness_quirk_falls_back_to_lenient_and_normalizes_to_v1() {
    let bytes = vrm_0x_with_stiffness_typo_glb();
    let vrm_path = AssetSourcePath::new("avatars/legacy.vrm").unwrap();
    let glb_path = AssetSourcePath::new("avatars/legacy.glb").unwrap();
    let allow_mtoon = meta_with_settings(
        r#"(compatibility: AllowExplicitDegradation(extensions: ["VRMC_materials_mtoon"]))"#,
    );

    // Non-.vrm paths stay strictly validated.
    let glb_ctx = ImportContext::new(&allow_mtoon, "pc").with_source_path(&glb_path);
    assert!(
        import_with_report(&bytes, &glb_ctx).is_err(),
        "non-.vrm path must remain Strict"
    );

    // `.vrm` path recovers from the VRM 0.x `stiffness` typo in Lenient mode while preserving
    // both the fallback warning and Baozi's original ImportReport::diagnostics.
    let vrm_ctx = ImportContext::new(&allow_mtoon, "pc").with_source_path(&vrm_path);
    let report = import_with_report(&bytes, &vrm_ctx).unwrap();
    assert!(
        report.warnings.iter().any(|w| {
            matches!(w, ModelImportWarning::VrmLenientFallback { strict_error } if strict_error.contains("stiffness"))
        }),
        "expected VrmLenientFallback warning citing stiffness: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|w| {
            matches!(w, ModelImportWarning::Baozi(diag) if diag.message.contains("dragForce"))
        }),
        "expected preserved Baozi diagnostic from Lenient mode: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|w| {
            matches!(w, ModelImportWarning::PostProcess { pass, .. } if *pass == "normalize_vrm")
        }),
        "expected preserved NormalizeVrm postprocess diagnostics: {:?}",
        report.warnings
    );

    // NormalizeVrm upgraded VRM 0.x -> VRM 1.0 and synthesized a 7 cm `_vrm_tail` leaf node.
    let vrm = report
        .vrm
        .as_ref()
        .expect("expected normalized VRM metadata");
    assert_eq!(vrm.spec_version, VrmSpecVersion::V1);
    for (idx, bone) in vrm.skeleton.iter().enumerate() {
        assert_eq!(bone.bone_index as usize, idx);
        assert!(bone.parent_bone.is_none_or(|p| p < bone.bone_index));
    }
    let spring = vrm
        .spring_bone
        .as_ref()
        .expect("expected SpringBone metadata");
    assert_eq!(spring.springs.len(), 1);
    assert_eq!(
        spring.springs[0].joints.len(),
        2,
        "VRM 0.x single-bone chain must gain synthesized 7 cm _vrm_tail leaf"
    );
    let tail_bone = &vrm.skeleton[spring.springs[0].joints[1].bone as usize];
    assert!(
        tail_bone.name.contains("_vrm_tail"),
        "expected synthesized _vrm_tail leaf, got {:?}",
        tail_bone.name
    );

    // MToon factors from VRM 0.x materialProperties are extracted into typed MToonMaterialInfo.
    assert_eq!(report.mtoon_materials.len(), 1);
    let mtoon = &report.mtoon_materials[0];
    assert_eq!(mtoon.name, "LegacyMToon");
    assert_eq!(mtoon.shade_color, [0.5, 0.3, 0.4]);
    assert_eq!(
        mtoon.outline_width_mode,
        MToonOutlineWidthMode::WorldCoordinates
    );
    assert!(mtoon.shade_color_texture.is_some());
    assert!(mtoon.matcap_texture.is_some());
    assert!(mtoon.rim_texture.is_some());
    assert!(mtoon.outline_width_texture.is_some());
    assert!(mtoon.uv_animation_mask_texture.is_some());
}
