use nara_render_core::gpu::{GpuEpoch, WgpuRenderError};

/// Prewarming knows the device. The first recording also binds its epoch.
pub(super) struct DeviceState<T> {
    pub(super) device: wgpu::Device,
    pub(super) epoch: Option<GpuEpoch>,
    pub(super) value: T,
}
impl<T> DeviceState<T> {
    pub(super) fn new(device: &wgpu::Device, value: T) -> Self {
        Self {
            device: device.clone(),
            epoch: None,
            value,
        }
    }
    pub(super) fn stale(&self, device: &wgpu::Device, epoch: Option<GpuEpoch>) -> bool {
        self.device != *device || self.epoch.zip(epoch).is_some_and(|(old, new)| old != new)
    }
}

pub(super) fn per_sample_shading(adapter: &wgpu::Adapter) -> bool {
    adapter
        .get_downlevel_capabilities()
        .flags
        .contains(wgpu::DownlevelFlags::MULTISAMPLED_SHADING)
}

pub(super) fn admit_samples(samples: u32, per_sample: bool) -> Result<(), WgpuRenderError> {
    if samples > 1 && !per_sample {
        return Err(WgpuRenderError::InvalidTarget(
            "multisampled effects require per-sample shading",
        ));
    }
    Ok(())
}

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Mutex, MutexGuard},
};

#[derive(Default)]
pub(super) struct SyncCell<T>(Mutex<T>);
impl<T: Default> SyncCell<T> {
    pub(super) fn lock(&self) -> MutexGuard<'_, T> {
        loop {
            match self.0.lock() {
                Ok(guard) => return guard,
                Err(error) => {
                    let mut guard = error.into_inner();
                    let stale = std::mem::take(&mut *guard);
                    self.0.clear_poison();
                    drop(guard);
                    drop(stale);
                }
            }
        }
    }
}

pub(super) struct PacketMailbox<K, V>(SyncCell<HashMap<K, V>>);
impl<K: Eq + Hash, V> PacketMailbox<K, V> {
    pub(super) fn insert(&self, key: K, value: V) {
        let old = self.0.lock().insert(key, value);
        drop(old);
    }
    pub(super) fn remove(&self, key: &K) -> Option<V> {
        self.0.lock().remove(key)
    }
    pub(super) fn clear(&self) {
        let old = std::mem::take(&mut *self.0.lock());
        drop(old);
    }
}

impl<K: Eq + Hash, V> PacketMailbox<K, Vec<V>> {
    pub(super) fn count(&self, key: &K) -> usize {
        self.0.lock().get(key).map_or(0, Vec::len)
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0.lock().len()
    }
}
impl<K, V> Default for PacketMailbox<K, V> {
    fn default() -> Self {
        Self(SyncCell::default())
    }
}
pub(super) fn group_cache<K, V>() -> nara_render_core::gpu::ResidencyBindGroupCache<K, V> {
    nara_render_core::gpu::ResidencyBindGroupCache::new(8192, 3)
}
#[cfg(test)]
mod tests {
    #[test]
    fn single_sample_vfx_needs_no_multisampled_shading() {
        use naga::valid::{Capabilities, ValidationFlags, Validator};
        let source = crate::shader::builtin::VFX_1X();
        assert!(!source.contains("texture_depth_multisampled_2d"));
        let module = naga::front::wgsl::parse_str(source).unwrap();
        Validator::new(
            ValidationFlags::all(),
            Capabilities::all() - Capabilities::MULTISAMPLED_SHADING,
        )
        .validate(&module)
        .unwrap();
        assert!(super::admit_samples(1, false).is_ok());
        assert!(super::admit_samples(4, false).is_err());
        assert!(super::admit_samples(4, true).is_ok());
    }

    #[test]
    fn mailbox_drops_outside_lock_and_recovers_from_poison() {
        use std::sync::{Arc, Weak};
        struct Probe(Weak<super::PacketMailbox<u32, Probe>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                assert!(self.0.upgrade().unwrap().0.0.try_lock().is_ok());
            }
        }
        let mail = Arc::new(super::PacketMailbox::default());
        for _ in 0..2 {
            mail.insert(1, Probe(Arc::downgrade(&mail)));
        }
        mail.clear();
        mail.insert(1, Probe(Arc::downgrade(&mail)));
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = mail.0.lock();
                panic!("poison");
            })
            .is_err()
        );
        assert!(mail.remove(&1).is_none());
        assert!(!mail.0.0.is_poisoned());
    }
}
