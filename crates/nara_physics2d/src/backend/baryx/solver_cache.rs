//! Read the solver fields for canonical entity order, including per-contact substep durations.
use super::{BxVec2, Rot2, ShapeKey2d, Transform2};
use baryx_2d::PhysicsError::BinaryMalformed as Invalid;
use baryx_2d::{
    PhysicsError,
    foundation::binary::{BinaryLimits, BinaryReader as Reader, WorldKind, decode_frame},
};

type Parse<T> = Result<T, PhysicsError>;

pub(super) struct Body {
    pub prev_transform: Transform2,
    pub sleep_time: f32,
    pub motion_flags: u8,
    pub sleep_drift: [f32; 4],
    pub unstepped_start_asleep: bool,
}
pub(super) struct Joint {
    pub alive: bool,
    pub impulses: [f32; 5],
    pub spring: Option<([f32; 3], Option<f32>)>,
    pub spring_impulse: f32,
    pub last_h: f32,
}
#[derive(Default)]
pub(super) struct Caches {
    pub bodies: Vec<Body>,
    pub joints: Vec<Joint>,
    pub active: Vec<f32>,
    pub sleeping: Vec<f32>,
    pub latches: Vec<(ShapeKey2d, ShapeKey2d, u64)>,
    pub prev_h: f32,
}

fn check(valid: bool) -> Parse<()> {
    valid.then_some(()).ok_or(Invalid)
}
fn flag(r: &mut Reader<'_>) -> Parse<bool> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Invalid),
    }
}
fn len(r: &mut Reader<'_>) -> Parse<usize> {
    usize::try_from(r.u64()?).map_err(|_| Invalid)
}
fn skip(r: &mut Reader<'_>, stride: usize) -> Parse<usize> {
    let n = len(r)?;
    r.bytes(n.checked_mul(stride).ok_or(Invalid)?)?;
    Ok(n)
}
fn section<'a>(r: &mut Reader<'a>, tag: &[u8; 4]) -> Parse<Reader<'a>> {
    check(r.bytes(4)? == tag && r.u16()? == 1 && r.u16()? == 0)?;
    let n = len(r)?;
    Ok(Reader::new(r.bytes(n)?))
}
pub(super) fn parse(bytes: &[u8]) -> Parse<Caches> {
    let limits = BinaryLimits {
        max_total_bytes: bytes.len(),
        ..Default::default()
    };
    let frame = decode_frame(bytes, WorldKind::World2d, limits)?;
    let mut payload = Reader::new(frame.payload);
    let mut meta = section(&mut payload, b"META")?;
    meta.bytes(48)?; // digest, step, gravity
    let config = meta.u32()? as usize;
    meta.bytes(config)?;
    let counts = [len(&mut meta)?, len(&mut meta)?, len(&mut meta)?];
    let mut slots = [0; 3];
    for (index, n) in slots.iter_mut().enumerate() {
        meta.u64()?; // epoch
        *n = len(&mut meta)?;
        check(*n <= meta.remaining() / 4)?;
        let mut live = 0;
        for _ in 0..*n {
            live += (meta.u32()? & 1) as usize;
        }
        check(live == counts[index])?;
    }
    let flags = meta.u8()?;
    check(matches!(flags, 0 | 2))?; // f32 world has no floating origin
    meta.u32()?;
    let mut caches = Caches::default();
    if flags == 2 {
        caches.prev_h = meta.finite_f32()?;
        check(caches.prev_h > 0.)?;
    }
    check(meta.remaining() == 0)?;
    bodies(section(&mut payload, b"BODY")?, slots[0], &mut caches)?;
    section(&mut payload, b"SHAP")?;
    constraints(
        section(&mut payload, b"CNST")?,
        slots[2],
        counts[2],
        &mut caches,
    )?;
    for tag in [b"ISLS", b"OUTP"] {
        section(&mut payload, tag)?;
    }
    for tag in [b"JCP2", b"CUST", b"SLP2"] {
        if payload.remaining() == 0 {
            break;
        }
        if frame.payload[payload.position()..].starts_with(tag) {
            let mut tail = section(&mut payload, tag)?;
            check(tail.remaining() > 0)?;
            if tag == b"SLP2" {
                while tail.remaining() > 0 {
                    let body = caches.bodies.get_mut(tail.u32()? as usize).ok_or(Invalid)?;
                    for value in &mut body.sleep_drift {
                        *value = tail.finite_f32()?;
                    }
                }
            }
        }
    }
    check(payload.remaining() == 0)?;
    Ok(caches)
}
fn bodies(mut r: Reader<'_>, slots: usize, c: &mut Caches) -> Parse<()> {
    check(skip(&mut r, 16)? == slots && skip(&mut r, 8)? == slots && len(&mut r)? == slots)?;
    for _ in 0..slots {
        let mut b = Reader::new(r.bytes(124)?);
        b.bytes(16)?;
        let p = BxVec2::new(b.finite_f32()?, b.finite_f32()?);
        let q = Rot2 {
            cos: b.finite_f32()?,
            sin: b.finite_f32()?,
        };
        b.bytes(68)?;
        let sleep_time = b.finite_f32()?;
        b.bytes(10)?;
        let motion_flags = b.u8()?;
        check(motion_flags <= 3)?;
        c.bodies.push(Body {
            prev_transform: Transform2 { p, q },
            sleep_time,
            motion_flags,
            sleep_drift: [0.; 4],
            unstepped_start_asleep: false,
        });
    }
    check(skip(&mut r, 48)? <= slots)?; // targets
    skip(&mut r, 16)?; // ignored pairs
    for _ in 0..2 {
        check(skip(&mut r, 8)? <= slots)?;
    } // active and changed statics
    let n = len(&mut r)?;
    check(n <= slots)?;
    for _ in 0..n {
        let body = c.bodies.get_mut(r.u32()? as usize).ok_or(Invalid)?;
        check(!body.unstepped_start_asleep)?;
        body.unstepped_start_asleep = true;
    }
    check(!flag(&mut r)? && r.remaining() == 0)
}
fn joint(r: &mut Reader<'_>) -> Parse<Joint> {
    let alive = flag(r)?;
    r.bytes(16)?;
    let size = match r.u8()? {
        0 => 38,
        1 => 28,
        2 => 20,
        3 => 46,
        4 => 24,
        5 => 50, // Wheel
        6 => 0,  // Filter
        7 => 16, // Mover
        8 => 36, // Pogo
        _ => return Err(Invalid),
    };
    r.bytes(size + 17)?;
    let mut impulses = [0.; 5];
    for v in &mut impulses {
        *v = r.finite_f32()?;
    }
    let last_h = duration(r)?;
    let spring = if flag(r)? {
        let params = [r.finite_f32()?, r.finite_f32()?, r.finite_f32()?];
        let effort = flag(r)?.then(|| r.finite_f32()).transpose()?;
        Some((params, effort))
    } else {
        None
    };
    Ok(Joint {
        alive,
        impulses,
        spring,
        spring_impulse: r.finite_f32()?,
        last_h,
    })
}
fn constraints(mut r: Reader<'_>, slots: usize, live: usize, c: &mut Caches) -> Parse<()> {
    check(len(&mut r)? == slots && slots <= r.remaining() / 64)?;
    for _ in 0..slots {
        c.joints.push(joint(&mut r)?);
    }
    check(c.joints.iter().filter(|j| j.alive).count() == live)?;
    for stream in [&mut c.active, &mut c.sleeping] {
        for _ in 0..len(&mut r)? {
            r.bytes(160)?; // contact and manifold, followed by its own last_h
            stream.push(duration(&mut r)?);
        }
    }
    let key = |raw: u64| ((raw >> 32) as u32, raw as u32);
    for _ in 0..len(&mut r)? {
        c.latches
            .push((key(r.u64()?), key(r.u64()?), u64::from(r.u32()?)));
    }
    for _ in 0..len(&mut r)? {
        // one-way passages
        if flag(&mut r)? {
            r.u64()?;
        }
        r.bytes(16)?;
        flag(&mut r)?;
    }
    skip(&mut r, 32)?; // pending contact events
    skip(&mut r, 33)?; // pending sensor events
    if r.remaining() != 0 {
        check(r.bytes(4)? == b"EXT2")?;
        let pending = skip(&mut r, 8)?;
        let mut wide = false;
        if r.remaining() != 0 {
            for (_, _, value) in &mut c.latches {
                let high = r.u32()?;
                wide |= high != 0;
                *value |= u64::from(high) << 32;
            }
            check(wide)?;
        }
        check(pending != 0 || wide)?;
    }
    check(r.remaining() == 0)
}
fn duration(r: &mut Reader<'_>) -> Parse<f32> {
    let h = r.finite_f32()?;
    check(h >= 0.)?;
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use baryx_2d::{BodyDesc2d, BodyType, World2d};

    #[test]
    fn new_joint_kinds_consume_exactly_one_record_each() {
        let mut bytes = Vec::new();
        for (tag, width) in [(5, 50), (6, 0), (7, 16), (8, 36)] {
            bytes.push(1);
            bytes.extend([0; 16]);
            bytes.push(tag);
            bytes.resize(bytes.len() + width + 17, 0);
            bytes.extend(f32::from(tag).to_le_bytes());
            bytes.extend([0; 25]); // four more impulses, duration, no spring and a zero spring impulse
        }
        let mut r = Reader::new(&bytes);
        for tag in 5..=8 {
            assert_eq!(joint(&mut r).unwrap().impulses[0], tag as f32);
        }
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn unstepped_start_asleep_is_per_body() {
        let mut w = World2d::new();
        for start_asleep in [false, true] {
            w.create_body(BodyDesc2d {
                body_type: BodyType::Dynamic,
                start_asleep,
                ..Default::default()
            })
            .unwrap();
        }
        let mut raw = Vec::new();
        w.encode_binary_state(&mut raw).unwrap();
        let cache = parse(&raw).unwrap();
        assert!(!cache.bodies[0].unstepped_start_asleep);
        assert!(cache.bodies[1].unstepped_start_asleep);
    }
}
