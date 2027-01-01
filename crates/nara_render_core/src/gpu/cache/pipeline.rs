use super::*;

/// Device-local render pipelines and any companion state needed to bind them.
///
/// The caller's key must cover all varying state, including shader and layout identity,
/// target formats, and sample count. At capacity, entries are evicted by least recent use
/// within the oldest frame.
pub struct RenderPipelineCache<K, T = ()> {
    device: wgpu::Device,
    pipelines: CacheEntries<K, (wgpu::RenderPipeline, T)>,
}

impl<K: Clone + Eq + Hash, T: Clone> RenderPipelineCache<K, T> {
    /// Creates a cache for one device. A zero capacity disables retention.
    pub fn new(device: &wgpu::Device, capacity: usize) -> Self {
        Self {
            device: device.clone(),
            pipelines: CacheEntries::new(capacity),
        }
    }

    /// Checks that `device` owns the cached handles before handing them to a renderer.
    pub fn check_device(&self, device: &wgpu::Device) -> Result<(), WgpuRenderError> {
        require_device(&self.device, device)
    }

    /// Releases cached pipelines and companion state. The cache stays bound to its device.
    pub fn clear(&mut self) {
        self.pipelines.clear();
    }

    /// Evicts cached pipelines unused for more than `grace_frames` frames.
    pub fn prune(&mut self, frame: u64, grace_frames: u64) {
        self.pipelines
            .retain(|_, used| frame.saturating_sub(used) <= grace_frames);
    }

    /// Looks up an admitted pipeline and keeps it resident for this frame.
    pub fn resident(&mut self, key: &K, frame: u64) -> Option<(wgpu::RenderPipeline, T)> {
        self.pipelines.resident(key, frame)
    }

    /// Raises the retention capacity to admit a host-requested prewarm inventory.
    pub fn ensure_capacity(&mut self, minimum: usize) {
        self.pipelines.capacity = self.pipelines.capacity.max(minimum);
    }

    /// Runs `create` on a miss. The closure must use the supplied device for the pipeline and
    /// any companion handles. Errors leave existing entries intact.
    pub fn get_or_try_create(
        &mut self,
        key: K,
        frame: u64,
        create: impl FnOnce(&wgpu::Device) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError>,
    ) -> Result<(wgpu::RenderPipeline, T), WgpuRenderError> {
        self.pipelines
            .get_or_try_create(key, frame, || create(&self.device))
    }
}

pub(super) struct CacheEntries<K, V> {
    pub(super) soft: Option<usize>,
    // Rank idle entries once per frame on demand. Hits can invalidate queued victims.
    victims: Vec<K>,
    ranked_at: Option<u64>,
    pub(super) capacity: usize,
    pub(super) entries: HashMap<K, (V, (u64, u128))>,
    sequence: u128,
}

impl<K: Clone + Eq + Hash, V: Clone> CacheEntries<K, V> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            soft: None,
            ranked_at: None,
            victims: Vec::new(),
            entries: HashMap::new(),
            sequence: 0,
        }
    }

    pub(super) fn enable_growth(&mut self, ceiling: usize) {
        self.soft = Some(self.soft.unwrap_or(self.capacity).min(ceiling));
        self.capacity = ceiling;
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.entries
            .iter_mut()
            .map(|(key, (value, _))| (key, value))
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &V> {
        self.entries.values().map(|(value, _)| value)
    }

    pub(super) fn check_admission(&self, frame: u64) -> Result<usize, WgpuRenderError> {
        let len = self.entries.len();
        if self.soft.is_some()
            && (len > self.capacity
                || len == self.capacity
                    && self.entries.values().all(|(_, (used, _))| *used >= frame))
        {
            return Err(WgpuRenderError::Capacity("active GPU cache entries"));
        }
        Ok(self.capacity)
    }

    pub(super) fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key).map(|(value, _)| value)
    }

    pub(super) fn replace_value(&mut self, key: &K, value: V) -> Option<V> {
        let (slot, _) = self.entries.get_mut(key)?;
        Some(std::mem::replace(slot, value))
    }

    pub(super) fn resident(&mut self, key: &K, frame: u64) -> Option<V> {
        self.resident_mut(key, frame).map(|value| value.clone())
    }

    pub(super) fn resident_mut(&mut self, key: &K, frame: u64) -> Option<&mut V> {
        let (value, used_at) = self.entries.get_mut(key)?;
        self.sequence += 1;
        *used_at = (frame, self.sequence);
        Some(value)
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, u64) -> bool) {
        self.victims.clear();
        self.ranked_at = None;
        self.entries
            .retain(|key, (_, (frame, _))| keep(key, *frame));
    }

    pub(super) fn retain_with_value(&mut self, mut keep: impl FnMut(&K, &V, u64) -> bool) {
        self.victims.clear();
        self.ranked_at = None;
        self.entries
            .retain(|key, (value, (frame, _))| keep(key, value, *frame));
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.victims.clear();
        self.ranked_at = None;
        self.sequence = 0;
    }

    pub(super) fn get_or_try_create(
        &mut self,
        key: K,
        frame: u64,
        create: impl FnOnce() -> Result<V, WgpuRenderError>,
    ) -> Result<V, WgpuRenderError> {
        if let Some(value) = self.resident(&key, frame) {
            return Ok(value);
        }
        self.check_admission(frame)?;
        let victim = if let Some(soft) = self.soft
            && self.entries.len() >= soft
        {
            if self.ranked_at != Some(frame) {
                self.ranked_at = Some(frame);
                self.victims.clear();
                self.victims.extend(
                    self.entries
                        .iter()
                        .filter(|(_, (_, (used, _)))| *used < frame)
                        .map(|(k, _)| k.clone()),
                );
                self.victims
                    .sort_unstable_by_key(|k| std::cmp::Reverse(self.entries[k].1));
            }
            std::iter::from_fn(|| self.victims.pop()).find(|k| {
                self.entries
                    .get(k)
                    .is_some_and(|(_, (used, _))| *used < frame)
            })
        } else if self.entries.len() == self.capacity {
            self.entries
                .iter()
                .min_by_key(|(_, (_, age))| *age)
                .map(|(k, _)| k.clone())
        } else {
            None
        };
        let value = create().inspect_err(|_| self.ranked_at = None)?;
        if self.capacity != 0 {
            if let Some(key) = victim {
                self.entries.remove(&key);
            }
            self.sequence += 1;
            self.entries
                .insert(key, (value.clone(), (frame, self.sequence)));
        }
        Ok(value)
    }
}
