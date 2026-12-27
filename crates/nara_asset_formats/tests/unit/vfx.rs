use super::*;
fn fixture() -> VfxEffect3dDescriptor {
    let link = |n| Some(AssetProductRef::from_bytes([n; 32]).unwrap());
    VfxEffect3dDescriptor {
        semantic_digest: [1; 32],
        interface_digest: [2; 32],
        parameters: vec![VfxParameterDecl3d {
            name: "wind".into(),
            default: VfxParameterValue3d::Vec3 { value: Vec3::Y },
        }],
        emitters: vec![VfxEmitterDef3d {
            bursts: vec![VfxBurst3d { time: 1., count: 4 }],
            trail: Some(VfxTrail3d {
                max_trails: 2,
                samples_per_trail: 8,
                lifetime: 1.,
                width: 0.1,
            }),
            sub_emitters: vec![VfxSubEmitterRule3d {
                trigger: VfxSubEmitterTrigger3d::OnDeath,
                emitter: 0,
                spawn_count: 1,
                cooldown: 0.25,
            }],
            texture: link(1),
            mesh: link(2),
            shader: link(3),
            ..Default::default()
        }],
        ..Default::default()
    }
}
#[test]
fn round_trip_and_integrity() {
    let effect = VfxEffect3dAsset::new(fixture()).unwrap();
    let mut bytes = effect.encode_cooked().unwrap();
    assert_eq!(&bytes[..4], b"NVFX");
    assert_eq!(VfxEffect3dAsset::from_cooked(&bytes).unwrap(), effect);
    assert_eq!(
        effect.dependencies().map(|(_, k)| k).collect::<Vec<_>>(),
        [
            NpakEntryKind::Image,
            NpakEntryKind::Mesh,
            NpakEntryKind::Shader3d
        ]
    );
    for n in 0..bytes.len() {
        assert!(VfxEffect3dAsset::from_cooked(&bytes[..n]).is_err())
    }
    bytes[8] ^= 1;
    assert!(matches!(
        VfxEffect3dAsset::from_cooked(&bytes),
        Err(VfxEffect3dError::DigestMismatch)
    ));
    bytes[6] = 2;
    assert!(matches!(
        VfxEffect3dAsset::from_cooked(&bytes),
        Err(Invalid("ABI"))
    ));
    assert!(VfxEffect3dAsset::from_cooked(&vec![0; MAX_VFX_EFFECT_BYTES + 1]).is_err());
}
#[test]
fn rejects_invalid_numbers_and_budgets() {
    let mut d = fixture();
    d.emitters[0].wind[1] = f32::NAN;
    assert!(d.validate().is_err());
    let mut d = fixture();
    d.budgets.trail_samples = 15;
    assert!(d.validate().is_err());
    let b = VfxEffectBudgets3d::MAX;
    for bad in [
        VfxEffectBudgets3d {
            max_particles: 131073,
            ..b
        },
        VfxEffectBudgets3d {
            events_per_tick: 4097,
            ..b
        },
        VfxEffectBudgets3d {
            max_event_depth: 5,
            ..b
        },
        VfxEffectBudgets3d {
            max_sub_emitter_rules: 17,
            ..b
        },
        VfxEffectBudgets3d {
            trail_samples: 65537,
            ..b
        },
    ] {
        assert!(bad.validate().is_err())
    }
}

#[test]
fn rejects_malformed_payloads_even_with_valid_checksums() {
    let asset = VfxEffect3dAsset::new(fixture()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    let check = |mut body: Vec<u8>| {
        let hash = blake3::hash(&body);
        body.extend_from_slice(hash.as_bytes());
        assert!(VfxEffect3dAsset::from_cooked(&body).is_err())
    };
    let mut body = bytes[..bytes.len() - 32].to_vec();
    body.push(0);
    check(body);
    let mut body = bytes[..bytes.len() - 32].to_vec();
    body[8 + 64] = 255;
    check(body);
    let mut body = bytes[..bytes.len() - 32].to_vec();
    // Header + identities + policy + budgets + count + length-prefixed name + type.
    let offset = 8 + 64 + 1 + 20 + 4 + 2 + 4 + 1;
    body[offset..offset + 4].copy_from_slice(&f32::NAN.to_le_bytes());
    check(body);
}
#[test]
fn encode_budget_includes_all_tables_and_integrity_digest() {
    let mut d = VfxEffect3dDescriptor::default();
    let bursts = vec![VfxBurst3d { time: 0., count: 1 }; 4096];
    for i in 0..128 {
        d.emitters.push(VfxEmitterDef3d {
            name: i.to_string(),
            bursts: bursts.clone(),
            ..Default::default()
        });
    }
    assert!(matches!(
        VfxEffect3dAsset::new(d),
        Err(VfxEffect3dError::Wire(WireError::LimitExceeded { .. }))
    ));
}
