use super::*;

impl AssetHandleId {
    #[must_use]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[test]
fn runtime_asset_id_exhaustion_never_wraps_or_reuses_an_id() {
    let allocator = AtomicU64::new(u64::MAX - 1);

    assert_eq!(
        AssetHandleId::allocate_from(&allocator).unwrap().raw(),
        u64::MAX - 1
    );
    assert_eq!(
        AssetHandleId::allocate_from(&allocator),
        Err(crate::AssetError::IdSpaceExhausted)
    );
    assert_eq!(
        AssetHandleId::allocate_from(&allocator),
        Err(crate::AssetError::IdSpaceExhausted)
    );
    assert_eq!(allocator.load(Ordering::Relaxed), u64::MAX);
}
