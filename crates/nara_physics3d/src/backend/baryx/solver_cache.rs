use super::*;

#[inline]
pub(super) fn canonical_shape_pair(a: ShapeId, b: ShapeId) -> (ShapeId, ShapeId) {
    if a.raw() <= b.raw() { (a, b) } else { (b, a) }
}

pub(super) struct NativeJointCache {
    pub(super) linear: [f32; 3],
    pub(super) angular: [f32; 3],
    pub(super) rows: [f32; 7],
    pub(super) phase: f32,
    pub(super) last_h: f32,
}

pub(super) struct NativeWarm {
    pub(super) normal: [f32; 3],
    pub(super) slide: [f32; 3],
    pub(super) roll: [f32; 3],
    pub(super) spin: f32,
    pub(super) count: usize,
    pub(super) anchors: [[[f32; 3]; 2]; 4],
    pub(super) ids: [u32; 4],
    pub(super) lambda: [f32; 4],
    pub(super) last_h: f32,
}

pub(super) struct NativeContactPair {
    pub(super) shapes: [ShapeId; 2],
    pub(super) touching: bool,
    pub(super) is_sensor: bool,
    pub(super) warms: Vec<NativeWarm>,
}

#[derive(Default)]
pub(super) struct NativeSolverCaches {
    pub(super) body_sleep: HashMap<BodyId, f32>,
    pub(super) sleep_drift: HashMap<BodyId, [f32; 9]>,
    pub(super) joint_caches: HashMap<JointId, NativeJointCache>,
    pub(super) contact_warms: Vec<NativeContactPair>,
}

fn read_flag(r: &mut BinaryReader<'_>) -> Option<bool> {
    match r.u8().ok()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}
fn read_len(r: &mut BinaryReader<'_>) -> Option<usize> {
    usize::try_from(r.u64().ok()?).ok()
}
fn skip_records(r: &mut BinaryReader<'_>, stride: usize) -> Option<usize> {
    let n = read_len(r)?;
    r.bytes(n.checked_mul(stride)?).ok()?;
    Some(n)
}
fn skip_pool(r: &mut BinaryReader<'_>) -> Option<usize> {
    r.u64().ok()?;
    skip_records(r, 4)
}
pub(super) fn stat_pools(r: &mut BinaryReader<'_>) -> Option<[usize; 4]> {
    r.bytes(20).ok()?; // tick and gravity
    skip_records(r, 1)?; // solver configuration
    r.u32().ok()?;
    Some([skip_pool(r)?, skip_pool(r)?, skip_pool(r)?, skip_pool(r)?])
}
pub(super) fn stat_reader(bytes: &[u8]) -> Option<(BinaryReader<'_>, BinaryReader<'_>)> {
    let frame = decode_frame(
        bytes,
        WorldKind::World3d,
        BinaryLimits {
            max_total_bytes: bytes.len(),
            ..Default::default()
        },
    )
    .ok()?;
    let mut r = BinaryReader::new(frame.payload);
    let mut stat = None;
    let mut drift = BinaryReader::new(&[]);
    for tag in [
        b"META", b"STAT", b"SHAP", b"OUTP", b"SOL3", b"SLP3", b"MATL",
    ] {
        let optional = matches!(tag, b"SOL3" | b"SLP3" | b"MATL");
        if optional && !frame.payload[r.position()..].starts_with(tag) {
            continue;
        }
        if r.bytes(4).ok()? != tag || r.u16().ok()? != 1 || r.u16().ok()? != 0 {
            return None;
        }
        let len = read_len(&mut r)?;
        let section = r.bytes(len).ok()?;
        if optional && section.is_empty() {
            return None;
        }
        if tag == b"STAT" {
            stat = Some(BinaryReader::new(section));
        } else if tag == b"SLP3" {
            drift = BinaryReader::new(section);
        }
    }
    if r.remaining() != 0 {
        return None;
    }
    Some((stat?, drift))
}
pub(super) fn solver_caches(
    bytes: &[u8],
) -> Result<NativeSolverCaches, nara_app::FixedDigestError> {
    stat_reader(bytes)
        .and_then(|(mut r, drift)| parse_baryx_stat_v1_caches(&mut r, drift))
        .ok_or_else(|| {
            nara_app::FixedDigestError::Encoding("malformed Baryx 3D STAT v1 solver cache".into())
        })
}

fn parse_baryx_stat_v1_caches(
    r: &mut BinaryReader<'_>,
    mut drift: BinaryReader<'_>,
) -> Option<NativeSolverCaches> {
    fn read_f32_3(r: &mut BinaryReader<'_>) -> Option<[f32; 3]> {
        Some([
            r.finite_f32().ok()?,
            r.finite_f32().ok()?,
            r.finite_f32().ok()?,
        ])
    }
    fn skip_inline_shape(r: &mut BinaryReader<'_>) -> Option<()> {
        match r.u32().ok()? {
            0 => r.bytes(16).ok()?,  // Sphere: vec3 + f32
            1 => r.bytes(12).ok()?,  // Box: vec3
            2 => r.bytes(8).ok()?,   // Cylinder: 2*f32
            3 => r.bytes(28).ok()?,  // Capsule: 2*vec3 + f32
            9 => r.bytes(16).ok()?,  // HalfSpace: vec3 + f32
            10 => r.bytes(32).ok()?, // TaperedCapsule: 2*vec3 + 2*f32
            11 => r.bytes(16).ok()?, // TaperedCylinder
            13 => r.bytes(12).ok()?, // Empty
            _ => return None,
        };
        Some(())
    }
    fn read_body_sim(
        r: &mut BinaryReader<'_>,
        body_sleep: &mut HashMap<BodyId, f32>,
    ) -> Option<BodyId> {
        let id_raw = r.u64().ok()?;
        let id = BodyId::from_raw((id_raw >> 32) as u32, id_raw as u32);
        // pos(24) + rot(16) + center(12) + inv_mass(4) + inertia(24) = 80
        r.bytes(80).ok()?;
        if read_flag(r)? {
            let _head = r.u64().ok()?;
        }
        // force(12) + torque(12) = 24
        r.bytes(24).ok()?;
        if read_flag(r)? {
            // target pos(24) + rot(16) = 40
            r.bytes(40).ok()?;
        }
        // lin_damp(4) + ang_damp(4) + grav_scale(4) = 12
        r.bytes(12).ok()?;
        let sleep = r.finite_f32().ok()?;
        // steps(4) + iters(4) = 8
        r.bytes(8).ok()?;
        if body_sleep.insert(id, sleep).is_some() {
            return None;
        }
        Some(id)
    }
    fn read_link(
        r: &mut BinaryReader<'_>,
        joint_caches: &mut HashMap<JointId, NativeJointCache>,
    ) -> Option<()> {
        let id_raw = r.u64().ok()?;
        let id = JointId::from_raw((id_raw >> 32) as u32, id_raw as u32);
        // body_a(8) + body_b(8) + tf_a(28) + anchor_b(12) + rot_b(16) + collide(1) = 73
        r.bytes(73).ok()?;
        if read_flag(r)? {
            r.bytes(4).ok()?;
        }
        if read_flag(r)? {
            r.bytes(4).ok()?;
        }
        // hertz(4) + zeta(4) + extra_substeps(4) + extra_iters(4) + user_data(8) = 24
        r.bytes(24).ok()?;
        match r.u32().ok()? {
            0 | 1 => {}
            2 => {
                r.bytes(8).ok()?;
            }
            3 | 4 => {
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
            }
            5 => {
                r.bytes(32).ok()?;
            }
            6 => {
                for _ in 0..6 {
                    match r.u32().ok()? {
                        0 | 1 => {}
                        2 | 3 => {
                            r.bytes(8).ok()?;
                        }
                        _ => return None,
                    }
                }
            }
            7 | 8 => {
                r.bytes(28).ok()?;
            }
            9 => {
                r.bytes(57).ok()?;
            }
            10 => {
                r.bytes(16).ok()?;
                if read_flag(r)? {
                    r.bytes(52).ok()?;
                }
            }
            11 => {
                // Path id, rotation mode, friction, limits, and motor
                r.bytes(13).ok()?;
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
                let size = match r.u8().ok()? {
                    0 => 0,
                    1 => 8,
                    2 => 16,
                    _ => return None,
                };
                r.bytes(size).ok()?;
            }
            _ => return None,
        }
        let linear = read_f32_3(r)?;
        let angular = read_f32_3(r)?;
        let mut rows = [0.0f32; 7];
        for slot in &mut rows {
            *slot = r.finite_f32().ok()?;
        }
        let phase = r.finite_f32().ok()?;
        let last_h = r.finite_f32().ok()?;
        if joint_caches
            .insert(
                id,
                NativeJointCache {
                    linear,
                    angular,
                    rows,
                    phase,
                    last_h,
                },
            )
            .is_some()
        {
            return None;
        }
        Some(())
    }
    fn read_contacts(
        r: &mut BinaryReader<'_>,
        contact_warms: &mut Vec<NativeContactPair>,
    ) -> Option<()> {
        let n = read_len(r)?;
        if n > r.remaining() / 42 {
            return None;
        }
        for _ in 0..n {
            let s0_raw = r.u64().ok()?;
            let s1_raw = r.u64().ok()?;
            let _b0_raw = r.u64().ok()?;
            let _b1_raw = r.u64().ok()?;
            let sensor = r.u8().ok()?;
            let touching = read_flag(r)?;
            let nw = usize::try_from(r.u64().ok()?).ok()?;
            if nw > 8 || nw > r.remaining() / 176 || !matches!(sensor, 0 | 1 | 255) {
                return None;
            }
            let mut warms = Vec::with_capacity(nw);
            for _ in 0..nw {
                let normal = read_f32_3(r)?;
                let slide = read_f32_3(r)?;
                let roll = read_f32_3(r)?;
                let spin = r.finite_f32().ok()?;
                let count = r.u32().ok()? as usize;
                if count > 4 {
                    return None;
                }
                let mut anchors = [[[0.0f32; 3]; 2]; 4];
                for pair in &mut anchors {
                    pair[0] = read_f32_3(r)?;
                    pair[1] = read_f32_3(r)?;
                }
                let mut ids = [0u32; 4];
                for id in &mut ids {
                    *id = r.u32().ok()?;
                }
                let mut lambda = [0.0f32; 4];
                for l in &mut lambda {
                    *l = r.finite_f32().ok()?;
                }
                let last_h = r.finite_f32().ok()?;
                warms.push(NativeWarm {
                    normal,
                    slide,
                    roll,
                    spin,
                    count,
                    anchors,
                    ids,
                    lambda,
                    last_h,
                });
            }
            contact_warms.push(NativeContactPair {
                shapes: [
                    ShapeId::from_raw((s0_raw >> 32) as u32, s0_raw as u32),
                    ShapeId::from_raw((s1_raw >> 32) as u32, s1_raw as u32),
                ],
                touching,
                is_sensor: sensor != 255,
                warms,
            });
        }
        Some(())
    }

    let [body_slots, shape_slots, joint_slots, _] = stat_pools(r)?;
    if skip_records(r, 16)? != body_slots || skip_records(r, 8)? != body_slots {
        return None;
    }
    let ns = read_len(r)?;
    if ns != shape_slots || ns > r.remaining() / 19 {
        return None;
    }
    let mut live_shapes = 0;
    for _ in 0..ns {
        r.bytes(16).ok()?; // id + owner
        if read_flag(r)? {
            r.bytes(8).ok()?;
        }
        if read_flag(r)? {
            live_shapes += 1;
            // Local transform, material coefficients, combine rules, filter and sensor.
            r.bytes(63).ok()?;
            if r.u8().ok()? & 0x80 != 0 {
                r.u16().ok()?;
            } // fallback material
            r.u64().ok()?; // user data
            if r.u32().ok()? == u32::MAX {
                skip_inline_shape(r)?;
            }
        }
        if r.u8().ok()? > 2 {
            return None;
        }
    }

    let mut body_sleep = HashMap::new();
    let mut joint_caches = HashMap::new();
    let mut contact_warms = Vec::new();

    // static_set + disabled_set
    for _ in 0..2 {
        let count = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..count {
            let _idx = r.u32().ok()?;
            read_body_sim(r, &mut body_sleep)?;
        }
    }
    // awake_set
    let awake_n = usize::try_from(r.u64().ok()?).ok()?;
    // SLP3 indexes the dense awake set. Canonicalize those indices by body identity.
    let mut sleep_drift = HashMap::new();
    let mut next = if drift.remaining() != 0 {
        Some(read_len(&mut drift)?)
    } else {
        None
    };
    for index in 0..awake_n {
        let _idx = r.u32().ok()?;
        let id = read_body_sim(r, &mut body_sleep)?;
        if next == Some(index) {
            let mut values = [0.; 9];
            for value in &mut values {
                *value = drift.finite_f32().ok()?;
            }
            sleep_drift.insert(id, values);
            next = if drift.remaining() != 0 {
                Some(read_len(&mut drift)?)
            } else {
                None
            };
        }
        r.bytes(24).ok()?; // lin_vel + ang_vel
    }
    if next.is_some() {
        return None;
    }
    // sleeping_directory
    let dir_n = usize::try_from(r.u64().ok()?).ok()?;
    for _ in 0..dir_n {
        if !read_flag(r)? {
            continue;
        }
        let sb_n = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..sb_n {
            read_body_sim(r, &mut body_sleep)?;
        }
        read_contacts(r, &mut contact_warms)?;
        let sj_n = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..sj_n {
            read_link(r, &mut joint_caches)?;
        }
    }
    // awake links + awake contacts
    let links_n = usize::try_from(r.u64().ok()?).ok()?;
    for _ in 0..links_n {
        read_link(r, &mut joint_caches)?;
    }
    read_contacts(r, &mut contact_warms)?;

    if body_sleep.len() > body_slots
        || joint_caches.len() > joint_slots
        || body_sleep.keys().any(|id| id.index as usize >= body_slots)
        || joint_caches
            .keys()
            .any(|id| id.index as usize >= joint_slots)
    {
        return None;
    }
    // Pending contacts, sensors, previous sensor pairs, mass overrides and moves.
    for stride in [32, 32, 32, 48, 123] {
        skip_records(r, stride)?;
    }
    let paths = skip_pool(r)?;
    if read_len(r)? != paths {
        return None;
    }
    for _ in 0..paths {
        if read_flag(r)? {
            read_flag(r)?;
            skip_records(r, 36)?;
        }
    }
    // Nara mounts individual shapes, with no streamed chunks or custom codecs.
    if read_len(r)? != 0 || read_flag(r)? {
        return None;
    }
    r.u64().ok()?; // chunk revision
    if read_len(r)? != 0 {
        return None;
    }
    skip_records(r, 16)?; // ignored pairs
    skip_records(r, 8)?; // planes
    for _ in 0..read_len(r)? {
        r.bytes(12).ok()?;
        let children = skip_pool(r)?;
        r.bytes(children.checked_mul(8)?).ok()?;
    }
    for stride in [28, 24, 24, 24] {
        skip_records(r, stride)?;
    } // surfaces, passages and latches
    r.u64().ok()?; // next custom constraint
    if read_len(r)? != 0 {
        return None;
    }
    if read_flag(r)? {
        let mut seen = vec![false; live_shapes];
        for _ in 0..live_shapes {
            let rank = (r.u32().ok()? as usize).checked_sub(1)?;
            if std::mem::replace(seen.get_mut(rank)?, true) {
                return None;
            }
        }
    }
    if r.remaining() != 0 {
        return None;
    }
    Some(NativeSolverCaches {
        body_sleep,
        sleep_drift,
        joint_caches,
        contact_warms,
    })
}
