use super::Reader;
use crate::NetError;
use reelback::wire::SchemaFingerprint;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NetMode {
    Arena = 1,
    Authoritative = 2,
    Relay = 3,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapacityParityDescriptor {
    pub bodies: u64,
    pub shapes: u64,
    pub pairs: u64,
    pub pages: u64,
}
/// Exchange after transport authentication, before accepting gameplay.
#[derive(Debug, Clone, PartialEq)]
pub struct HostManifest {
    pub mode: NetMode,
    pub fixed_dt_nanos: u64,
    pub seed: u64,
    pub input_layout_version: u16,
    pub max_seats: u16,
    pub schema_fingerprint: SchemaFingerprint,
    pub content_digest: [u8; 32],
    pub ai_nav_digest: [u8; 32],
    pub dictionary_digest: [u8; 32],
    pub quantization_version: u16,
    pub physics_backend_tag: u32,
    /// Zero for sessions without 2D physics.
    pub physics_ppm_2d: f32,
    pub capacity_3d: CapacityParityDescriptor,
}
impl HostManifest {
    /// Stable wire tags. Other values remain available for custom backends.
    pub const PHYSICS_BACKEND_NONE: u32 = 0;
    pub const PHYSICS_BACKEND_RAPIER_2D: u32 = 1;
    pub const PHYSICS_BACKEND_BARYX_2D: u32 = 2;
    pub const PHYSICS_BACKEND_BARYX_3D: u32 = 3;
    pub const PHYSICS_BACKEND_RAPIER_3D: u32 = 4;

    fn validate(&self) -> Result<(), NetError> {
        if self.input_layout_version == 0
            || self.fixed_dt_nanos == 0
            || self.max_seats == 0
            || !self.physics_ppm_2d.is_finite()
            || self.physics_ppm_2d.is_sign_negative()
        {
            return Err(NetError::ManifestMismatch(
                "invalid timing, seats or scale".into(),
            ));
        }
        Ok(())
    }
    pub fn encode(&self) -> Result<Vec<u8>, NetError> {
        self.validate()?;
        let mut o = b"NHM1".to_vec();
        o.push(self.mode as u8);
        o.extend(self.fixed_dt_nanos.to_le_bytes());
        o.extend(self.seed.to_le_bytes());
        for v in [
            self.input_layout_version,
            self.max_seats,
            self.quantization_version,
        ] {
            o.extend(v.to_le_bytes())
        }
        for d in [
            self.schema_fingerprint.0,
            self.content_digest,
            self.ai_nav_digest,
            self.dictionary_digest,
        ] {
            o.extend(d)
        }
        o.extend(self.physics_backend_tag.to_le_bytes());
        o.extend(self.physics_ppm_2d.to_le_bytes());
        let c = self.capacity_3d;
        for x in [c.bodies, c.shapes, c.pairs, c.pages] {
            o.extend(x.to_le_bytes())
        }
        Ok(o)
    }
    pub fn digest(&self) -> Result<[u8; 32], NetError> {
        Ok(*blake3::hash(&self.encode()?).as_bytes())
    }
    pub fn decode(bytes: &[u8]) -> Result<Self, NetError> {
        let mut r = Reader(bytes);
        if r.take(4)? != b"NHM1" {
            return Err(NetError::ManifestMismatch("version".into()));
        }
        let m = Self {
            mode: match r.u8()? {
                1 => NetMode::Arena,
                2 => NetMode::Authoritative,
                3 => NetMode::Relay,
                _ => return Err(NetError::ManifestMismatch("mode".into())),
            },
            fixed_dt_nanos: r.u64()?,
            seed: r.u64()?,
            input_layout_version: r.u16()?,
            max_seats: r.u16()?,
            quantization_version: r.u16()?,
            schema_fingerprint: SchemaFingerprint(r.array()?),
            content_digest: r.array()?,
            ai_nav_digest: r.array()?,
            dictionary_digest: r.array()?,
            physics_backend_tag: r.u32()?,
            physics_ppm_2d: f32::from_bits(r.u32()?),
            capacity_3d: CapacityParityDescriptor {
                bodies: r.u64()?,
                shapes: r.u64()?,
                pairs: r.u64()?,
                pages: r.u64()?,
            },
        };
        r.finish()?;
        m.validate()?;
        Ok(m)
    }
    #[cfg(feature = "rollback")]
    pub fn verify_input<I: crate::input::NetworkInput>(&self) -> Result<(), NetError> {
        if I::layout_version() != self.input_layout_version
            || I::quantization_version() != self.quantization_version
        {
            return Err(NetError::ManifestMismatch("input codec".into()));
        }
        Ok(())
    }
    pub fn verify_compatible(&self, peer: &Self) -> Result<(), NetError> {
        self.validate()?;
        peer.validate()?;
        if self != peer {
            return Err(NetError::ManifestMismatch(
                "simulation parameters differ".into(),
            ));
        }
        Ok(())
    }
}
#[cfg(test)]
pub(crate) fn fixture() -> HostManifest {
    HostManifest {
        mode: NetMode::Arena,
        fixed_dt_nanos: 16666667,
        seed: 5,
        input_layout_version: 1,
        max_seats: 2,
        quantization_version: 1,
        schema_fingerprint: SchemaFingerprint([0; 32]),
        content_digest: [0; 32],
        ai_nav_digest: [0; 32],
        dictionary_digest: [0; 32],
        physics_backend_tag: HostManifest::PHYSICS_BACKEND_NONE,
        physics_ppm_2d: 0.,
        capacity_3d: Default::default(),
    }
}
#[test]
fn backend_wire_tags_are_stable_and_allow_custom_values() {
    for (wire, tag) in [
        (0, HostManifest::PHYSICS_BACKEND_NONE),
        (1, HostManifest::PHYSICS_BACKEND_RAPIER_2D),
        (2, HostManifest::PHYSICS_BACKEND_BARYX_2D),
        (3, HostManifest::PHYSICS_BACKEND_BARYX_3D),
        (4, HostManifest::PHYSICS_BACKEND_RAPIER_3D),
        (u32::MAX, u32::MAX),
    ] {
        let mut manifest = fixture();
        manifest.physics_backend_tag = tag;
        let bytes = manifest.encode().unwrap();
        assert_eq!(
            HostManifest::decode(&bytes).unwrap().physics_backend_tag,
            wire
        );
    }
}

#[test]
fn manifest_parity() {
    let a = fixture();
    let mut b = HostManifest::decode(&a.encode().unwrap()).unwrap();
    a.verify_compatible(&b).unwrap();
    b.capacity_3d.pages += 1;
    assert!(matches!(
        a.verify_compatible(&b),
        Err(NetError::ManifestMismatch(_))
    ));
}
/// Authenticate the negotiated manifest digest together with the application's
/// opaque ticket on transports with no separate application control channel.
pub struct ManifestAuth<A> {
    expected: [u8; 32],
    inner: A,
}
impl HostManifest {
    pub fn auth_payload(&self, ticket: &[u8]) -> Result<Vec<u8>, NetError> {
        let mut payload = self.digest()?.to_vec();
        payload.extend(ticket);
        Ok(payload)
    }
    pub fn auth_hook<A: reelback_core::AuthHook>(
        &self,
        inner: A,
    ) -> Result<ManifestAuth<A>, NetError> {
        Ok(ManifestAuth {
            expected: self.digest()?,
            inner,
        })
    }
}
impl<A: reelback_core::AuthHook> reelback_core::AuthHook for ManifestAuth<A> {
    fn authenticate(&mut self, payload: &[u8]) -> Result<reelback_core::PeerId, u16> {
        let ticket = payload
            .strip_prefix(&self.expected)
            .ok_or(reelback_core::SCHEMA_MISMATCH_DISCONNECT_CODE)?;
        self.inner.authenticate(ticket)
    }
}
#[test]
fn relay_auth_rejects_incompatible_manifest_before_issuing_peer_id() {
    use reelback_core::{AuthHook, PeerId, SequentialAuthHook};
    let mut m = fixture();
    m.mode = NetMode::Relay;
    let mut hook = m.auth_hook(SequentialAuthHook::default()).unwrap();
    let valid = m.auth_payload(b"ticket").unwrap();
    m.seed += 1;
    assert!(
        hook.authenticate(&m.auth_payload(b"ticket").unwrap())
            .is_err()
    );
    assert_eq!(hook.authenticate(&valid), Ok(PeerId(1)));
}
