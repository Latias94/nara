use baozi::scene::vrm::{
    VrmAimAxis, VrmExpressionOverride, VrmLookAtKind, VrmMaterialColorKind, VrmPlane, VrmRollAxis,
    VrmSpecVersion,
};
use nara_animation::{HumanoidBone, NodeConstraintKind3d, SpringCollider3d};
use nara_asset::{
    AssetMeta, AssetSourcePath, ImportContext, NpakEntryKind,
    image::{ImageAsset, ImageColorSpace},
    model::{
        CharacterRigSpecVersion, ExpressionMaterialColorKind, ExpressionOverride, LookAtKind,
        MToonOutlineWidthMode as NaraMToonOutlineWidthMode, Material3dAsset, ModelAsset,
        NodeConstraintAimAxis, NodeConstraintKind, NodeConstraintRollAxis, ShadingModel3d,
        SpringColliderShape, TextureUvSet, decode_character_rig,
    },
};
use nara_core::{LinearRgb, Vec2, Vec3};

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

    // Native MToon 1.0 preflight is Ready (zero degradation required under default Strict policy).
    let strict_meta = meta_with_settings("()");
    let strict_ctx = ImportContext::new(&strict_meta, "pc").with_source_path(&path);
    let preflight = preflight_model_source(&bytes, &strict_ctx).unwrap();
    assert!(
        preflight.findings.iter().any(|f| {
            f.subject == "VRMC_materials_mtoon" && f.disposition == PreflightDisposition::Ready
        }),
        "expected VRMC_materials_mtoon Ready finding: {preflight:?}"
    );
    for role in [
        "ShadeColor sRGB",
        "ShadingShift linear",
        "Matcap sRGB",
        "Rim sRGB",
        "OutlineWidth linear",
        "UvAnimationMask linear",
    ] {
        assert!(
            preflight
                .findings
                .iter()
                .any(|f| f.disposition == PreflightDisposition::Ready && f.detail.contains(role)),
            "expected Ready texture finding for {role}: {preflight:?}"
        );
    }

    let report = import_with_report(&bytes, &strict_ctx).unwrap();

    assert!(
        !report
            .warnings
            .iter()
            .any(|w| matches!(w, ModelImportWarning::VrmLenientFallback { .. })),
        "valid VRM 1.0 must stay in Strict mode: {:?}",
        report.warnings
    );
    assert!(
        report.preflight.applied_degradations.is_empty(),
        "native MToon must require zero degradations: {:?}",
        report.preflight.applied_degradations
    );

    // Verify cooked NMAT v1 emits native ShadingModel3d::MToon with all 19 factors + 6 textures.
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let mat_ref = report.material_slots["material:name:ToonBody"];
    let mat_product = report.bundle.get(mat_ref).unwrap();
    assert_eq!(mat_product.kind, NpakEntryKind::Material3d);
    let mat_asset = Material3dAsset::from_cooked(&mat_product.bytes).unwrap();
    let desc = mat_asset.descriptor();
    assert_eq!(desc.shading_model, ShadingModel3d::MToon);
    let cooked_mtoon = desc
        .mtoon
        .as_deref()
        .expect("expected native MToonDescriptor in cooked NMAT v1");
    assert_eq!(cooked_mtoon.shade_color, LinearRgb::new(0.6, 0.4, 0.5));
    assert!((cooked_mtoon.shading_shift - (-0.15)).abs() < 1e-6);
    assert!((cooked_mtoon.shading_shift_scale - 0.35).abs() < 1e-6);
    assert!((cooked_mtoon.shading_toony - 0.85).abs() < 1e-6);
    assert!((cooked_mtoon.gi_equalization - 0.5).abs() < 1e-6);
    assert_eq!(cooked_mtoon.matcap_color, LinearRgb::new(0.9, 0.8, 0.7));
    assert_eq!(
        cooked_mtoon.parametric_rim_color,
        LinearRgb::new(0.2, 0.4, 0.8)
    );
    assert!((cooked_mtoon.parametric_rim_fresnel_power - 4.0).abs() < 1e-6);
    assert!((cooked_mtoon.parametric_rim_lift - 0.1).abs() < 1e-6);
    assert!((cooked_mtoon.rim_lighting_mix - 0.6).abs() < 1e-6);
    assert_eq!(
        cooked_mtoon.outline_width_mode,
        NaraMToonOutlineWidthMode::WorldCoordinates
    );
    assert!((cooked_mtoon.outline_width_factor - 0.005).abs() < 1e-6);
    assert_eq!(cooked_mtoon.outline_color, LinearRgb::new(0.1, 0.1, 0.2));
    assert!((cooked_mtoon.outline_lighting_mix - 0.4).abs() < 1e-6);
    assert!(!cooked_mtoon.transparent_with_z_write);
    assert_eq!(cooked_mtoon.render_queue_offset, -2);
    assert!((cooked_mtoon.uv_animation_scroll_x_speed - 0.25).abs() < 1e-6);
    assert!((cooked_mtoon.uv_animation_scroll_y_speed - (-0.5)).abs() < 1e-6);
    assert!((cooked_mtoon.uv_animation_rotation_speed - 1.25).abs() < 1e-6);

    for (binding, expected_space) in [
        (
            cooked_mtoon.shade_color_texture.as_ref().unwrap(),
            ImageColorSpace::Srgb,
        ),
        (
            cooked_mtoon.shading_shift_texture.as_ref().unwrap(),
            ImageColorSpace::Linear,
        ),
        (
            cooked_mtoon.matcap_texture.as_ref().unwrap(),
            ImageColorSpace::Srgb,
        ),
        (
            cooked_mtoon.rim_texture.as_ref().unwrap(),
            ImageColorSpace::Srgb,
        ),
        (
            cooked_mtoon.outline_width_texture.as_ref().unwrap(),
            ImageColorSpace::Linear,
        ),
        (
            cooked_mtoon.uv_animation_mask_texture.as_ref().unwrap(),
            ImageColorSpace::Linear,
        ),
    ] {
        let img_ref = binding.texture.product_ref().unwrap();
        assert!(mat_product.dependencies.contains(&img_ref));
        let img = ImageAsset::from_cooked(&report.bundle.get(img_ref).unwrap().bytes).unwrap();
        assert_eq!(img.color_space(), expected_space);
    }
    let shift_binding = cooked_mtoon.shading_shift_texture.as_ref().unwrap();
    assert_eq!(shift_binding.uv_set, TextureUvSet::Uv0);
    assert!(
        shift_binding
            .uv_transform
            .scale
            .abs_diff_eq(Vec2::new(2.0, 0.5), 1e-6)
    );

    // Typed MToon material factors & all 6 MToon texture bindings also preserved on report.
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

    // Verify cooked NCHR v1 CharacterRig product attached on ModelAsset (`HAS_CHARACTER_RIG`).
    let rig_ref = model
        .character_rig()
        .expect("expected ModelAsset::character_rig() to be populated");
    assert_eq!(report.character_rig, Some(rig_ref));
    assert!(report.bundle.primary().dependencies.contains(&rig_ref));
    let rig_product = report.bundle.get(rig_ref).unwrap();
    assert_eq!(rig_product.kind, NpakEntryKind::CharacterRig);
    assert!(rig_product.bytes.starts_with(b"NCHR"));
    let decoded_rig = decode_character_rig(&rig_product.bytes).unwrap();
    assert_eq!(decoded_rig.spec_version, CharacterRigSpecVersion::Vrm1);
    assert_eq!(decoded_rig.skeleton.len(), 20);
    for (idx, bone) in decoded_rig.skeleton.iter().enumerate() {
        assert_eq!(bone.bone_index as usize, idx);
        assert!(bone.parent_bone.is_none_or(|p| p < bone.bone_index));
    }
    assert_eq!(decoded_rig.humanoid_bones.len(), 15);
    let nchr_spring = decoded_rig
        .spring_bone
        .as_ref()
        .expect("expected NCHR SpringBone");
    assert_eq!(nchr_spring.colliders.len(), 3);
    assert!(matches!(
        nchr_spring.colliders[0].shape,
        SpringColliderShape::SphereInside { .. }
    ));
    assert!(matches!(
        nchr_spring.colliders[0].extended_fallback,
        Some(SpringColliderShape::Sphere { .. })
    ));
    assert!(matches!(
        nchr_spring.colliders[1].shape,
        SpringColliderShape::CapsuleInside { .. }
    ));
    assert!(matches!(
        nchr_spring.colliders[2].shape,
        SpringColliderShape::Plane { .. }
    ));
    assert_eq!(nchr_spring.springs.len(), 1);
    assert_eq!(nchr_spring.springs[0].joints.len(), 2);
    assert!(nchr_spring.springs[0].center_bone.is_some());
    assert_eq!(decoded_rig.node_constraints.len(), 3);
    assert!(
        decoded_rig
            .node_constraints
            .iter()
            .any(|c| matches!(c.kind, NodeConstraintKind::Roll(NodeConstraintRollAxis::Y)))
    );
    assert!(decoded_rig.node_constraints.iter().any(|c| matches!(
        c.kind,
        NodeConstraintKind::Aim(
            NodeConstraintAimAxis::PositiveZ | NodeConstraintAimAxis::NegativeZ
        )
    )));
    assert!(
        decoded_rig
            .node_constraints
            .iter()
            .any(|c| matches!(c.kind, NodeConstraintKind::Rotation))
    );
    let nchr_look_at = decoded_rig.look_at.as_ref().expect("expected NCHR LookAt");
    assert_eq!(nchr_look_at.kind, Some(LookAtKind::Bone));
    assert_eq!(
        nchr_look_at
            .range_map_horizontal_inner
            .unwrap()
            .output_scale,
        Some(10.0)
    );
    let nchr_exprs = decoded_rig
        .expressions
        .as_ref()
        .expect("expected NCHR Expressions");
    let nchr_happy = &nchr_exprs.preset["happy"];
    assert!(nchr_happy.is_binary);
    assert_eq!(nchr_happy.override_blink, ExpressionOverride::Block);
    assert_eq!(nchr_happy.override_look_at, ExpressionOverride::Blend);
    assert_eq!(
        nchr_happy.material_color_binds[0].kind,
        ExpressionMaterialColorKind::ShadeColor
    );
    assert!(nchr_exprs.custom.contains_key("wink"));

    // Unified parent < child character skeleton & all VRM 1.0 subsystems on report metadata.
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

fn assert_vrm_profile_fallback(original: &str, replacement: &str, field: &str) {
    let source = vrm_10_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&source).unwrap();
    let json = std::str::from_utf8(json).unwrap();
    let patched = json.replacen(original, replacement, 1);
    assert_ne!(patched, json);
    let bytes = glb(patched.as_bytes(), bin.unwrap().to_vec());
    let meta = meta_with_settings("()");
    let strict = AssetSourcePath::new("avatars/profile.glb").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&strict);
    assert!(import_with_report(&bytes, &ctx).is_err());
    let vrm = AssetSourcePath::new("avatars/profile.vrm").unwrap();
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&vrm);
    let report = import_with_report(&bytes, &ctx).unwrap();
    assert!(
        report.warnings.iter().any(|warning| matches!(warning,
            ModelImportWarning::VrmLenientFallback { strict_error } if strict_error.contains(field)
        )),
        "{field}: {:?}",
        report.warnings
    );
}

#[test]
fn vrm_10_requires_left_hand() {
    assert_vrm_profile_fallback(r#""leftHand": {"node": 18},"#, "", "leftHand");
}

#[test]
fn vrm_10_requires_license_url() {
    assert_vrm_profile_fallback(
        r#""licenseUrl": "https://vrm.dev/licenses/1.0/""#,
        r#""version": "1""#,
        "licenseUrl",
    );
}

#[test]
fn vrm_10_requires_nonempty_authors() {
    assert_vrm_profile_fallback(r#""authors": ["Nara"]"#, r#""authors": []"#, "authors");
}

#[test]
fn vrm_0x_stiffness_quirk_falls_back_to_lenient_and_normalizes_to_v1() {
    let bytes = vrm_0x_with_stiffness_typo_glb();
    let vrm_path = AssetSourcePath::new("avatars/legacy.vrm").unwrap();
    let glb_path = AssetSourcePath::new("avatars/legacy.glb").unwrap();
    let strict_meta = meta_with_settings("()");

    // Non-.vrm paths stay strictly validated.
    let glb_ctx = ImportContext::new(&strict_meta, "pc").with_source_path(&glb_path);
    assert!(
        import_with_report(&bytes, &glb_ctx).is_err(),
        "non-.vrm path must remain Strict"
    );

    // `.vrm` path recovers from the VRM 0.x `stiffness` typo in Lenient mode while preserving
    // both the fallback warning and Baozi's original ImportReport::diagnostics, and emits native
    // MToon NMAT v1 + NCHR v1 with synthesized `_vrm_tail` leaf.
    let vrm_ctx = ImportContext::new(&strict_meta, "pc").with_source_path(&vrm_path);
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

    // Verify native MToon NMAT v1 was emitted directly from normalized VRM 0.x.
    let mat_ref = report.material_slots["material:name:LegacyMToon"];
    let mat = Material3dAsset::from_cooked(&report.bundle.get(mat_ref).unwrap().bytes).unwrap();
    assert_eq!(mat.descriptor().shading_model, ShadingModel3d::MToon);
    assert!(mat.descriptor().mtoon.is_some());

    // Verify NCHR v1 CharacterRig product round-trips with synthesized `_vrm_tail` leaf.
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();
    let rig_ref = model
        .character_rig()
        .expect("expected NCHR v1 CharacterRig for normalized VRM 0.x");
    let decoded_rig = decode_character_rig(&report.bundle.get(rig_ref).unwrap().bytes).unwrap();
    assert_eq!(decoded_rig.spec_version, CharacterRigSpecVersion::Vrm1);
    let decoded_spring = decoded_rig.spring_bone.as_ref().unwrap();
    assert_eq!(decoded_spring.springs.len(), 1);
    assert_eq!(decoded_spring.springs[0].joints.len(), 2);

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

#[test]
fn baozi_031_vrm_plane_default_normal_is_plus_z_and_converts_to_wgpu_minus_z() {
    // baozi 0.3.1 fixed VrmPlane::default().normal from +Y to +Z per VRM 1.0 spec.
    assert_eq!(VrmPlane::default().normal, [0.0, 0.0, 1.0]);

    // Omit `normal` on the extended plane collider in VRM 1.0 JSON so baozi 0.3.1 applies +Z,
    // then ConvertSpace::wgpu() rotates +Z -> WGPU -Z ([0, 0, -1]).
    let original = vrm_10_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&original).unwrap();
    let patched_json = std::str::from_utf8(json).unwrap().replace(
        r#""plane": {"offset": [0, -0.5, 0], "normal": [0, 1, 0]}"#,
        r#""plane": {"offset": [0, -0.5, 0]}"#,
    );
    assert_ne!(patched_json, std::str::from_utf8(json).unwrap());
    let patched = glb(patched_json.as_bytes(), bin.unwrap().to_vec());

    let path = AssetSourcePath::new("avatars/default_plane.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = import_with_report(&patched, &ctx).unwrap();

    let rig_ref = report.character_rig.unwrap();
    let rig = decode_character_rig(&report.bundle.get(rig_ref).unwrap().bytes).unwrap();
    let plane_shape = rig.spring_bone.as_ref().unwrap().colliders[2].shape;
    let SpringColliderShape::Plane { offset, normal } = plane_shape else {
        panic!("expected Plane collider, got {plane_shape:?}");
    };
    assert!((Vec3::from_array(offset) - Vec3::new(0.0, -0.5, 0.0)).length() < 1e-6);
    assert!(
        (Vec3::from_array(normal) - Vec3::new(0.0, 0.0, -1.0)).length() < 1e-6,
        "expected default VRM plane normal +Z rotated into WGPU -Z, got {normal:?}"
    );
}

#[test]
fn afterpose_baozi_extraction_matches_nara_animation_humanoid_spring_and_constraint_contracts() {
    // 1. All 55 VRM 1.0 standard humanoid bones map 1:1 across afterpose-baozi and nara_animation
    //    (including VRM 1.0 ThumbMetacarpal/Proximal/Distal <-> afterpose ThumbProximal/Intermediate/Distal).
    let mut mapped_nara_bones = std::collections::HashSet::new();
    for &vrm_name in baozi::scene::vrm::VrmHumanoid::STANDARD_V1_BONES {
        let ap_bone = afterpose_baozi::vrm_bone_name_to_humanoid(vrm_name)
            .unwrap_or_else(|| panic!("afterpose-baozi missing VRM 1.0 bone {vrm_name:?}"));
        let nara_bone = HumanoidBone::from_afterpose(ap_bone);
        assert_eq!(nara_bone.to_afterpose(), Some(ap_bone));
        assert!(
            mapped_nara_bones.insert(nara_bone),
            "duplicate HumanoidBone mapping for {vrm_name:?}"
        );
    }
    assert_eq!(mapped_nara_bones.len(), 55);
    assert_eq!(HumanoidBone::Root.to_afterpose(), None);

    // 2. Verify afterpose-baozi extraction on our prepared WGPU VRM 1.0 scene matches both
    //    decoded NCHR v1 indices and nara_animation's SpringCollider3d / NodeConstraintKind3d contracts.
    let bytes = vrm_10_glb();
    let imported = baozi::Importer::default()
        .read_bytes("avatars/vrm10.vrm", &bytes)
        .unwrap();
    let prepared = crate::geometry::prepare(imported.scene, "gltf", &mut Vec::new()).unwrap();
    let extracted =
        afterpose_baozi::extract_asset(&prepared.scene, &afterpose_baozi::ExtractConfig::default())
            .unwrap();
    assert_eq!(
        extracted.skeleton.skeleton.coord_system(),
        afterpose::CoordSystem::RH_Y_UP
    );

    let path = AssetSourcePath::new("avatars/vrm10.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = import_with_report(&bytes, &ctx).unwrap();
    let nchr = decode_character_rig(
        &report
            .bundle
            .get(report.character_rig.unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();

    // Humanoid BoneIds match 1:1 between afterpose-baozi and NCHR v1.
    for (name, &bone_idx) in &nchr.humanoid_bones {
        let ap_bone = afterpose_baozi::vrm_bone_name_to_humanoid(name).unwrap();
        assert_eq!(
            extracted.humanoid.get(ap_bone),
            Some(afterpose::BoneId(bone_idx))
        );
    }

    // SpringBone colliders (SphereInside, CapsuleInside, Plane) match nara_animation::SpringCollider3d.
    let spring_rig = extracted
        .spring_rig
        .as_ref()
        .expect("expected afterpose SpringRigConfig");
    let nchr_colliders = &nchr.spring_bone.as_ref().unwrap().colliders;
    assert_eq!(spring_rig.colliders().len(), nchr_colliders.len());
    for (ap_col, nchr_col) in spring_rig.colliders().iter().zip(nchr_colliders) {
        assert_eq!(ap_col.bone, afterpose::BoneId(nchr_col.bone));
        let nara_col = match nchr_col.shape {
            SpringColliderShape::Sphere { offset, radius } => SpringCollider3d::Sphere {
                offset: Vec3::from_array(offset),
                radius,
            },
            SpringColliderShape::SphereInside { offset, radius } => {
                SpringCollider3d::InsideSphere {
                    offset: Vec3::from_array(offset),
                    radius,
                }
            }
            SpringColliderShape::Capsule {
                offset,
                tail,
                radius,
            } => SpringCollider3d::Capsule {
                start: Vec3::from_array(offset),
                end: Vec3::from_array(tail),
                radius,
            },
            SpringColliderShape::CapsuleInside {
                offset,
                tail,
                radius,
            } => SpringCollider3d::InsideCapsule {
                start: Vec3::from_array(offset),
                end: Vec3::from_array(tail),
                radius,
            },
            SpringColliderShape::Plane { offset, normal } => SpringCollider3d::Plane {
                offset: Vec3::from_array(offset),
                normal: Vec3::from_array(normal),
            },
        };
        assert_eq!(ap_col.shape, nara_col.to_afterpose_shape());
    }

    // NodeConstraints (Roll, Aim, Rotation) match nara_animation::NodeConstraintKind3d and build a valid plan.
    assert!(extracted.node_constraint_plan.is_some());
    assert_eq!(
        extracted.node_constraints.len(),
        nchr.node_constraints.len()
    );
    for (ap_c, nchr_c) in extracted
        .node_constraints
        .iter()
        .zip(&nchr.node_constraints)
    {
        assert_eq!(ap_c.destination, afterpose::BoneId(nchr_c.bone));
        assert_eq!(ap_c.source, afterpose::BoneId(nchr_c.source_bone));
        assert!((ap_c.weight - nchr_c.weight).abs() < 1e-6);
        let nara_kind = match nchr_c.kind {
            NodeConstraintKind::Roll(NodeConstraintRollAxis::X) => {
                NodeConstraintKind3d::Roll { axis: Vec3::X }
            }
            NodeConstraintKind::Roll(NodeConstraintRollAxis::Y) => {
                NodeConstraintKind3d::Roll { axis: Vec3::Y }
            }
            NodeConstraintKind::Roll(NodeConstraintRollAxis::Z) => {
                NodeConstraintKind3d::Roll { axis: Vec3::Z }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::PositiveX) => {
                NodeConstraintKind3d::Aim { axis: Vec3::X }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::NegativeX) => {
                NodeConstraintKind3d::Aim { axis: Vec3::NEG_X }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::PositiveY) => {
                NodeConstraintKind3d::Aim { axis: Vec3::Y }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::NegativeY) => {
                NodeConstraintKind3d::Aim { axis: Vec3::NEG_Y }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::PositiveZ) => {
                NodeConstraintKind3d::Aim { axis: Vec3::Z }
            }
            NodeConstraintKind::Aim(NodeConstraintAimAxis::NegativeZ) => {
                NodeConstraintKind3d::Aim { axis: Vec3::NEG_Z }
            }
            NodeConstraintKind::Rotation => NodeConstraintKind3d::Rotation,
        };
        assert_eq!(ap_c.kind, nara_kind.to_afterpose());
    }
}

#[test]
fn animated_vrm_10_emits_native_mtoon_nchr_and_wgpu_pclip_together() {
    use nara_animation::SkeletalClipAsset;
    use nara_asset::model::ModelClipKind;

    // Extend the full VRM 1.0 character GLB with an animation moving Hips along glTF +Z
    // (`[0, 1, 0] -> [0, 1, 1.5]` -> WGPU `[0, 1, -1.5]`), exercising all three Wave 104-D
    // deliverables (native MToon NMAT + NCHR v1 + PCLIP with humanoid/springBone precision rules)
    // in a single import.
    let base = vrm_10_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&base).unwrap();
    let mut bin = bin.unwrap().to_vec();
    let times_offset = bin.len();
    for t in [0.0_f32, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    let trans_offset = bin.len();
    for p in [[0.0_f32, 1.0, 0.0], [0.0, 1.0, 1.5]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    let total_len = bin.len();
    let patched_json = std::str::from_utf8(json)
        .unwrap()
        .replace(
            r#""buffers": [{"byteLength": 132}]"#,
            &format!(r#""buffers": [{{"byteLength": {total_len}}}]"#),
        )
        .replace(
            r#"{"buffer": 0, "byteOffset": 96, "byteLength": 36}"#,
            &format!(
                r#"{{"buffer": 0, "byteOffset": 96, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": {times_offset}, "byteLength": 8}},
            {{"buffer": 0, "byteOffset": {trans_offset}, "byteLength": 24}}"#
            ),
        )
        .replace(
            r#"{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0.1,0], "max": [0,0.1,0]}"#,
            r#"{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0.1,0], "max": [0,0.1,0]},
            {"bufferView": 4, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0], "max": [1]},
            {"bufferView": 5, "componentType": 5126, "count": 2, "type": "VEC3"}"#,
        )
        .replace(
            r#""meshes": ["#,
            r#""animations": [{"name": "StepForward", "samplers": [{"input": 4, "output": 5}], "channels": [{"sampler": 0, "target": {"node": 1, "path": "translation"}}]}], "meshes": ["#,
        );
    let bytes = glb(patched_json.as_bytes(), bin);

    let path = AssetSourcePath::new("avatars/animated_vrm10.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);
    let report = import_with_report(&bytes, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&report.bundle.primary().bytes).unwrap();

    // 1. Native MToon NMAT v1
    let mat_ref = report.material_slots["material:name:ToonBody"];
    let mat = Material3dAsset::from_cooked(&report.bundle.get(mat_ref).unwrap().bytes).unwrap();
    assert_eq!(mat.descriptor().shading_model, ShadingModel3d::MToon);

    // 2. NCHR v1 CharacterRig (`HAS_CHARACTER_RIG`)
    let rig_ref = model.character_rig().unwrap();
    let rig = decode_character_rig(&report.bundle.get(rig_ref).unwrap().bytes).unwrap();
    let hips_bone = rig.humanoid_bones["hips"] as usize;

    // 3. PCLIP SkeletalClip (`HAS_TYPED_CLIPS`) in WGPU `-Z` space
    assert_eq!(model.typed_clips().len(), 1);
    assert_eq!(model.typed_clips()[0].kind, ModelClipKind::SkeletalClip);
    let pclip_ref = model.typed_clips()[0].product;
    let pclip =
        SkeletalClipAsset::from_bytes(report.bundle.get(pclip_ref).unwrap().bytes.clone()).unwrap();
    assert_eq!(pclip.joint_count(), rig.skeleton.len());
    let sampled_hips = pclip
        .view()
        .sample_joint(
            pclip.sample_time(1.0).unwrap(),
            hips_bone,
            Some(prepose::Transform::new(
                Vec3::new(0.0, 1.0, 0.0),
                nara_core::Quat::IDENTITY,
                Vec3::ONE,
            )),
        )
        .unwrap();
    assert!(
        (sampled_hips.translation - Vec3::new(0.0, 1.0, -1.5)).length() < 1e-2,
        "expected VRM Hips at WGPU (0, 1, -1.5), got {:?}",
        sampled_hips.translation
    );
}

#[test]
fn strict_vrm_spring_bone_helper_node_and_center_eq_first_joint_emit_nchr_with_warning() {
    let base = vrm_10_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&base).unwrap();
    let json_str = std::str::from_utf8(json).unwrap();
    let bin = bin.unwrap();
    let path = AssetSourcePath::new("avatars/nonstandard_spring.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    // Counterexample (i): SpringBone chain skips an intermediate helper node (`HairHelper`)
    // between `HairRoot` (node 14) and `HairTip` (node 15).
    let helper_json = json_str
        .replace(
            r#"{"name": "HairRoot", "children": [15], "translation": [0, 0.1, -0.1]},"#,
            r#"{"name": "HairRoot", "children": [20], "translation": [0, 0.1, -0.1]},"#,
        )
        .replace(
            r#""constraint": {"rotation": {"source": 18, "weight": 0.25}}
                }
              }
            }
          ],"#,
            r#""constraint": {"rotation": {"source": 18, "weight": 0.25}}
                }
              }
            },
            {"name": "HairHelper", "children": [15], "translation": [0, -0.05, 0]}
          ],"#,
        );
    assert_ne!(helper_json, json_str);
    let helper_glb = glb(helper_json.as_bytes(), bin.to_vec());
    let helper_report = import_with_report(&helper_glb, &ctx).unwrap();
    assert!(
        helper_report.warnings.iter().any(|w| matches!(
            w,
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_spring_diagnostic",
                ..
            }
        )),
        "expected SpringBone CharacterRigDiagnostic warning for helper node: {:?}",
        helper_report.warnings
    );
    let helper_rig = decode_character_rig(
        &helper_report
            .bundle
            .get(helper_report.character_rig.unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();
    assert_eq!(helper_rig.spring_bone.as_ref().unwrap().springs.len(), 1);
    assert_eq!(
        helper_rig.spring_bone.as_ref().unwrap().springs[0]
            .joints
            .len(),
        2
    );

    // Counterexample (ii): SpringBone chain sets `center == first_joint` (`"center": 14`).
    let center_json = json_str.replace(r#""center": 1,"#, r#""center": 14,"#);
    assert_ne!(center_json, json_str);
    let center_glb = glb(center_json.as_bytes(), bin.to_vec());
    let center_report = import_with_report(&center_glb, &ctx).unwrap();
    assert!(
        center_report.warnings.iter().any(|w| matches!(
            w,
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_spring_diagnostic",
                ..
            }
        )),
        "expected SpringBone CharacterRigDiagnostic warning for center == first_joint: {:?}",
        center_report.warnings
    );
    let center_rig = decode_character_rig(
        &center_report
            .bundle
            .get(center_report.character_rig.unwrap())
            .unwrap()
            .bytes,
    )
    .unwrap();
    let chain = &center_rig.spring_bone.as_ref().unwrap().springs[0];
    assert_eq!(chain.center_bone, Some(chain.joints[0].bone));
}

#[test]
fn matcap_texcoord_ge_2_normalizes_to_uv0_on_uv0_only_mesh() {
    let base = vrm_10_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&base).unwrap();
    let patched_json = std::str::from_utf8(json).unwrap().replace(
        r#""matcapTexture": {"index": 0},"#,
        r#""matcapTexture": {"index": 0, "texCoord": 2},"#,
    );
    assert_ne!(patched_json, std::str::from_utf8(json).unwrap());
    let bytes = glb(patched_json.as_bytes(), bin.unwrap().to_vec());

    let path = AssetSourcePath::new("avatars/matcap_tc2.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let preflight = preflight_model_source(&bytes, &ctx).unwrap();
    assert!(
        preflight.findings.iter().all(|f| matches!(
            f.disposition,
            PreflightDisposition::Ready | PreflightDisposition::Warning
        )),
        "MatCap texCoord >= 2 must not block preflight: {preflight:?}"
    );
    assert!(
        !preflight
            .findings
            .iter()
            .any(|f| f.subject == "Matcap" && f.disposition == PreflightDisposition::Warning),
        "MatCap must not warn about missing UV set 2: {preflight:?}"
    );

    let report = import_with_report(&bytes, &ctx).unwrap();
    let mat_ref = report.material_slots["material:name:ToonBody"];
    let mat = Material3dAsset::from_cooked(&report.bundle.get(mat_ref).unwrap().bytes).unwrap();
    let matcap = mat
        .descriptor()
        .mtoon
        .as_deref()
        .unwrap()
        .matcap_texture
        .as_ref()
        .unwrap();
    assert_eq!(matcap.uv_set, TextureUvSet::Uv0);
}

#[test]
fn lenient_vrm_handles_slight_matrix_shear_with_warning_and_rejects_excessive_shear() {
    // Helper: inject a sheared node matrix onto `Hips` (and optionally a translation animation)
    // in the VRM 1.0 GLB. Under `.vrm`, `baozi` Strict rejects matrix shear -> triggers Lenient
    // fallback -> both `afterpose-baozi` and `prepose-baozi` apply `Lossy(1e-3)`.
    let build_sheared_vrm = |shear: f32, animated: bool| -> Vec<u8> {
        let base = vrm_10_glb();
        let (json, bin) = crate::gltf_diagnostics::gltf_parts(&base).unwrap();
        let mut bin = bin.unwrap().to_vec();
        let mut json_str = std::str::from_utf8(json).unwrap().replace(
            r#"{"name": "Hips", "children": [2, 8, 11], "translation": [0, 1, 0]}"#,
            &format!(
                r#"{{"name": "Hips", "children": [2, 8, 11], "matrix": [1, 0, 0, 0, {shear}, 1, 0, 0, 0, 0, 1, 0, 0, 1, 0, 1]}}"#
            ),
        );
        if animated {
            let times_offset = bin.len();
            for t in [0.0_f32, 1.0] {
                bin.extend(t.to_le_bytes());
            }
            let trans_offset = bin.len();
            for p in [[0.0_f32, 0.2, 0.0], [0.0, 0.4, 0.0]] {
                bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
            }
            let total_len = bin.len();
            json_str = json_str
                .replace(
                    r#""buffers": [{"byteLength": 132}]"#,
                    &format!(r#""buffers": [{{"byteLength": {total_len}}}]"#),
                )
                .replace(
                    r#"{"buffer": 0, "byteOffset": 96, "byteLength": 36}"#,
                    &format!(
                        r#"{{"buffer": 0, "byteOffset": 96, "byteLength": 36}},
            {{"buffer": 0, "byteOffset": {times_offset}, "byteLength": 8}},
            {{"buffer": 0, "byteOffset": {trans_offset}, "byteLength": 24}}"#
                    ),
                )
                .replace(
                    r#"{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0.1,0], "max": [0,0.1,0]}"#,
                    r#"{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0.1,0], "max": [0,0.1,0]},
            {"bufferView": 4, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0], "max": [1]},
            {"bufferView": 5, "componentType": 5126, "count": 2, "type": "VEC3"}"#,
                )
                .replace(
                    r#""meshes": ["#,
                    r#""animations": [{"name": "Bob", "samplers": [{"input": 4, "output": 5}], "channels": [{"sampler": 0, "target": {"node": 2, "path": "translation"}}]}], "meshes": ["#,
                );
        }
        glb(json_str.as_bytes(), bin)
    };

    let path = AssetSourcePath::new("avatars/sheared.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    // 1. Slight shear (1e-4, within both Nara's 1e-4 TRS tolerance and Lossy 1e-3 budget):
    //    succeeds for both static and animated imports + cook_pose_database with lossy warnings.
    let static_slight = build_sheared_vrm(1e-4, false);
    let static_report = import_with_report(&static_slight, &ctx).unwrap();
    assert!(
        static_report
            .warnings
            .iter()
            .any(|w| matches!(w, ModelImportWarning::VrmLenientFallback { .. })),
        "slight shear must enter VRM lenient fallback: {:?}",
        static_report.warnings
    );
    assert!(
        static_report.warnings.iter().any(|w| matches!(
            w,
            ModelImportWarning::CharacterRigDiagnostic {
                code: "nara.model.character_rig_lossy_transform",
                ..
            }
        )),
        "expected character_rig_lossy_transform warning: {:?}",
        static_report.warnings
    );

    let anim_slight = build_sheared_vrm(1e-4, true);
    let anim_report = import_with_report(&anim_slight, &ctx).unwrap();
    assert!(
        anim_report.warnings.iter().any(|w| matches!(
            w,
            ModelImportWarning::AnimationDiagnostic {
                code: "nara.model.skeletal_lossy_transform",
                ..
            }
        )),
        "expected skeletal_lossy_transform warning on animated lenient VRM: {:?}",
        anim_report.warnings
    );
    let pdb = crate::cook_pose_database(&anim_slight, &ctx, None).unwrap();
    assert!(
        pdb.warnings.iter().any(|w| matches!(
            w,
            ModelImportWarning::AnimationDiagnostic {
                code: "nara.model.skeletal_lossy_transform",
                ..
            }
        )),
        "expected skeletal_lossy_transform warning from cook_pose_database: {:?}",
        pdb.warnings
    );

    // 2. Excessive shear (5e-3 > 1e-3): fails cleanly for static, animated, and cook_pose_database.
    let static_heavy = build_sheared_vrm(5e-3, false);
    assert!(
        import_with_report(&static_heavy, &ctx).is_err(),
        "excessive matrix shear (> 1e-3) must fail cleanly"
    );
    let anim_heavy = build_sheared_vrm(5e-3, true);
    assert!(
        import_with_report(&anim_heavy, &ctx).is_err(),
        "animated excessive matrix shear (> 1e-3) must fail cleanly"
    );
    assert!(
        crate::cook_pose_database(&anim_heavy, &ctx, None).is_err(),
        "cook_pose_database must reject excessive matrix shear (> 1e-3)"
    );
}

#[test]
fn cook_pose_database_preserves_baozi_diagnostics_matching_import_with_report() {
    // Extend our VRM 0.x fixture (which emits VrmLenientFallback + Baozi dragForce diagnostic +
    // NormalizeVrm postprocess diagnostics) with a simple animation clip so cook_pose_database runs.
    let base = vrm_0x_with_stiffness_typo_glb();
    let (json, bin) = crate::gltf_diagnostics::gltf_parts(&base).unwrap();
    let mut bin = bin.unwrap().to_vec();
    let times_offset = bin.len();
    for t in [0.0_f32, 1.0] {
        bin.extend(t.to_le_bytes());
    }
    let trans_offset = bin.len();
    for p in [[0.0_f32, 1.0, 0.0], [0.0, 1.2, 0.0]] {
        bin.extend(p.into_iter().flat_map(f32::to_le_bytes));
    }
    let total_len = bin.len();
    let patched_json = std::str::from_utf8(json)
        .unwrap()
        .replace(
            r#""buffers": [{"byteLength": 132}]"#,
            &format!(r#""buffers": [{{"byteLength": {total_len}}}]"#),
        )
        .replace(
            r#"{"buffer": 0, "byteOffset": 72, "byteLength": 24}"#,
            &format!(
                r#"{{"buffer": 0, "byteOffset": 72, "byteLength": 24}},
            {{"buffer": 0, "byteOffset": {times_offset}, "byteLength": 8}},
            {{"buffer": 0, "byteOffset": {trans_offset}, "byteLength": 24}}"#
            ),
        )
        .replace(
            r#"{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}"#,
            r#"{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"},
            {"bufferView": 3, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0], "max": [1]},
            {"bufferView": 4, "componentType": 5126, "count": 2, "type": "VEC3"}"#,
        )
        .replace(
            r#""meshes": ["#,
            r#""animations": [{"name": "Idle", "samplers": [{"input": 3, "output": 4}], "channels": [{"sampler": 0, "target": {"node": 1, "path": "translation"}}]}], "meshes": ["#,
        );
    let bytes = glb(patched_json.as_bytes(), bin);

    let path = AssetSourcePath::new("avatars/legacy_anim.vrm").unwrap();
    let meta = meta_with_settings("()");
    let ctx = ImportContext::new(&meta, "pc").with_source_path(&path);

    let import_report = import_with_report(&bytes, &ctx).unwrap();
    let pdb = crate::cook_pose_database(&bytes, &ctx, None).unwrap();

    let baozi_diags = |warnings: &[ModelImportWarning]| -> Vec<_> {
        warnings
            .iter()
            .filter(|w| {
                matches!(
                    w,
                    ModelImportWarning::VrmLenientFallback { .. } | ModelImportWarning::Baozi(_)
                )
            })
            .cloned()
            .collect()
    };
    let expected = baozi_diags(&import_report.warnings);
    let actual = baozi_diags(&pdb.warnings);
    assert!(
        !expected.is_empty(),
        "expected non-empty Baozi diagnostics on VRM 0.x fixture"
    );
    assert!(
        actual.iter().any(|w| matches!(
            w,
            ModelImportWarning::Baozi(diag) if diag.message.contains("dragForce")
        )),
        "cook_pose_database must preserve Baozi dragForce diagnostic: {actual:?}"
    );
    assert_eq!(actual, expected);
}
